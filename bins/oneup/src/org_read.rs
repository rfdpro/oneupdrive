//! Live reads for a bound organizational inventory.

use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use oneup_graph::{DriveKind, Error, Graph, TokenStore};
use oneup_remote::organization::InventoryFile;
use zeroize::Zeroizing;

use crate::org_profile::OrgProfileStore;

const MAX_FOLDER_DEPTH: usize = 256;

pub async fn require_drive(graph: &Graph, drive_id: &str) -> Result<()> {
    let drive = graph.drive_by_id(drive_id).await.map_err(safe_error)?;
    if !matches!(drive.kind(), DriveKind::Business | DriveKind::DocumentLibrary) || drive.id != drive_id {
        bail!("the requested drive is not the work or school drive or SharePoint library returned by Graph");
    }
    Ok(())
}

pub async fn inventory_root(graph: &Graph, drive_id: &str) -> Result<String> {
    require_drive(graph, drive_id).await?;
    let root = graph.drive_root(drive_id).await.map_err(safe_error)?;
    if root.id.is_empty() || root.folder.is_none() || root.is_deleted() || !root.is_root() {
        bail!("Graph did not return the requested drive's root folder");
    }
    Ok(root.id)
}

pub struct Scope<'a> {
    pub graph: &'a Graph,
    pub drive: &'a str,
    pub root: &'a str,
    pub folder: &'a str,
}

impl Scope<'_> {
    pub async fn verify_folder(&self, folder: &str) -> Result<()> {
        let mut current = folder.to_owned();
        let mut in_scope = false;
        let mut visited = HashSet::new();
        for _ in 0..MAX_FOLDER_DEPTH {
            in_scope |= current == self.folder;
            if current == self.root {
                if in_scope {
                    let root = self.graph.drive_root(self.drive).await.map_err(safe_error)?;
                    if root.id == self.root && root.is_root() && root.is_folder() && !root.is_deleted() {
                        return Ok(());
                    }
                }
                break;
            }
            if !visited.insert(current.clone()) {
                break;
            }
            let folder = self.graph.organizational_folder(self.drive, &current).await.map_err(safe_error)?;
            current = folder
                .parent_id()
                .filter(|id| !id.is_empty())
                .context("Graph did not identify the containing folder.")?
                .to_owned();
        }
        bail!("The file is outside the selected folder or its location could not be verified.");
    }

    async fn verify_file(&self, item_id: &str, expected: &InventoryFile) -> Result<()> {
        let item = self.graph.organizational_file(self.drive, item_id).await.map_err(safe_error)?;
        if item.parent_id() != Some(&expected.parent_id)
            || item.e_tag.as_deref() != Some(&expected.etag)
            || item.size.and_then(|size| u64::try_from(size).ok()) != Some(expected.size)
            || item.quick_xor_hash() != Some(expected.quickxor)
        {
            bail!("The file changed. Refresh the inventory and try again.");
        }
        // An ancestor can move without the file's own metadata changing.
        self.verify_folder(&expected.parent_id).await
    }

    /// Write only to a private staging sink. Expose the bytes only on success.
    pub async fn download(
        &self,
        item_id: &str,
        expected: &InventoryFile,
        staging: &mut (dyn Write + Send),
    ) -> Result<u64> {
        self.verify_file(item_id, expected).await?;
        let mut sink = HashingSink { inner: staging, hash: oneup_hash::QuickXorHash::new() };
        let bytes = self
            .graph
            .organizational_content(self.drive, item_id, expected.size, &mut sink)
            .await
            .map_err(content_error)?;
        if bytes != expected.size || sink.hash.len() != expected.size || sink.hash.finalize() != expected.quickxor {
            bail!("The download did not match the saved file version.");
        }
        self.verify_file(item_id, expected).await?;
        Ok(bytes)
    }
}

struct HashingSink<'a> {
    inner: &'a mut (dyn Write + Send),
    hash: oneup_hash::QuickXorHash,
}

impl Write for HashingSink<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn content_error(error: Error) -> anyhow::Error {
    match error {
        Error::ResponseTooLarge => anyhow!("The file download exceeded the saved size."),
        Error::Status { status: 403, .. } => anyhow!("Access to the organizational file was denied."),
        other => safe_error(other),
    }
}

pub fn safe_error(error: Error) -> anyhow::Error {
    match error {
        Error::ClaimsChallenge | Error::ResponseTooLarge => error.into(),
        Error::Status { status, .. } => anyhow!("Microsoft returned HTTP {status}"),
        Error::Invalid(message) => anyhow!("{message}"),
        Error::Auth(_) | Error::NotSignedIn => anyhow!("Microsoft 365 sign-in was not completed"),
        Error::Json(_) => anyhow!("Microsoft returned an unexpected response"),
        Error::Io(_) | Error::Sys(_) => anyhow!("Local sign-in or profile storage failed"),
        _ => anyhow!("the request to Microsoft did not complete"),
    }
}

const MAX_BOOKMARK_BYTES: usize = 64 * 1024;
const MAX_SEALED_BYTES: usize = MAX_BOOKMARK_BYTES + 4096;

pub fn seal_bookmark(binding: &str, link: &str) -> Result<String> {
    let size = binding.len().saturating_add(link.len()).saturating_add(1);
    if binding.contains('\n') || link.is_empty() || size > MAX_BOOKMARK_BYTES {
        bail!("invalid inventory bookmark");
    }
    let mut plain = Zeroizing::new(Vec::with_capacity(size));
    plain.extend_from_slice(binding.as_bytes());
    plain.push(b'\n');
    plain.extend_from_slice(link.as_bytes());
    let sealed = oneup_sys::dpapi::protect(&plain).context("encrypting the inventory bookmark")?;
    if sealed.len() > MAX_SEALED_BYTES {
        bail!("the encrypted inventory bookmark exceeds the size limit");
    }
    Ok(serde_json::to_string(&sealed)?)
}

pub fn open_bookmark(binding: &str, sealed: &str) -> Result<String> {
    let invalid = || anyhow::anyhow!("invalid stored inventory bookmark");
    if sealed.len() > MAX_SEALED_BYTES * 4 + 2 {
        return Err(invalid());
    }
    let sealed: Vec<u8> = serde_json::from_str(sealed).map_err(|_| invalid())?;
    if sealed.len() > MAX_SEALED_BYTES {
        return Err(invalid());
    }
    let plain = oneup_sys::dpapi::unprotect(&sealed).map_err(|_| invalid())?;
    if plain.len() > MAX_BOOKMARK_BYTES {
        return Err(invalid());
    }
    let link = plain.strip_prefix(binding.as_bytes()).and_then(|rest| rest.strip_prefix(b"\n")).ok_or_else(invalid)?;
    let link = std::str::from_utf8(link).map_err(|_| invalid())?;
    if link.is_empty() {
        return Err(invalid());
    }
    Ok(link.to_owned())
}

/// Keep the locked profile alive while Graph holds the token store.
pub fn shared_token_store(profile: &Arc<OrgProfileStore>) -> Box<dyn TokenStore> {
    Box::new(SharedProfile(Arc::clone(profile)))
}

struct SharedProfile(Arc<OrgProfileStore>);

impl TokenStore for SharedProfile {
    fn load(&self) -> oneup_graph::Result<Option<String>> {
        self.0.load()
    }

    fn save(&self, refresh_token: &str) -> oneup_graph::Result<()> {
        self.0.save(refresh_token)
    }

    fn clear(&self) -> oneup_graph::Result<()> {
        self.0.clear()
    }

    fn note_refused(&self, refused: bool) -> oneup_graph::Result<()> {
        self.0.note_refused(refused)
    }
}
