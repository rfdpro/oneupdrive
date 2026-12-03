//! Read-only discovery and inventory for explicitly addressed drives and sites.

use serde::de::{DeserializeOwned, IgnoredAny};
use url::Url;

use super::{Graph, PAGE_SIZE, Req, encode_segment};
use crate::model::{CollectionPage, Drive, DriveItem, ITEM_SELECT, Page, ParentReference, Site};
use crate::{Error, Result};

mod office;
mod verify;
pub use office::OrganizationalOfficeItem;

const DRIVE_SELECT: &str = "id,driveType,name,webUrl,owner";
const CHILD_SELECT: &str = "id,name,size,folder";
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct InventoryPage {
    value: Vec<InventoryItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta_link: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryItem {
    #[serde(flatten)]
    item: DriveItem,
    parent_reference: Option<InventoryParent>,
    remote_item: Option<IgnoredAny>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryParent {
    #[serde(flatten)]
    reference: ParentReference,
    drive_id: Option<String>,
}

impl InventoryItem {
    fn bind(mut self, drive_id: &str) -> Result<DriveItem> {
        if self.remote_item.is_some() {
            return Err(Error::Invalid("Graph returned a shortcut to a remote item"));
        }
        // The root has no parent. Sparse delta items may also omit the drive ID.
        if let Some(parent) = self.parent_reference {
            if parent.drive_id.as_deref().is_some_and(|id| id != drive_id) {
                return Err(Error::Invalid("Graph returned an item from a different drive"));
            }
            self.item.parent_reference = Some(parent.reference);
        }
        Ok(self.item)
    }
}

impl Graph {
    /// List the signed-in organizational user's provisioned drives.
    pub async fn organizational_drives_page(&self, next: Option<&str>) -> Result<CollectionPage<Drive>> {
        let first = format!("{}/me/drives?$select={DRIVE_SELECT}", self.base);
        self.discovery_get(&first, next, "organizational drive listing").await
    }

    /// Metadata for the drive with this Graph drive ID.
    pub async fn drive_by_id(&self, drive_id: &str) -> Result<Drive> {
        let drive = self.discovery_drive_url(drive_id)?;
        self.discovery_get(&format!("{drive}?$select={DRIVE_SELECT}"), None, "drive lookup").await
    }

    /// Root folder of the specified organizational drive.
    pub async fn drive_root(&self, drive_id: &str) -> Result<DriveItem> {
        let drive = self.discovery_drive_url(drive_id)?;
        let root: InventoryItem = self
            .discovery_get(&format!("{drive}/root?$select={ITEM_SELECT},remoteItem"), None, "drive root lookup")
            .await
            .map_err(inventory_error)?;
        root.bind(drive_id)
    }

    /// A page of children in this drive. Pass the previous page's next link to continue.
    pub async fn drive_children_page(
        &self,
        drive_id: &str,
        folder_id: &str,
        next: Option<&str>,
    ) -> Result<CollectionPage<DriveItem>> {
        let drive = self.discovery_drive_url(drive_id)?;
        let folder = discovery_id(folder_id)?;
        let first = format!("{drive}/items/{folder}/children?$top=200&$select={CHILD_SELECT}");
        self.discovery_get(&first, next, "drive folder listing").await
    }

    /// A page of organizational drive-root delta for inventory. A continuation comes
    /// from this drive's previous page or completed inventory round. A page with a
    /// cross-drive parent or a remote item is held before its continuation is returned.
    pub async fn drive_root_delta_page(&self, drive_id: &str, next: Option<&str>) -> Result<Page> {
        let drive = self.discovery_drive_url(drive_id)?;
        let first = format!("{drive}/root/delta?$top={PAGE_SIZE}&$select={ITEM_SELECT},remoteItem");
        self.drive_delta_at(&first, drive_id, next).await
    }

    /// Qualifies a folder bookmark and continuation without adopting this route in the sync engine.
    #[doc(hidden)]
    pub async fn probe_folder_delta(&self, drive_id: &str, folder: &str, next: Option<&str>) -> Result<Page> {
        let drive = self.discovery_drive_url(drive_id)?;
        let folder = discovery_id(folder)?;
        let first = format!("{drive}/items/{folder}/delta?token=latest");
        self.drive_delta_at(&first, drive_id, next).await
    }

    pub(super) async fn pilot_mirror_page(&self, drive: &str, link: &str) -> Result<Page> {
        let invalid = || Error::Invalid("Invalid organizational pilot mirror address");
        let url = discovery_url(link)?;
        if self.organizational_drive_root {
            let first = format!("{}/root/delta", self.discovery_drive_url(drive)?);
            if discovery_continuation(&discovery_url(&first)?, link).is_ok() {
                return self.drive_root_delta_page(drive, Some(link)).await;
            }
        }
        let mut parts = url.path_segments().ok_or_else(invalid)?.rev();
        let action = parts.next().and_then(decoded_segment).ok_or_else(invalid)?;
        let id = parts.next().and_then(decoded_segment).ok_or_else(invalid)?;
        let id = std::str::from_utf8(&id).map_err(|_| invalid())?;
        let endpoint = match action.as_slice() {
            b"children" => "children",
            b"delta" => "delta",
            action if delta_token_action(action) => "delta",
            _ => return Err(invalid()),
        };
        let drive_url = self.discovery_drive_url(drive)?;
        let item = discovery_id(id)?;
        let first = format!("{drive_url}/items/{item}/{endpoint}");
        self.drive_delta_at(&first, drive, Some(link)).await
    }

    async fn drive_delta_at(&self, first: &str, drive_id: &str, next: Option<&str>) -> Result<Page> {
        let page: InventoryPage = self.discovery_get(first, next, "drive inventory").await.map_err(inventory_error)?;
        let first = discovery_url(first)?;
        for link in page.next_link.iter().chain(&page.delta_link) {
            discovery_continuation(&first, link)?;
        }
        let value = page.value.into_iter().map(|entry| entry.bind(drive_id)).collect::<Result<_>>()?;
        Ok(Page { value, next_link: page.next_link, delta_link: page.delta_link })
    }

    /// A checked bookmark for future changes to this explicit drive, without listing its contents.
    pub async fn drive_root_delta_cursor(&self, drive_id: &str) -> Result<String> {
        let drive = self.discovery_drive_url(drive_id)?;
        let first = format!("{drive}/root/delta?token=latest");
        let page: InventoryPage = self.discovery_get(&first, None, "organizational change position").await?;
        if !page.value.is_empty() || page.next_link.is_some() {
            return Err(Error::Invalid("Graph returned entries instead of a current change position"));
        }
        let link = page.delta_link.ok_or(Error::Invalid("Graph returned no current change position"))?;
        discovery_continuation(&discovery_url(&first)?, &link)?;
        Ok(link)
    }

    /// Look up a SharePoint site using its Graph site ID.
    pub async fn site_by_id(&self, site_id: &str) -> Result<Site> {
        let site = discovery_id(site_id)?;
        self.discovery_get(&format!("{}/sites/{site}", self.base), None, "SharePoint site lookup").await
    }

    /// Resolve the HTTPS address of a SharePoint site via Graph.
    pub async fn site_by_url(&self, site_url: &str) -> Result<Site> {
        let url = Url::parse(site_url).map_err(|_| Error::Invalid("expected an HTTPS SharePoint site URL"))?;
        let host = url.domain().filter(|_| {
            url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        });
        let host = host.ok_or(Error::Invalid("expected an HTTPS SharePoint site URL"))?;
        let path = url.path().trim_end_matches('/');
        let address = if path.is_empty() { host.to_string() } else { format!("{host}:{path}") };
        let request = format!("{}/sites/{address}", self.base);
        self.discovery_get(&request, None, "SharePoint site lookup").await
    }

    /// Search for sites the signed-in organizational user can access.
    pub async fn search_sites_page(&self, query: &str, next: Option<&str>) -> Result<CollectionPage<Site>> {
        if query.trim().is_empty() {
            return Err(Error::Invalid("enter a SharePoint site search term"));
        }
        let query = encode_segment(query);
        self.discovery_get(&format!("{}/sites?search={query}", self.base), next, "SharePoint site search").await
    }

    /// List the document-library drives of a SharePoint site.
    pub async fn site_drives_page(&self, site_id: &str, next: Option<&str>) -> Result<CollectionPage<Drive>> {
        let site = discovery_id(site_id)?;
        let first = format!("{}/sites/{site}/drives?$select={DRIVE_SELECT}", self.base);
        self.discovery_get(&first, next, "SharePoint library listing").await
    }

    fn discovery_drive_url(&self, drive_id: &str) -> Result<String> {
        Ok(format!("{}/drives/{}", self.base, discovery_id(drive_id)?))
    }

    async fn discovery_get<T: DeserializeOwned>(
        &self,
        first: &str,
        next: Option<&str>,
        label: &'static str,
    ) -> Result<T> {
        let first = discovery_url(first)?;
        let url = match next {
            Some(next) => discovery_continuation(&first, next)?,
            None => first,
        };
        let req = Req {
            label: Some(label),
            private: true,
            no_redirect: true,
            response_limit: MAX_PAGE_BYTES,
            ..Req::new(reqwest::Method::GET, url.as_str())
        };
        let (status, body) = self.send(&req).await?;
        if (300..400).contains(&status) {
            return Err(Error::refused(status, label, String::new()));
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

fn discovery_url(url: &str) -> Result<Url> {
    Url::parse(url).map_err(|_| Error::Invalid("invalid Graph discovery URL"))
}

fn inventory_error(error: Error) -> Error {
    match error {
        // A deserialization diagnostic can echo a value from Graph.
        Error::Json(_) => Error::Invalid("invalid Graph drive inventory metadata"),
        other => other,
    }
}

fn discovery_continuation(first: &Url, next: &str) -> Result<Url> {
    let next = discovery_url(next)?;
    // The continuation's query is opaque. Its destination must be the same Graph
    // origin and collection before we send a bearer token or save a delta link.
    if next.origin() != first.origin()
        || !next.username().is_empty()
        || next.password().is_some()
        || next.fragment().is_some()
        || !same_collection(first, &next)
    {
        return Err(Error::Invalid("Graph continuation is outside the requested collection"));
    }
    Ok(next)
}

fn same_collection(first: &Url, next: &Url) -> bool {
    if first.path() == next.path() {
        return true;
    }
    // Graph may leave path characters unescaped in links it constructs.
    let (Some(mut first), Some(mut next)) = (first.path_segments(), next.path_segments()) else {
        return false;
    };
    let same_action = match (first.next_back().and_then(decoded_segment), next.next_back().and_then(decoded_segment)) {
        (Some(action), Some(continued)) => {
            action == continued
                // driveItem delta can put its token in the function path.
                || (action == b"delta" && delta_token_action(&continued))
        }
        _ => false,
    };
    same_action && first.map(decoded_segment).eq(next.map(decoded_segment))
}

fn delta_token_action(action: &[u8]) -> bool {
    let Some(token) = action.strip_prefix(b"delta(token=").and_then(|arg| arg.strip_suffix(b")")) else {
        return false;
    };
    let token = token.strip_prefix(b"'").and_then(|value| value.strip_suffix(b"'")).unwrap_or(token);
    // Allow one opaque value without characters that could change the route or its arguments.
    !token.is_empty() && token.iter().all(|b| b.is_ascii_alphanumeric() || b"-_.~+=".contains(b))
}

fn decoded_segment(mut segment: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(segment.len());
    while let Some((plain, escape)) = segment.split_once('%') {
        decoded.extend_from_slice(plain.as_bytes());
        let code = escape.get(..2).filter(|code| code.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
        decoded.push(u8::from_str_radix(code, 16).ok()?);
        segment = &escape[2..];
    }
    decoded.extend_from_slice(segment.as_bytes());
    Some(decoded)
}

fn discovery_id(id: &str) -> Result<String> {
    if matches!(id, "" | "." | "..") {
        return Err(Error::Invalid("expected a Graph resource ID"));
    }
    Ok(encode_segment(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DriveKind;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    struct Reply {
        path: String,
        status: &'static str,
        headers: String,
        body: String,
    }

    impl Reply {
        fn json(path: impl Into<String>, body: serde_json::Value) -> Self {
            Self { path: path.into(), status: "200 OK", headers: String::new(), body: body.to_string() }
        }
    }

    async fn fixture(replies: impl FnOnce(&str) -> Vec<Reply>) -> (Graph, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1.0", listener.local_addr().unwrap());
        let replies = replies(&base);
        let server = tokio::spawn(async move {
            for reply in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") && socket.read_line(&mut request).await.unwrap() != 0 {}
                let expected = format!("GET /v1.0{} HTTP/1.1", reply.path);
                let response = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.headers,
                    reply.body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                assert_eq!(request.lines().next(), Some(expected.as_str()));
                assert!(request.lines().any(|line| line == "authorization: Bearer t"));
                assert!(!request.lines().any(|line| line.to_ascii_lowercase().starts_with("prefer:")));
            }
        });
        (Graph::for_tests(&base, 1).await, server)
    }

    const OFFICE_REQUEST: &str = concat!(
        "/drives/b%21abc/items/file%2Fid?$select=",
        "id,name,parentReference,file,folder,package,deleted,remoteItem,malware,sharepointIds,webDavUrl,webUrl"
    );
    const TENANT: &str = "6b7dfab0-aa6b-4ef7-ae87-7fdc000aab12";
    const DOCUMENT: &str = "https://contoso.sharepoint.com/sites/Research/Shared%20Documents/Research%20%26%20Dev.docx";

    async fn set_office_tenant(graph: &mut Graph) {
        let auth = crate::Auth::new_with_authority(
            "x".into(),
            crate::auth::READ_ONLY_SCOPE,
            Box::new(crate::auth::EphemeralTokenStore::default()),
            crate::auth::AuthAuthority::Tenant(TENANT.parse().unwrap()),
        )
        .unwrap();
        auth.set_access_for_tests("t").await;
        graph.auth = std::sync::Arc::new(auth);
    }

    fn office_file() -> serde_json::Value {
        json!({
            "id": "file/id",
            "name": "Research & Dev.docx",
            "parentReference": {"driveId": "b!abc", "driveType": "documentLibrary"},
            "sharepointIds": {"tenantId": TENANT, "siteUrl": "https://contoso.sharepoint.com/sites/Research/"},
            "file": {},
            "webDavUrl": DOCUMENT,
            "webUrl": DOCUMENT,
            "@microsoft.graph.downloadUrl": "https://contoso.sharepoint.com/download?token=preauthenticated"
        })
    }

    #[tokio::test]
    async fn office_lookup_uses_only_an_explicit_item_in_the_signed_in_tenant() {
        let (mut graph, server) = fixture(|_| {
            let mut business = office_file();
            let site = "https://contoso-my.sharepoint.com/personal/lab_user";
            business["parentReference"]["driveType"] = json!("business");
            business["sharepointIds"]["siteUrl"] = json!(site);
            business["webDavUrl"] = json!(format!("{site}/Documents/Research%20%26%20Dev.docx"));
            business["webUrl"] = json!(null);
            vec![Reply::json(OFFICE_REQUEST, office_file()), Reply::json(OFFICE_REQUEST, business)]
        })
        .await;
        assert!(matches!(graph.organizational_office_item("b!abc", "file/id").await, Err(Error::Invalid(_))));
        set_office_tenant(&mut graph).await;
        assert!(matches!(graph.organizational_office_item("b!abc", "..").await, Err(Error::Invalid(_))));
        let library = graph.organizational_office_item("b!abc", "file/id").await.unwrap();
        assert_eq!(library.name(), "Research & Dev.docx");
        assert_eq!(library.web_dav_url().unwrap().as_str(), DOCUMENT);
        assert_eq!(library.web_url().unwrap().as_str(), DOCUMENT);
        assert_eq!(format!("{library:?}"), "OrganizationalOfficeItem { .. }");
        let business = graph.organizational_office_item("b!abc", "file/id").await.unwrap();
        assert_eq!(business.web_dav_url().unwrap().host_str(), Some("contoso-my.sharepoint.com"));
        assert!(business.web_url().is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn office_lookup_refuses_wrong_bindings_and_non_direct_files() {
        let changes = [
            ("/id", json!("different-item")),
            ("/parentReference/driveId", json!("different-drive")),
            ("/parentReference/driveId", json!(null)),
            ("/parentReference/driveType", json!("personal")),
            ("/sharepointIds/tenantId", json!("9e1d563f-3cfa-4c8c-9bc8-dce064d26a5a")),
            ("/sharepointIds", json!(null)),
            ("/file", json!(null)),
        ];
        let facets = ["folder", "package", "deleted", "remoteItem", "malware"];
        let count = changes.len() + facets.len();
        let (mut graph, server) = fixture(|_| {
            let mut replies = Vec::new();
            for (pointer, value) in changes {
                let mut item = office_file();
                *item.pointer_mut(pointer).unwrap() = value;
                replies.push(Reply::json(OFFICE_REQUEST, item));
            }
            for facet in facets {
                let mut item = office_file();
                item[facet] = json!({});
                replies.push(Reply::json(OFFICE_REQUEST, item));
            }
            replies
        })
        .await;
        set_office_tenant(&mut graph).await;
        for _ in 0..count {
            assert!(matches!(graph.organizational_office_item("b!abc", "file/id").await, Err(Error::Invalid(_))));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn office_lookup_omits_unverified_addresses_without_using_download_url() {
        let wrong_urls = [
            DOCUMENT.replace("https://", "http://"),
            DOCUMENT.replace("https://", "https://someone@"),
            DOCUMENT.replace(".sharepoint.com", ".sharepoint.com:8443"),
            DOCUMENT.replace(".sharepoint.com", ".sharepoint.com.example.test"),
            DOCUMENT.replace("contoso", "different-tenant"),
            DOCUMENT.replace("/sites/Research/", "/sites/ResearchCopy/"),
            DOCUMENT.replace("/sites/Research/", "/:w:/r/sites/Research/"),
            DOCUMENT.replace("Shared%20Documents", "_layouts"),
            DOCUMENT.replace("Shared%20Documents", "Arguments%7Cofe%7Cu%7C"),
            DOCUMENT.replace("Shared%20Documents", "Encoded%2Fslash"),
            DOCUMENT.replace("Research%20%26%20Dev.docx", "Wrong.docx"),
            format!("{DOCUMENT}?token=secret"),
            format!("{DOCUMENT}#fragment"),
            format!("{DOCUMENT}|ofe|u|https://example.test"),
        ];
        let count = wrong_urls.len();
        let (mut graph, server) = fixture(|_| {
            wrong_urls
                .into_iter()
                .map(|url| {
                    let mut item = office_file();
                    item["webDavUrl"] = json!(url);
                    item["webUrl"] = json!(url);
                    Reply::json(OFFICE_REQUEST, item)
                })
                .collect()
        })
        .await;
        set_office_tenant(&mut graph).await;
        for _ in 0..count {
            let item = graph.organizational_office_item("b!abc", "file/id").await.unwrap();
            assert!(item.web_dav_url().is_none());
            assert!(item.web_url().is_none());
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn office_lookup_does_not_follow_redirects_or_echo_private_errors() {
        let (other_origin, other_requests) =
            super::super::tests::serve_capture(vec![super::super::tests::answer("200 OK", "{}")]).await;
        let (mut graph, server) = fixture(|_| {
            let mut malformed = office_file();
            malformed["parentReference"]["driveId"] = json!({"should-not-appear": "sensitive"});
            vec![
                Reply {
                    status: "302 Found",
                    headers: format!("Location: {other_origin}/redirect?secret-redirect\r\n"),
                    ..Reply::json(OFFICE_REQUEST, json!({"secret-redirect": true}))
                },
                Reply {
                    status: "403 Forbidden",
                    ..Reply::json(OFFICE_REQUEST, json!({"error": {"message": "secret-denial"}}))
                },
                Reply::json(OFFICE_REQUEST, malformed),
                Reply {
                    status: "401 Unauthorized",
                    headers: "WWW-Authenticate: Bearer error=\"insufficient_claims\", claims=\"secret-claims\"\r\n"
                        .into(),
                    ..Reply::json(OFFICE_REQUEST, json!({"error": {"message": "secret-claims"}}))
                },
            ]
        })
        .await;
        set_office_tenant(&mut graph).await;
        for (status, detail) in [(302, "secret-redirect"), (403, "secret-denial")] {
            let error = graph.organizational_office_item("b!abc", "file/id").await.unwrap_err();
            assert_eq!(error.status(), Some(status));
            let diagnostic = format!("{error} {error:?}");
            assert!(!diagnostic.contains(detail));
            assert!(!diagnostic.contains("b!abc"));
            assert!(!diagnostic.contains("file/id"));
        }
        let error = graph.organizational_office_item("b!abc", "file/id").await.unwrap_err();
        assert!(matches!(error, Error::Invalid("invalid Graph Office file metadata")));
        let error = graph.organizational_office_item("b!abc", "file/id").await.unwrap_err();
        assert!(matches!(error, Error::ClaimsChallenge));
        assert!(!format!("{error} {error:?}").contains("secret-claims"));
        assert!(other_requests.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn work_drive_reads_use_explicit_ids_and_leave_personal_routing_intact() {
        let (graph, server) = fixture(|base| {
            let after = "/drives/b!abc/items/root%2fid/children?$skiptoken=%2B%2F%3D";
            let own_next = "/me/drives?$skiptoken=own-page-2";
            vec![
                Reply::json("/me/drive?$select=id,driveType,owner", json!({"id":"mine", "driveType":"personal"})),
                Reply::json(
                    format!("/me/drives?$select={DRIVE_SELECT}"),
                    json!({"value":[{"id":"b!abc", "name":"My drive", "driveType":"business"}], "@odata.nextLink":format!("{base}{own_next}")}),
                ),
                Reply::json(own_next, json!({"value":[{"id":"future-drive-type", "driveType":"newType"}]})),
                Reply::json(
                    format!("/drives/b%21abc?$select={DRIVE_SELECT}"),
                    json!({"id":"b!abc", "name":"My drive", "driveType":"business"}),
                ),
                Reply::json(
                    format!("/drives/b%21abc/root?$select={ITEM_SELECT},remoteItem"),
                    json!({"id":"root/id", "root":{}}),
                ),
                Reply::json(
                    format!("/drives/b%21abc/items/root%2Fid/children?$top=200&$select={CHILD_SELECT}"),
                    json!({"value":[{"id":"folder", "folder":{}}], "@odata.nextLink":format!("{base}{after}")}),
                ),
                Reply::json(after, json!({"value":[{"id":"file", "size":42}]})),
            ]
        })
        .await;
        assert_eq!(graph.drive().await.unwrap().kind(), DriveKind::Personal);
        let own_first = graph.organizational_drives_page(None).await.unwrap();
        assert_eq!(own_first.value[0].kind(), DriveKind::Business);
        let own_next = graph.organizational_drives_page(own_first.next_link.as_deref()).await.unwrap();
        assert_eq!(own_next.value[0].kind(), DriveKind::Unknown);
        let drive = graph.drive_by_id("b!abc").await.unwrap();
        assert_eq!(drive.kind(), DriveKind::Business);
        assert_eq!(drive.name.as_deref(), Some("My drive"));
        let root = graph.drive_root(&drive.id).await.unwrap();
        assert_eq!(root.id, "root/id");
        let first = graph.drive_children_page(&drive.id, &root.id, None).await.unwrap();
        assert!(first.value[0].folder.is_some());
        let next = graph.drive_children_page(&drive.id, &root.id, first.next_link.as_deref()).await.unwrap();
        assert_eq!(next.value[0].size, Some(42));
        assert!(next.next_link.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn work_drive_root_refuses_cross_drive_replies_and_shortcuts() {
        let (graph, server) = fixture(|_| {
            let path = format!("/drives/b%21abc/root?$select={ITEM_SELECT},remoteItem");
            vec![
                Reply::json(&path, json!({"id":"root", "root":{}, "parentReference":{"driveId":"private-drive"}})),
                Reply::json(&path, json!({"id":"root", "root":{}, "remoteItem":{"id":"private-item"}})),
            ]
        })
        .await;
        for message in ["Graph returned an item from a different drive", "Graph returned a shortcut to a remote item"] {
            let error = graph.drive_root("b!abc").await.unwrap_err();
            assert_eq!(error.to_string(), message);
            assert!(!format!("{error:?}").contains("private-"));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sharepoint_sites_resolve_search_and_page_through_libraries() {
        let site_url = "https://contoso.sharepoint.com/sites/Research%20%26%20Dev";
        let site_id = "contoso.sharepoint.com,collection-id,site-id";
        let site_path = "/sites/contoso.sharepoint.com%2Ccollection-id%2Csite-id";
        let (graph, server) = fixture(|base| {
            let site = json!({"id":site_id, "displayName":"Research & Dev", "webUrl":site_url});
            let search_next = "/sites?search=Research&$skiptoken=site%3D1";
            let drive_next = format!("{site_path}/drives?$skiptoken=library%3D1");
            vec![
                Reply::json("/sites/contoso.sharepoint.com:/sites/Research%20%26%20Dev", site.clone()),
                Reply::json("/sites/contoso.sharepoint.com", json!({"id":"root-site"})),
                Reply::json(site_path, site.clone()),
                Reply::json(
                    "/sites?search=Research%20%26%20Dev",
                    json!({"value":[site], "@odata.nextLink":format!("{base}{search_next}")}),
                ),
                Reply::json(search_next, json!({"value":[{"id":"next-site"}]})),
                Reply::json(
                    format!("{site_path}/drives?$select={DRIVE_SELECT}"),
                    json!({"value":[{"id":"b!a", "driveType":"documentLibrary", "name":"Documents", "webUrl":format!("{site_url}/Documents")}], "@odata.nextLink":format!("{base}{drive_next}")}),
                ),
                Reply::json(drive_next, json!({"value":[{"id":"b!b", "driveType":"documentLibrary", "name":"Records"}]})),
            ]
        })
        .await;
        let resolved = graph.site_by_url(&format!("{site_url}/")).await.unwrap();
        assert_eq!(resolved.id, site_id);
        assert_eq!(resolved.web_url.as_deref(), Some(site_url));
        let root = graph.site_by_url("https://contoso.sharepoint.com/").await.unwrap();
        assert_eq!(root.id, "root-site");
        assert_eq!(graph.site_by_id(site_id).await.unwrap(), resolved);
        let first = graph.search_sites_page("Research & Dev", None).await.unwrap();
        assert_eq!(first.value, [resolved]);
        let next = graph.search_sites_page("Research & Dev", first.next_link.as_deref()).await.unwrap();
        assert_eq!(next.value[0].id, "next-site");
        assert!(next.next_link.is_none());
        let first = graph.site_drives_page(site_id, None).await.unwrap();
        assert_eq!(first.value[0].kind(), DriveKind::DocumentLibrary);
        assert_eq!(first.value[0].name.as_deref(), Some("Documents"));
        let next = graph.site_drives_page(site_id, first.next_link.as_deref()).await.unwrap();
        assert_eq!(next.value[0].id, "b!b");
        assert_eq!(next.value[0].kind(), DriveKind::DocumentLibrary);
        assert!(next.next_link.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn current_drive_bookmark_must_be_empty_and_bound_to_the_requested_drive() {
        let path = "/drives/d/root/delta?token=latest";
        let (graph, server) = fixture(|base| {
            let own = format!("{base}/drives/d/root/delta?token=current");
            let other = format!("{base}/drives/other/root/delta?token=current");
            vec![
                Reply::json(path, json!({"value": [], "@odata.deltaLink": own})),
                Reply::json(path, json!({"value": [], "@odata.deltaLink": other})),
                Reply::json(path, json!({"value": [], "@odata.nextLink": own, "@odata.deltaLink": own})),
                Reply::json(path, json!({"value": [{"id":"entry"}], "@odata.deltaLink": own})),
            ]
        })
        .await;
        assert!(graph.drive_root_delta_cursor("d").await.unwrap().ends_with("/drives/d/root/delta?token=current"));
        for _ in 0..3 {
            assert!(matches!(graph.drive_root_delta_cursor("d").await, Err(Error::Invalid(_))));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn folder_delta_bookmark_cannot_change_folders_or_resume_at_the_drive_root() {
        let path = "/drives/d/items/folder/delta?token=latest";
        let (graph, server) = fixture(|base| {
            vec![
                Reply::json(
                    path,
                    json!({"value": [], "@odata.deltaLink": format!(
                        "{base}/drives/d/items/folder/delta(token='current')"
                    )}),
                ),
                Reply::json(
                    path,
                    json!({"value": [], "@odata.deltaLink": format!(
                        "{base}/drives/d/root/delta?token=current"
                    )}),
                ),
            ]
        })
        .await;
        let bookmark = graph.probe_folder_delta("d", "folder", None).await.unwrap().delta_link.unwrap();
        assert!(matches!(graph.probe_folder_delta("d", "other", Some(&bookmark)).await, Err(Error::Invalid(_))));
        assert!(matches!(graph.probe_folder_delta("d", "folder", None).await, Err(Error::Invalid(_))));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pilot_mirror_can_only_read_its_addressed_drive() {
        let (graph, server) = fixture(|base| {
            vec![Reply::json(
                format!("/drives/d/items/folder/children?$top={PAGE_SIZE}&$select={ITEM_SELECT},remoteItem"),
                json!({"value": [], "@odata.nextLink":format!(
                    "{base}/drives/other/items/folder/children?skiptoken=outside"
                )}),
            )]
        })
        .await;
        let graph = graph.organizational_pilot("d", "folder");
        let valid = graph.children_url("folder");
        let foreign = valid.replace("/drives/d/", "/drives/other/");
        assert!(matches!(graph.page(&foreign).await, Err(Error::Invalid(_))));
        assert!(matches!(graph.page(&valid).await, Err(Error::Invalid(_))));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn root_inventory_preserves_pages_and_stops_on_expiry_or_missing_items() {
        let (graph, server) = fixture(|base| {
            let after = "/drives/b!abc/root/delta(token='page%2B2=')?$select=id";
            let cursor = "/drives/b%21abc/root/delta%28token%3Dcomplete%29";
            vec![
                Reply::json(
                    inventory_first_path(),
                    json!({
                        "value":[{"id":"root", "root":{}, "folder":{}}, {"id":"first", "parentReference":{"id":"root"}}],
                        "@odata.nextLink":format!("{base}{after}")
                    }),
                ),
                Reply::json(after, json!({
                    "value":[{"id":"second", "parentReference":{"id":"root", "driveId":"b!abc"}, "remoteItem":null}],
                    "@odata.deltaLink":format!("{base}{cursor}")
                })),
                Reply { status: "410 Gone", ..Reply::json(cursor, json!({"error":{"code":"resyncRequired"}})) },
                Reply::json(cursor, json!({"@odata.deltaLink":format!("{base}{cursor}")})),
            ]
        })
        .await;
        let first = graph.drive_root_delta_page("b!abc", None).await.unwrap();
        assert!(first.value[0].is_root());
        assert!(first.value[0].parent_reference.is_none());
        assert_eq!(first.value[1].id, "first");
        assert_eq!(first.value[1].parent_id(), Some("root"));
        assert!(first.delta_link.is_none());
        let next = graph.drive_root_delta_page("b!abc", first.next_link.as_deref()).await.unwrap();
        assert_eq!(next.value[0].id, "second");
        assert_eq!(next.value[0].parent_id(), Some("root"));
        assert!(next.next_link.is_none());
        let other_drive = graph.drive_root_delta_page("b!other", next.delta_link.as_deref()).await.unwrap_err();
        assert!(matches!(other_drive, Error::Invalid(_)));
        let expired = graph.drive_root_delta_page("b!abc", next.delta_link.as_deref()).await.unwrap_err();
        assert_eq!(expired.status(), Some(410));
        let missing = graph.drive_root_delta_page("b!abc", next.delta_link.as_deref()).await.unwrap_err();
        assert_eq!(missing.to_string(), "invalid Graph drive inventory metadata");
        server.await.unwrap();
    }

    fn inventory_first_path() -> String {
        format!("/drives/b%21abc/root/delta?$top={PAGE_SIZE}&$select={ITEM_SELECT},remoteItem")
    }

    #[tokio::test]
    async fn root_inventory_holds_cross_drive_rows_and_shortcuts_before_returning_links() {
        let cases = [
            (
                json!({"id":"private-item-id", "parentReference":{"id":"root", "driveId":"private-other-drive"}}),
                "Graph returned an item from a different drive",
            ),
            (
                json!({
                    "id":"private-item-id",
                    "parentReference":{"id":"root", "driveId":"b!abc"},
                    "remoteItem":{"id":"private-target-id", "webUrl":"https://private.sharepoint.com"}
                }),
                "Graph returned a shortcut to a remote item",
            ),
            (
                json!({"id":"private-item-id", "parentReference":"private-malformed-parent"}),
                "invalid Graph drive inventory metadata",
            ),
        ];
        let (graph, server) = fixture(|base| {
            cases
                .iter()
                .flat_map(|(item, _)| {
                    ["@odata.nextLink", "@odata.deltaLink"].map(|link| {
                        Reply::json(
                            inventory_first_path(),
                            json!({
                                "value":[{"id":"allowed", "parentReference":{"id":"root", "driveId":"b!abc"}}, item],
                                (link):format!("{base}/drives/b%21abc/root/delta?token=private-cursor")
                            }),
                        )
                    })
                })
                .collect()
        })
        .await;
        for (_, message) in cases {
            for _ in 0..2 {
                let error = graph.drive_root_delta_page("b!abc", None).await.unwrap_err();
                assert_eq!(error.to_string(), message);
                assert!(!format!("{error:?}").contains("private-"));
            }
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn root_inventory_requires_returned_links_to_match_the_drive_root_delta_route() {
        let routes = [
            "/drives/b%21other/root/delta(token=private-cursor)",
            "/drives/b%21abc/items/root/delta(token=private-cursor)",
            "/drives/b%21abc/delta(token=private-cursor)",
            "/me/drive/root/delta(token=private-cursor)",
            "/drives/b%21abc/root/delta(token=private-cursor,other=x)",
            "/drives/b%21abc/root/delta(token='private-cursor%2Fchildren')",
            "/drives/b%21abc/root/delta(token='private-cursor')/children",
            "/drives/b%21abc/root/delta(token='')",
        ];
        let (graph, server) = fixture(|base| {
            routes
                .into_iter()
                .flat_map(|route| {
                    ["@odata.nextLink", "@odata.deltaLink"].map(|link| {
                        Reply::json(
                            inventory_first_path(),
                            json!({
                                "value":[{"id":"root", "root":{}, "folder":{}}],
                                (link):format!("{base}{route}?token=private-cursor")
                            }),
                        )
                    })
                })
                .collect()
        })
        .await;
        for _ in 0..routes.len() * 2 {
            let error = graph.drive_root_delta_page("b!abc", None).await.unwrap_err();
            assert_eq!(error.to_string(), "Graph continuation is outside the requested collection");
            assert!(!format!("{error:?}").contains("private-cursor"));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_rejects_external_continuations_and_redirects() {
        let (other_origin, other_requests) =
            super::super::tests::serve_capture(vec![super::super::tests::answer("200 OK", r#"{"value":[]}"#)]).await;
        let outside = format!("{other_origin}/v1.0/sites?$skiptoken=opaque");
        let (graph, server) = fixture(|_| {
            vec![
                Reply::json("/sites?search=test", json!({"value":[], "@odata.nextLink":outside})),
                Reply {
                    status: "302 Found",
                    headers: format!("Location: {outside}\r\n"),
                    ..Reply::json("/sites?search=test", json!({}))
                },
            ]
        })
        .await;
        let page = graph.search_sites_page("test", None).await.unwrap();
        assert!(matches!(graph.search_sites_page("test", page.next_link.as_deref()).await, Err(Error::Invalid(_))));
        let provisioning_route = format!("{}/me/drive", graph.base);
        assert!(matches!(graph.organizational_drives_page(Some(&provisioning_route)).await, Err(Error::Invalid(_))));
        assert_eq!(graph.search_sites_page("test", None).await.unwrap_err().status(), Some(302));
        assert!(other_requests.lock().unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn organizational_claims_challenges_stop_before_refresh_and_keep_details_private() {
        let (mut graph, server) = fixture(|_| {
            vec![Reply {
                status: "401 Unauthorized",
                headers: concat!(
                    "WWW-Authenticate: Basic realm=\"first\"\r\n",
                    "WWW-Authenticate: Bearer realm=\"\", error=\"insufficient_claims\", claims=\"header-detail\"\r\n"
                )
                .into(),
                ..Reply::json(format!("/me/drives?$select={DRIVE_SELECT}"), json!({"error":{"message":"body-detail"}}))
            }]
        })
        .await;
        let store = crate::DpapiFileStore::new(std::env::temp_dir().join("oneup-graph-test-none.dpapi"));
        let auth = crate::Auth::new_with_authority(
            "x".into(),
            "s",
            Box::new(store),
            crate::auth::AuthAuthority::Organizations,
        )
        .unwrap();
        auth.set_access_for_tests("t").await;
        graph.auth = std::sync::Arc::new(auth);
        let refused = graph.organizational_drives_page(None).await.unwrap_err();
        assert_eq!(refused.status(), Some(401));
        let diagnostic = format!("{refused} {refused:?}");
        assert!(matches!(refused, Error::ClaimsChallenge));
        assert!(diagnostic.contains("requires additional sign-in claims"));
        assert!(!diagnostic.contains("header-detail"));
        assert!(!diagnostic.contains("body-detail"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_rejects_an_oversized_page_before_collecting_it() {
        let oversized = MAX_PAGE_BYTES + 1;
        let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {oversized}\r\nConnection: close\r\n\r\n");
        let (base, requests) = super::super::tests::serve_capture(vec![answer]).await;
        let graph = Graph::for_tests(&format!("{base}/v1.0"), 1).await;
        assert!(matches!(graph.organizational_drives_page(None).await, Err(Error::ResponseTooLarge)));
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn verifies_current_file_and_folder_metadata_by_drive_and_item() {
        let (graph, server) = fixture(|_| {
            vec![
                Reply::json(
                    format!("/drives/b%21abc/items/file%2Fid?$select={ITEM_SELECT},remoteItem"),
                    json!({
                        "id": "file/id", "size": 42, "eTag": "version",
                        "parentReference": {"driveId": "b!abc", "id": "folder"},
                        "file": {"hashes": {"quickXorHash": "AAAAAAAAAAAAAAAAAAAAAAAAAAA="}}
                    }),
                ),
                Reply::json(
                    format!("/drives/b%21abc/items/folder?$select={ITEM_SELECT},remoteItem"),
                    json!({"id": "folder", "folder": {}, "parentReference": {"driveId": "b!abc", "id": "root"}}),
                ),
            ]
        })
        .await;
        let file = graph.organizational_file("b!abc", "file/id").await.unwrap();
        assert_eq!(file.parent_id(), Some("folder"));
        assert_eq!(file.size, Some(42));
        assert_eq!(file.e_tag.as_deref(), Some("version"));
        assert_eq!(file.quick_xor_hash(), Some([0; 20]));
        let folder = graph.organizational_folder("b!abc", "folder").await.unwrap();
        assert_eq!(folder.parent_id(), Some("root"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn scoped_writes_and_download_links_refuse_a_descendant_of_a_moved_folder() {
        let (mut graph, server) = fixture(|_| {
            (0..2).flat_map(|_| [
                Reply::json(
                    format!("/drives/drive/items/file?$select={ITEM_SELECT},remoteItem"),
                    json!({"id":"file", "file":{}, "eTag":"unchanged", "parentReference":{"id":"parent", "driveId":"drive"}}),
                ),
                Reply::json(
                    format!("/drives/drive/items/parent?$select={ITEM_SELECT},remoteItem"),
                    json!({"id":"parent", "folder":{}, "parentReference":{"id":"outside", "driveId":"drive"}}),
                ),
                Reply::json(
                    format!("/drives/drive/items/outside?$select={ITEM_SELECT},remoteItem"),
                            json!({"id":"outside", "folder":{}, "root":{}, "parentReference":{"driveId":"drive"}}),
                ),
            ]).collect()
        }).await;
        set_office_tenant(&mut graph).await;
        let graph = graph.organizational_sync("drive", "selected", false);
        let error =
            graph.upload_small("parent", "file.txt", Some(("file", "unchanged")), b"fixture").await.unwrap_err();
        assert_eq!(error.status(), Some(412));
        assert!(graph.download_info_for("file", true).await.unwrap().is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn whole_drive_sync_reopens_its_validated_delta_cursor() {
        let (mut graph, server) = fixture(|base| {
            let resume = format!("{base}/drives/drive/root/delta?token=next");
            vec![
                Reply::json(format!("/drives/drive/root?$select={ITEM_SELECT},remoteItem"), json!({"id":"root", "root":{}, "folder":{}})),
                Reply::json("/drives/drive/root/delta?token=latest", json!({"value":[], "@odata.deltaLink":resume})),
                Reply::json("/drives/drive/root/delta?token=next", json!({"value":[{"id":"file", "file":{}, "parentReference":{"id":"root", "driveId":"drive"}}], "@odata.deltaLink":resume})),
            ]
        }).await;
        set_office_tenant(&mut graph).await;
        let graph = graph.organizational_sync("drive", "root", true);
        assert_eq!(graph.root().await.unwrap().id, "root");
        let cursor = graph.latest_cursor().await.unwrap();
        assert_eq!(graph.page(&cursor).await.unwrap().value[0].id, "file");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn verifies_only_the_requested_kind_of_live_direct_item() {
        let path = format!("/drives/drive/items/item?$select={ITEM_SELECT},remoteItem");
        let changes = [
            ("id", json!("different-item")),
            ("parentReference", json!({"driveId": "different-drive", "id": "parent"})),
            ("parentReference", json!({"id": "parent"})),
            ("parentReference", json!(null)),
            ("deleted", json!({})),
            ("package", json!({})),
            ("remoteItem", json!({"id": "shortcut-target"})),
        ];
        let item = json!({"id": "item", "parentReference": {"driveId": "drive", "id": "parent"}});
        let (graph, server) = fixture(|_| {
            changes
                .iter()
                .flat_map(|(field, value)| {
                    ["file", "folder"].map(|kind| {
                        let mut changed = item.clone();
                        changed[kind] = json!({});
                        changed[*field] = value.clone();
                        Reply::json(&path, changed)
                    })
                })
                .chain(["folder", "file"].map(|wrong_kind| {
                    let mut wrong_item = item.clone();
                    wrong_item[wrong_kind] = json!({});
                    Reply::json(&path, wrong_item)
                }))
                .collect()
        })
        .await;
        for _ in 0..=changes.len() {
            assert!(matches!(graph.organizational_file("drive", "item").await, Err(Error::Invalid(_))));
            assert!(matches!(graph.organizational_folder("drive", "item").await, Err(Error::Invalid(_))));
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn organizational_verification_redacts_refusals_and_never_follows_metadata_redirects() {
        let (other_origin, other_requests) =
            super::super::tests::serve_capture(vec![super::super::tests::answer("200 OK", "{}")]).await;
        let path = format!("/drives/drive/items/item?$select={ITEM_SELECT},remoteItem");
        let (graph, server) = fixture(|_| {
            vec![
                Reply {
                    status: "302 Found",
                    headers: format!("Location: {other_origin}/redirect?secret-location\r\n"),
                    ..Reply::json(&path, json!({"private-redirect": true}))
                },
                Reply {
                    status: "403 Forbidden",
                    ..Reply::json("/drives/drive/items/item/content", json!({"private-policy": true}))
                },
                Reply::json(&path, json!({"id": "item", "size": "private-parse-value"})),
            ]
        })
        .await;
        let error = graph.organizational_file("drive", "item").await.unwrap_err();
        assert_eq!(error.status(), Some(302));
        assert!(!format!("{error} {error:?}").contains("secret-location"));
        let error = graph.organizational_content("drive", "item", 64, &mut Vec::new()).await.unwrap_err();
        assert_eq!(error.status(), Some(403));
        assert!(!format!("{error} {error:?}").contains("private-policy"));
        let error = graph.organizational_file("drive", "item").await.unwrap_err();
        assert!(matches!(error, Error::Invalid("invalid Graph drive inventory metadata")));
        assert!(!format!("{error} {error:?}").contains("private-parse-value"));
        assert!(other_requests.lock().unwrap().is_empty());
        server.await.unwrap();
    }
}
