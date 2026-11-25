//! Office address metadata for a single file in the authenticated tenant.

use serde::Deserialize;
use url::Url;

use super::{Graph, decoded_segment, discovery_id};
use crate::auth::{AuthAuthority, TenantId};
use crate::model::Facet;
use crate::{Error, Result};

const OFFICE_SELECT: &str =
    "id,name,parentReference,file,folder,package,deleted,remoteItem,malware,sharepointIds,webDavUrl,webUrl";

/// Graph address candidates for a direct file in a work or school drive.
/// Names and addresses may be personal. Keep them out of diagnostics.
pub struct OrganizationalOfficeItem {
    name: String,
    web_dav_url: Option<Url>,
    web_url: Option<Url>,
}

impl OrganizationalOfficeItem {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A direct WebDAV address candidate for an Office document URI.
    pub fn web_dav_url(&self) -> Option<&Url> {
        self.web_dav_url.as_ref()
    }

    /// A direct browser address candidate for this file.
    pub fn web_url(&self) -> Option<&Url> {
        self.web_url.as_ref()
    }
}

impl std::fmt::Debug for OrganizationalOfficeItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrganizationalOfficeItem").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfficeItem {
    id: String,
    name: String,
    parent_reference: ParentDrive,
    sharepoint_ids: SharePointItemSite,
    file: Option<Facet>,
    folder: Option<Facet>,
    package: Option<Facet>,
    deleted: Option<Facet>,
    remote_item: Option<Facet>,
    malware: Option<Facet>,
    web_dav_url: Option<String>,
    web_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ParentDrive {
    drive_id: String,
    drive_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharePointItemSite {
    tenant_id: String,
    site_url: String,
}

impl Graph {
    /// Read metadata for one directly addressed file using a tenant-scoped sign-in.
    /// Office uses its own sign-in when opening a candidate address.
    pub async fn organizational_office_item(&self, drive_id: &str, item_id: &str) -> Result<OrganizationalOfficeItem> {
        let AuthAuthority::Tenant(tenant) = self.auth.authority() else {
            return Err(Error::Invalid("Office metadata requires a tenant-scoped sign-in"));
        };
        let drive = self.discovery_drive_url(drive_id)?;
        let item = discovery_id(item_id)?;
        let metadata: OfficeItem = self
            .discovery_get(&format!("{drive}/items/{item}?$select={OFFICE_SELECT}"), None, "Office file lookup")
            .await
            .map_err(|error| match error {
                // A deserialization diagnostic can echo a value from Graph.
                Error::Json(_) => Error::Invalid("invalid Graph Office file metadata"),
                other => other,
            })?;
        metadata.bind(drive_id, item_id, tenant)
    }
}

impl OfficeItem {
    fn bind(self, drive_id: &str, item_id: &str, tenant: &TenantId) -> Result<OrganizationalOfficeItem> {
        if self.id != item_id || self.parent_reference.drive_id != drive_id {
            return Err(Error::Invalid("Graph returned a different Office item or drive"));
        }
        if self.sharepoint_ids.tenant_id.parse::<TenantId>().as_ref().ok() != Some(tenant) {
            return Err(Error::Invalid("Graph returned a file from a different or unidentified tenant"));
        }
        if !matches!(self.parent_reference.drive_type.as_str(), "business" | "documentLibrary")
            || self.name.trim().is_empty()
            || self.file.is_none()
            || self.folder.is_some()
            || self.package.is_some()
            || self.deleted.is_some()
            || self.remote_item.is_some()
            || self.malware.is_some()
        {
            return Err(Error::Invalid("expected a direct file in an organizational drive"));
        }

        let site = sharepoint_url(&self.sharepoint_ids.site_url)
            .ok_or(Error::Invalid("Graph returned an invalid SharePoint site address"))?;
        let web_dav_url = direct_document_url(self.web_dav_url.as_deref(), &site, &self.name);
        let web_url = direct_document_url(self.web_url.as_deref(), &site, &self.name);
        Ok(OrganizationalOfficeItem { name: self.name, web_dav_url, web_url })
    }
}

fn sharepoint_url(raw: &str) -> Option<Url> {
    if !raw.starts_with("https://") || raw.chars().any(|c| c.is_whitespace() || c.is_control() || "|\"\\".contains(c)) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let tenant_host = url.domain()?.strip_suffix(".sharepoint.com")?;
    if tenant_host.is_empty()
        || tenant_host.contains('.')
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url)
}

fn direct_document_url(raw: Option<&str>, site: &Url, name: &str) -> Option<Url> {
    let url = sharepoint_url(raw?)?;
    if url.origin() != site.origin() {
        return None;
    }

    // Compare full path segments to bind the address to this site and file,
    // and reject routing segments used by SharePoint and Office URI handlers.
    let mut segments = url.path_segments()?.map(document_path_segment);
    let site_path = site.path().strip_prefix('/')?.trim_end_matches('/');
    for site_segment in site_path.split_terminator('/') {
        if document_path_segment(site_segment)? != segments.next()?? {
            return None;
        }
    }
    let mut leaf = None;
    for segment in segments {
        leaf = Some(segment?);
    }
    (leaf.as_deref() == Some(name.as_bytes())).then_some(url)
}

fn document_path_segment(segment: &str) -> Option<Vec<u8>> {
    let bytes = decoded_segment(segment)?;
    let safe = !bytes.is_empty()
        && !bytes.eq_ignore_ascii_case(b"_layouts")
        && !bytes.iter().any(|b| b.is_ascii_control() || b"|\"\\/:".contains(b));
    safe.then_some(bytes)
}
