//! Current metadata and bounded content reads for organizational inventory verification.

use std::io::Write;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use reqwest::{Method, StatusCode, header};
use url::{Host, Url};

use super::{Graph, InventoryItem, Req, discovery_id, discovery_url, inventory_error};
use crate::auth::AuthAuthority;
use crate::client::{GRAPH, TRANSFER_TIMEOUT, backoff, header_u64};
use crate::model::{DriveItem, ITEM_SELECT};
use crate::{Error, Result};

const CONTENT_LOOKUP: &str = "organizational file content lookup";
const DOWNLOAD: &str = "organizational file download";
const MAX_REDIRECT_BYTES: usize = 64 * 1024;

impl Graph {
    /// Current metadata, including any available QuickXorHash, for a direct file in this drive.
    pub async fn organizational_file(&self, drive_id: &str, item_id: &str) -> Result<DriveItem> {
        let item = self.organizational_item(drive_id, item_id).await?;
        if item.file.is_none() || item.folder.is_some() || item.root.is_some() {
            return Err(Error::Invalid("expected a direct file in the requested drive"));
        }
        Ok(item)
    }

    /// Current metadata and parent reference for a direct folder in this drive.
    pub async fn organizational_folder(&self, drive_id: &str, item_id: &str) -> Result<DriveItem> {
        let item = self.organizational_item(drive_id, item_id).await?;
        if item.folder.is_none() || item.file.is_some() {
            return Err(Error::Invalid("expected a direct folder in the requested drive"));
        }
        Ok(item)
    }

    pub(in crate::client) async fn organizational_item(&self, drive_id: &str, item_id: &str) -> Result<DriveItem> {
        self.organizational_endpoint()?;
        let drive = self.discovery_drive_url(drive_id)?;
        let item = discovery_id(item_id)?;
        let item: InventoryItem = self
            .discovery_get(
                &format!("{drive}/items/{item}?$select={ITEM_SELECT},remoteItem"),
                None,
                "organizational item lookup",
            )
            .await
            .map_err(inventory_error)?;
        if item.item.id != item_id
            || item.parent_reference.as_ref().and_then(|parent| parent.drive_id.as_ref()).is_none()
        {
            return Err(Error::Invalid("Graph did not identify the requested item and drive"));
        }
        let item = item.bind(drive_id)?;
        if item.deleted.is_some() || item.package.is_some() {
            return Err(Error::Invalid("expected a direct live item in the requested drive"));
        }
        Ok(item)
    }

    /// Stream a file into a checksum or quarantine sink, up to `expected_size` bytes.
    /// Read [`Self::organizational_file`] first. Discard the sink's contents on error.
    /// Verify the returned length and hash, and re-read the current item metadata
    /// before accepting the result.
    pub async fn organizational_content(
        &self,
        drive_id: &str,
        item_id: &str,
        expected_size: u64,
        sink: &mut (dyn Write + Send),
    ) -> Result<u64> {
        let graph_is_loopback = self.organizational_endpoint()?;
        let drive = self.discovery_drive_url(drive_id)?;
        let item = discovery_id(item_id)?;
        let url = format!("{drive}/items/{item}/content");
        let request = Req {
            label: Some(CONTENT_LOOKUP),
            private: true,
            no_redirect: true,
            response_limit: MAX_REDIRECT_BYTES,
            ..Req::new(Method::GET, &url)
        };
        let (status, _, response) = self.send_measured(&request).await?;
        if status != StatusCode::FOUND.as_u16() {
            return Err(Error::refused(status, CONTENT_LOOKUP, String::new()));
        }
        let url = download_address(response.location.as_deref(), graph_is_loopback)?;

        // Graph's one documented hop already carries its own credentials. Keep the
        // bearer on Graph and avoid any further redirects of the download request.
        let _permit = self.limiter.acquire().await;
        let _busy = self.transferring.begin();
        self.stats.requests.fetch_add(1, Relaxed);
        let stalled = |_| Error::Stalled(DOWNLOAD, self.stall.as_secs());
        let sent = self.no_redirect_client()?.get(url).timeout(TRANSFER_TIMEOUT).send();
        let mut response =
            tokio::time::timeout(self.stall, sent).await.map_err(stalled)?.map_err(reqwest::Error::without_url)?;
        if response.status() != StatusCode::OK {
            let status = response.status().as_u16();
            if status == 429 || status == 503 {
                let wait = header_u64(response.headers(), header::RETRY_AFTER.as_str())
                    .map_or(backoff(1), Duration::from_secs);
                self.limiter.on_throttle(wait);
            }
            return Err(Error::refused(status, DOWNLOAD, String::new()));
        }
        if response.content_length().is_some_and(|length| length > expected_size) {
            return Err(Error::ResponseTooLarge);
        }
        let mut bytes = 0;
        while let Some(chunk) = tokio::time::timeout(self.stall, response.chunk())
            .await
            .map_err(stalled)?
            .map_err(reqwest::Error::without_url)?
        {
            let length = chunk.len() as u64;
            self.received(length);
            if length > expected_size - bytes {
                return Err(Error::ResponseTooLarge);
            }
            sink.write_all(&chunk).map_err(|error| Error::Local(error.kind().into()))?;
            bytes += length;
            self.download.take(length).await;
        }
        Ok(bytes)
    }

    /// Whether this is an explicitly configured loopback fixture.
    fn organizational_endpoint(&self) -> Result<bool> {
        if self.base == GRAPH {
            if self.auth.authority() == &AuthAuthority::Personal {
                return Err(Error::Invalid("organizational verification requires a work or school sign-in"));
            }
            return Ok(false);
        }
        let base = discovery_url(&self.base)?;
        if loopback_http(&base) && clean_address(&base) && base.query().is_none() {
            return Ok(true);
        }
        Err(Error::Invalid("invalid organizational Graph endpoint"))
    }
}

fn download_address(location: Option<&str>, graph_is_loopback: bool) -> Result<Url> {
    let invalid = || Error::Invalid("Graph returned an invalid organizational download address");
    let url = location.and_then(|address| Url::parse(address).ok()).ok_or_else(invalid)?;
    // SharePoint and OneDrive for Business use SharePoint's worldwide domain.
    // Graph's documented content response also shows a files.1drv.com address.
    let allowed = if graph_is_loopback {
        loopback_http(&url)
    } else {
        url.scheme() == "https"
            && url.port().is_none()
            && url.domain().is_some_and(|host| host.ends_with(".sharepoint.com") || host.ends_with(".files.1drv.com"))
    };
    if !allowed || !clean_address(&url) {
        return Err(invalid());
    }
    Ok(url)
}

fn loopback_http(url: &Url) -> bool {
    url.scheme() == "http"
        && match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        }
}

fn clean_address(url: &Url) -> bool {
    url.username().is_empty() && url.password().is_none() && url.fragment().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{answer, serve_capture};

    fn redirect(location: &str) -> String {
        format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    #[test]
    fn production_download_addresses_are_https_on_expected_hosts() {
        for valid in [
            "https://tenant.sharepoint.com/_layouts/15/download.aspx?token=secret",
            "https://tenant-my.sharepoint.com/personal/test/download?token=secret",
            "https://storage.files.1drv.com/content?token=secret",
        ] {
            assert!(download_address(Some(valid), false).is_ok());
        }
        for invalid in [
            "http://tenant.sharepoint.com/download?token=secret",
            "https://tenant.sharepoint.com.example.test/download?token=secret",
            "https://evilsharepoint.com/download?token=secret",
            "https://tenant.sharepoint.com:8443/download?token=secret",
            "https://name:password@tenant.sharepoint.com/download?token=secret",
            "https://tenant.sharepoint.com/download#secret",
            "https://graph.microsoft.com/v1.0/me?token=secret",
            "http://127.0.0.1:4444/download?token=secret",
            "https://127.0.0.1/download?token=secret",
            "/download?token=secret",
        ] {
            let error = download_address(Some(invalid), false).unwrap_err();
            assert!(!format!("{error} {error:?}").contains("secret"));
        }
        assert!(download_address(None, false).is_err());
        assert!(download_address(Some("http://192.0.2.10/download"), true).is_err());
    }

    #[tokio::test]
    async fn content_uses_one_plain_get_at_the_pre_authenticated_address() {
        let (storage, downloads) = serve_capture(vec![answer("200 OK", "abc")]).await;
        let (graph, lookups) = serve_capture(vec![redirect(&format!("{storage}/download?token=fixture"))]).await;
        let graph = Graph::for_tests(&format!("{graph}/v1.0"), 1).await;
        let mut out = Vec::new();
        assert_eq!(graph.organizational_content("drive!id", "file/id", 3, &mut out).await.unwrap(), 3);
        assert_eq!(out, b"abc");
        let lookups = lookups.lock().unwrap();
        assert_eq!(lookups.len(), 1);
        assert!(lookups[0].starts_with("GET /v1.0/drives/drive%21id/items/file%2Fid/content HTTP/1.1\r\n"));
        assert!(lookups[0].contains("authorization: Bearer t"));
        assert!(!lookups[0].contains("if-match:"));
        let downloads = downloads.lock().unwrap();
        assert_eq!(downloads.len(), 1);
        assert!(downloads[0].starts_with("GET /download?token=fixture HTTP/1.1\r\n"));
        assert!(!downloads[0].to_ascii_lowercase().contains("authorization:"));
    }

    #[tokio::test]
    async fn content_refuses_a_second_redirect_and_redacts_the_response() {
        let (redirected, unexpected) = serve_capture(vec![answer("200 OK", "data")]).await;
        let (storage, downloads) = serve_capture(vec![
            redirect(&format!("{redirected}/?secret-redirect")),
            answer("403 Forbidden", "secret-storage-policy"),
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n".into(),
        ])
        .await;
        let (graph, _) = serve_capture(vec![redirect(&format!("{storage}/?secret-storage"))]).await;
        let graph = Graph::for_tests(&format!("{graph}/v1.0"), 1).await;
        let mut out = Vec::new();
        for status in [Some(302), Some(403), None] {
            let error = graph.organizational_content("drive", "file", 4, &mut out).await.unwrap_err();
            assert_eq!(error.status(), status);
            assert!(!format!("{error} {error:?}").contains("secret"));
            assert!(out.is_empty());
        }
        assert_eq!(downloads.lock().unwrap().len(), 3);
        assert!(unexpected.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn content_caps_both_known_length_and_chunked_downloads() {
        let chunked = concat!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            "3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"
        );
        let (storage, _) = serve_capture(vec![answer("200 OK", "abcde"), chunked.into()]).await;
        let (graph, _) = serve_capture(vec![redirect(&format!("{storage}/download"))]).await;
        let graph = Graph::for_tests(&format!("{graph}/v1.0"), 1).await;
        let mut out = Vec::new();
        for allowed in [b"".as_slice(), b"abc".as_slice()] {
            let error = graph.organizational_content("drive", "file", 3, &mut out).await.unwrap_err();
            assert!(matches!(error, Error::ResponseTooLarge));
            assert_eq!(out, allowed);
        }
    }
}
