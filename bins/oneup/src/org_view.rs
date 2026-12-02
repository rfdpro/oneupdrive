//! An opt-in Cloud Files view of a completed organizational inventory.

use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Seek, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use oneup_cfapi::identity::{Identity, MAX_LEN};
use oneup_cfapi::provider::{self, Cancel, Fetch, FetchPlaceholders, NewPlaceholder, Provider};
use oneup_graph::auth::{OrganizationalUserId, TenantId};
use oneup_graph::{Aimd, Auth, Graph};
use oneup_remote::organization::{InventoryFile, folder_children, inspect_file, inspect_folder};
use oneup_store::{Kind, RemoteRow, Store};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::org_profile::{OrgProfileStore, OrgViewRoot};
use crate::org_read::{Scope, inventory_root, open_bookmark, shared_token_store};

const SCOPE: &str = "Files.Read.All offline_access User.Read";
const PAGE: usize = 128;
const FETCH_QUEUE: usize = 32;
const HYDRATION_CHUNK: usize = 1 << 20;
const NOT_IN_SYNC: i32 = 0xC000_CF08_u32 as i32;
const UNSUCCESSFUL: i32 = 0xC000_CF12_u32 as i32;

#[derive(clap::Parser)]
#[command(name = "oneupd org-view", about = "Serve a read-only organizational inventory in Explorer")]
pub struct Args {
    #[arg(long, env = "ONEUP_CLIENT_ID", hide_env_values = true)]
    client_id: String,
    #[arg(long)]
    tenant: TenantId,
    #[arg(long)]
    user: OrganizationalUserId,
    /// A signed-in profile with a completed inventory
    #[arg(long)]
    profile: String,
    #[arg(long)]
    drive_id: String,
    /// Show this folder instead of the whole drive
    #[arg(long)]
    folder_id: Option<String>,
}

pub async fn run(args: Args, stop: impl Future<Output = std::io::Result<()>>) -> Result<()> {
    let client_id = args.client_id.to_ascii_lowercase();
    let namespace = oneup_sys::known::local_app_data()?.join("OneUpDriveOrgQualification");
    let profile = Arc::new(OrgProfileStore::open(
        &namespace,
        &args.profile.to_ascii_lowercase(),
        &args.tenant,
        &args.user.to_string(),
        &client_id,
        SCOPE,
        false,
    )?);
    let http = crate::setup::http()?;
    let auth =
        Auth::new_for_organizational_user(client_id, SCOPE, shared_token_store(&profile), args.tenant, args.user)?;
    let graph = Arc::new(Graph::new(http, Arc::new(auth), Aimd::new(1, 2)));
    run_view(profile, graph, args.drive_id, args.folder_id, stop).await
}

async fn run_view(
    profile: Arc<OrgProfileStore>,
    graph: Arc<Graph>,
    drive: String,
    folder: Option<String>,
    stop: impl Future<Output = std::io::Result<()>>,
) -> Result<()> {
    let root = inventory_root(&graph, &drive).await?;
    let folder = folder.unwrap_or_else(|| root.clone());
    let binding = profile.inventory_binding(&drive, &root)?;
    let mut inventory = profile.open_existing_inventory()?;
    let snapshot = inspect_folder(&mut inventory, &binding, &root, &folder, &folder)?;
    open_bookmark(&binding, &snapshot.sealed_checkpoint)?;
    let target = Arc::new(Target { graph, drive, root, folder, binding, checkpoint: snapshot.sealed_checkpoint });
    target.scope().verify_folder(&target.folder).await?;
    let snapshot_id = format!("{:x}", Sha256::digest(target.checkpoint.as_bytes()));
    let view = profile.open_view_root(&target.binding, &target.folder, &snapshot_id)?;
    if !view.is_registered() {
        provider::register_on_demand(view.path(), view.registration_identity())?;
    }
    let (sender, requests) = mpsc::channel(FETCH_QUEUE);
    let _connection = provider::connect_with_population(view.path(), Arc::new(Callbacks(sender)))?;
    println!("Open {} in Explorer. Press Ctrl+C to stop.", view.path().display());
    serve(&mut inventory, &view, target, Arc::clone(&profile), requests, stop).await
}

struct Target {
    graph: Arc<Graph>,
    drive: String,
    root: String,
    folder: String,
    binding: String,
    checkpoint: String,
}

impl Target {
    fn scope(&self) -> Scope<'_> {
        Scope { graph: &self.graph, drive: &self.drive, root: &self.root, folder: &self.folder }
    }

    fn file(&self, inventory: &mut Store, fetch: &Fetch) -> Result<(Identity, InventoryFile)> {
        let identity = Identity::decode(&fetch.identity).context("Invalid file placeholder identity.")?;
        let stored = inspect_file(inventory, &self.binding, &self.root, &self.folder, &identity.item)?;
        if identity.size != fetch.file_size
            || u64::try_from(identity.size).ok() != Some(stored.size)
            || identity.hash != stored.quickxor
            || identity.etag != stored.etag
            || stored.sealed_checkpoint != self.checkpoint
        {
            bail!("The placeholder no longer matches the saved inventory.");
        }
        Ok((identity, stored))
    }
}

enum Request {
    File(Fetch),
    Folder(FetchPlaceholders),
    Cancel(Cancel),
}

struct Callbacks(mpsc::Sender<Request>);

impl Provider for Callbacks {
    fn fetch_data(&self, file: Fetch) {
        let _ = self.0.try_send(Request::File(file));
    }

    fn fetch_placeholders(&self, folder: FetchPlaceholders) {
        let _ = self.0.try_send(Request::Folder(folder));
    }

    fn cancel_fetch(&self, cancel: Cancel) {
        let _ = self.0.try_send(Request::Cancel(cancel));
    }
}

async fn serve(
    inventory: &mut Store,
    view: &OrgViewRoot<'_>,
    target: Arc<Target>,
    profile: Arc<OrgProfileStore>,
    mut requests: mpsc::Receiver<Request>,
    stop: impl Future<Output = std::io::Result<()>>,
) -> Result<()> {
    tokio::pin!(stop);
    let mut downloads = JoinSet::new();
    let mut pending = HashMap::<i64, tokio::task::AbortHandle>::new();
    loop {
        tokio::select! {
            biased;
            result = &mut stop => {
                result?;
                break;
            }
            _ = downloads.join_next(), if !downloads.is_empty() => {
                pending.retain(|_, task| !task.is_finished());
            }
            request = requests.recv() => match request {
                Some(Request::Folder(mut request)) => {
                    let result = tokio::select! {
                        result = &mut stop => { result?; break; }
                        result = tokio::time::timeout(Duration::from_secs(40), populate(inventory, view, &target, &mut request)) => result,
                    };
                    if !matches!(result, Ok(Ok(()))) {
                        tracing::debug!(?result, "organizational folder population refused");
                        request.fail(NOT_IN_SYNC);
                    }
                }
                Some(Request::File(fetch)) => {
                    let key = fetch.transfer_key();
                    // One active staging file per Windows session and profile.
                    if !pending.is_empty() {
                        fetch.fail(UNSUCCESSFUL);
                        continue;
                    }
                    let Ok((identity, metadata)) = target.file(inventory, &fetch) else {
                        fetch.fail(NOT_IN_SYNC);
                        continue;
                    };
                    let target = Arc::clone(&target);
                    let profile = Arc::clone(&profile);
                    let root_path = view.path().to_owned();
                    let abort = downloads.spawn(async move {
                        match hydrate(&fetch, &profile, &target, &root_path, &identity, &metadata).await {
                            Ok(()) => fetch.complete(),
                            Err(error) => {
                                tracing::debug!(%error, "organizational file hydration refused");
                                fetch.fail(NOT_IN_SYNC);
                            }
                        }
                    });
                    pending.insert(key, abort);
                }
                Some(Request::Cancel(cancel)) => {
                    if let Some(task) = pending.get(&cancel.transfer_key) { task.abort(); }
                }
                None => break,
            }
        }
    }
    drop(requests);
    downloads.shutdown().await;
    Ok(())
}

async fn populate(
    inventory: &mut Store,
    view: &OrgViewRoot<'_>,
    target: &Target,
    request: &mut FetchPlaceholders,
) -> Result<()> {
    if request.sync_root_identity != view.registration_identity()
        || u128::from(request.sync_root_file_id as u64) != view.file_id()
    {
        bail!("The directory request is for a different root.");
    }
    let id = if request.is_root() {
        target.folder.clone()
    } else {
        let identity = Identity::decode(&request.identity).context("Invalid directory placeholder identity.")?;
        if identity.size != 0 || identity.hash != [0; 20] || !identity.etag.is_empty() {
            bail!("The directory request identifies a file.");
        }
        identity.item
    };
    let expected = inspect_folder(inventory, &target.binding, &target.root, &target.folder, &id)?;
    if expected.sealed_checkpoint != target.checkpoint {
        bail!("The view no longer matches the saved inventory.");
    }
    target.scope().verify_folder(&id).await?;

    let mut after = None;
    let mut transferred = 0;
    loop {
        let rows = folder_children(inventory, &id, after.as_deref(), PAGE)?;
        let Some(last) = rows.last() else { break };
        after = Some(last.id.clone());
        let identities: Vec<_> = rows.iter().map(placeholder_identity).collect();
        let items: Vec<_> = rows
            .iter()
            .zip(&identities)
            .filter_map(|(row, identity)| {
                Some(NewPlaceholder {
                    name: &row.name,
                    identity: identity.as_deref()?,
                    size: if row.kind == Kind::Folder { 0 } else { row.size },
                    modified: row
                        .mtime_ms
                        .map_or(0, |ms| ms.saturating_mul(10_000).saturating_add(116_444_736_000_000_000)),
                    folder: row.kind == Kind::Folder,
                })
            })
            .collect();
        if !items.is_empty() {
            // Leave the request open until the final empty batch, even when every row is valid.
            request.transfer(&items, expected.child_count.saturating_add(1), false)?;
            transferred += items.len() as u64;
        }
        tokio::task::yield_now().await;
    }
    request.transfer(&[], transferred, true)?;
    Ok(())
}

fn placeholder_identity(row: &RemoteRow) -> Option<Vec<u8>> {
    let stem = row.name.split('.').next()?.trim_end_matches(' ');
    if row.name.encode_utf16().count() > 255
        || oneup_plan::names::is_invalid(&row.name)
        || (!stem.is_empty() && oneup_plan::names::is_invalid(stem))
        || oneup_rules::is_engine_dir(&row.name)
        || row.name.eq_ignore_ascii_case("desktop.ini")
    {
        return None;
    }
    let (etag, size, hash) = match row.kind {
        Kind::Folder => (String::new(), 0, [0; 20]),
        Kind::File if row.size >= 0 => (row.etag.as_ref().filter(|etag| !etag.is_empty())?.clone(), row.size, row.qxh?),
        _ => return None,
    };
    if row.id.is_empty() || row.id.len() + etag.len() > MAX_LEN - 33 {
        return None;
    }
    Some(Identity { item: row.id.clone(), etag, size, hash }.encode())
}

async fn hydrate(
    fetch: &Fetch,
    profile: &OrgProfileStore,
    target: &Target,
    root: &std::path::Path,
    identity: &Identity,
    metadata: &InventoryFile,
) -> Result<()> {
    // Staging and the hydrated file can occupy space together on this volume.
    if oneup_sys::disk::free_bytes(root)? < metadata.size.saturating_mul(2) {
        bail!("There is too little free space to verify this file.");
    }
    let mut staged = profile.create_view_staging_file()?;
    target.scope().download(&identity.item, metadata, &mut staged).await?;
    staged.flush()?;
    staged.rewind()?;
    let mut buffer = vec![0; HYDRATION_CHUNK];
    let mut offset = 0i64;
    while offset < identity.size {
        let length = usize::try_from((identity.size - offset).min(HYDRATION_CHUNK as i64))?;
        staged.read_exact(&mut buffer[..length])?;
        fetch.transfer(offset, &buffer[..length])?;
        offset += length as i64;
        fetch.progress(identity.size, offset);
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
