//! A temporary sync pair bound to a dedicated organizational lab profile.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use oneup_graph::{Aimd, Auth, Graph};
use oneup_ntfs::dirent::NOT_PLAIN;
use sha2::{Digest, Sha256};

use crate::{org_profile::OrgProfileStore, org_read, setup, sync};

pub const SCOPE: &str = "Files.ReadWrite.All Sites.ReadWrite.All offline_access User.Read";
const PREFIX: &str = "oneup-org-pilot-";
const MANIFEST: &str = "org-pilot.dpapi";
const STORE_BINDING: &str = "sync.org_pilot";
const OPEN_POINT: u32 = 0x0020_0000;
const DIRECTORY: u32 = 0x0200_0000;
const LIMIT: u64 = 32 * 1024;

pub struct Account {
    pub client: String,
    pub tenant: String,
    pub user: String,
    pub profile: String,
}

pub struct Target {
    pub drive: String,
    pub root: String,
    pub parent: String,
    pub container_parent: String,
    pub container_name: String,
    pub folder: String,
    pub name: String,
}

struct Binding {
    account: Account,
    target: Target,
    workspace_id: String,
    files_id: String,
}

type SavedBinding = (String, [String; 4], [String; 7], [String; 2]);

impl Binding {
    fn encode(&self) -> Result<Vec<u8>> {
        let a = &self.account;
        let t = &self.target;
        Ok(serde_json::to_vec(&(
            "oneup-org-pilot-v1",
            [&a.client, &a.tenant, &a.user, &a.profile],
            [&t.drive, &t.root, &t.parent, &t.container_parent, &t.container_name, &t.folder, &t.name],
            [&self.workspace_id, &self.files_id],
        ))?)
    }

    fn decode(opened: &[u8]) -> Result<Self> {
        let (
            version,
            [client, tenant, user, profile],
            [drive, root, parent, container_parent, container_name, folder, name],
            [workspace_id, files_id],
        ): SavedBinding = serde_json::from_slice(opened)?;
        ensure!(version == "oneup-org-pilot-v1", "Unsupported organizational pilot binding.");
        Ok(Self {
            account: Account { client, tenant, user, profile },
            target: Target { drive, root, parent, container_parent, container_name, folder, name },
            workspace_id,
            files_id,
        })
    }
}

pub struct Pilot {
    dir: PathBuf,
    binding: Binding,
    _workspace: File,
    _files: File,
    _manifest: File,
}

#[derive(clap::Parser)]
#[command(name = "oneup org-pilot", about = "Run a disposable organizational sync pair")]
pub struct Args {
    #[arg(long)]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    Preview,
    Pair {
        #[arg(long)]
        on_demand: bool,
    },
    Sync,
    Edit {
        revision: u8,
    },
    MoveOut,
    Files,
    Offline,
    Cleanup,
}

pub async fn run(args: Args) -> Result<()> {
    let pilot = Pilot::open(&args.data_dir)?;
    let _lock = setup::DirLock::acquire(&pilot.dir)?;
    match args.command {
        Command::Preview => pilot.sync(true, false, false).await,
        Command::Pair { on_demand } => pilot.sync(false, true, on_demand).await,
        Command::Sync => pilot.sync(false, false, false).await,
        Command::Edit { revision } => pilot.cloud_edit(Some(revision)).await,
        Command::MoveOut => pilot.cloud_edit(None).await,
        Command::Files => pilot.files().await,
        Command::Offline => pilot.turn_off().await,
        Command::Cleanup => pilot.cleanup().await,
    }
}

fn identity(path: &Path) -> Result<String> {
    let (volume, id) = oneup_ntfs::win::file_id(&oneup_ntfs::win::open_path_for_attributes(path)?)?;
    Ok(format!("{volume:016x}{:032x}", id.0))
}

fn pin(path: &Path, plain: bool) -> Result<File> {
    let file = OpenOptions::new().read(true).share_mode(3).custom_flags(OPEN_POINT | DIRECTORY).open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_dir() && path.canonicalize()? == path, "The pilot directory moved or changed type.");
    if metadata.file_attributes() & NOT_PLAIN != 0 {
        ensure!(
            !plain && oneup_cfapi::provider::registration_checked(path)?.is_some(),
            "The pilot directory has an unexpected reparse point."
        );
    }
    Ok(file)
}

fn check_workspace(path: &Path) -> Result<PathBuf> {
    let temp = std::env::temp_dir().canonicalize()?;
    let path = path.canonicalize()?;
    let name = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_prefix(PREFIX));
    ensure!(
        path.parent() == Some(&temp)
            && name.is_some_and(|id| id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "Use a temporary workspace created by the organizational pilot."
    );
    ensure!(oneup_cfapi::provider::registration_checked(&path)?.is_none(), "The pilot state is inside a sync root.");
    Ok(path)
}

pub fn create_workspace(nonce: u64) -> Result<PathBuf> {
    let temp = std::env::temp_dir().canonicalize()?;
    let path = temp.join(format!("{PREFIX}{nonce:016x}"));
    fs::create_dir(&path)?;
    let path = check_workspace(&path)?;
    fs::create_dir(path.join("files"))?;
    Ok(path)
}

pub fn bind(path: &Path, account: Account, target: Target) -> Result<()> {
    let dir = check_workspace(path)?;
    let files = dir.join("files");
    let _workspace = pin(&dir, true)?;
    let _files = pin(&files, true)?;
    let binding = Binding { account, target, workspace_id: identity(&dir)?, files_id: identity(&files)? };
    let sealed = oneup_sys::dpapi::protect(&binding.encode()?)?;
    ensure!(sealed.len() as u64 <= LIMIT, "The pilot binding is too large.");
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(OPEN_POINT)
        .open(dir.join(MANIFEST))?;
    marker.write_all(&sealed)?;
    marker.sync_all()?;
    Ok(())
}

pub fn is_pilot(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path.join(MANIFEST)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

impl Pilot {
    pub fn open(path: &Path) -> Result<Self> {
        oneup_cfapi::expose_placeholders()?;
        let dir = check_workspace(path)?;
        let workspace = pin(&dir, true)?;
        let files_path = dir.join("files");
        let files = pin(&files_path, false)?;
        let path = dir.join(MANIFEST);
        let mut marker = OpenOptions::new().read(true).share_mode(1).custom_flags(OPEN_POINT).open(&path)?;
        let metadata = marker.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.file_attributes() & NOT_PLAIN == 0
                && oneup_sys::fs_links::all_links(&path)?.len() == 1,
            "The pilot binding is not an ordinary file."
        );
        let mut sealed = Vec::new();
        (&mut marker).take(LIMIT + 1).read_to_end(&mut sealed)?;
        ensure!(sealed.len() as u64 <= LIMIT, "The pilot binding is too large.");
        let opened = oneup_sys::dpapi::unprotect(&sealed)?;
        let binding = Binding::decode(&opened)?;
        ensure!(
            binding.workspace_id == identity(&dir)? && binding.files_id == identity(&files_path)?,
            "The pilot binding belongs to a different workspace."
        );
        Ok(Self { dir, binding, _workspace: workspace, _files: files, _manifest: marker })
    }

    async fn cloud(&self, limiter: Arc<Aimd>) -> Result<Graph> {
        let a = &self.binding.account;
        let tenant = a.tenant.parse()?;
        let namespace = oneup_sys::known::local_app_data()?.join("OneUpDriveOrgQualification");
        let profile =
            Arc::new(OrgProfileStore::open(&namespace, &a.profile, &tenant, &a.user, &a.client, SCOPE, false)?);
        let auth = Auth::new_for_organizational_user(
            a.client.clone(),
            SCOPE,
            org_read::shared_token_store(&profile),
            tenant,
            a.user.parse()?,
        )?;
        Ok(Graph::new(setup::http()?, Arc::new(auth), limiter))
    }

    async fn folder(&self, graph: &Graph) -> Result<oneup_graph::DriveItem> {
        let t = &self.binding.target;
        let root = org_read::inventory_root(graph, &t.drive).await?;
        ensure!(root == t.root && root != t.folder, "The pilot drive root changed.");
        let folder = graph.organizational_folder(&t.drive, &t.folder).await.map_err(org_read::safe_error)?;
        ensure!(
            folder.name.as_deref() == Some(&t.name) && folder.parent_id() == Some(&t.parent),
            "The pilot folder moved or changed names."
        );
        self.container(graph).await?;
        org_read::Scope { graph, drive: &t.drive, root: &root, folder: &t.folder }.verify_folder(&t.folder).await?;
        Ok(folder)
    }

    async fn container(&self, graph: &Graph) -> Result<oneup_graph::DriveItem> {
        let t = &self.binding.target;
        let container = graph.organizational_folder(&t.drive, &t.parent).await.map_err(org_read::safe_error)?;
        ensure!(
            container.name.as_deref() == Some(&t.container_name) && container.parent_id() == Some(&t.container_parent),
            "The synthetic container changed."
        );
        Ok(container)
    }

    pub async fn graph(&self, limiter: Arc<Aimd>) -> Result<Arc<Graph>> {
        let graph = self.cloud(limiter).await?;
        self.folder(&graph).await?;
        let t = &self.binding.target;
        Ok(Arc::new(graph.organizational_pilot(&t.drive, &t.folder)))
    }

    fn store_key(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(self.binding.encode()?)))
    }

    fn bind_store(&self, store: &mut oneup_store::Store) -> Result<()> {
        let key = self.store_key()?;
        let saved = store.read(|ops| ops.meta_get(STORE_BINDING))?;
        if let Some(saved) = saved {
            ensure!(saved == key, "The database belongs to a different pilot.");
            if store.read(|ops| ops.meta_get(sync::KEY_LOCAL))?.is_some() {
                self.verify_pair(store)?;
            }
        } else {
            let unused = store.read(|ops| {
                Ok(ops.meta_get(sync::KEY_LOCAL)?.is_none()
                    && ops.meta_get(sync::KEY_REMOTE)?.is_none()
                    && ops.local_root()?.is_none()
                    && !ops.has_remote_entries()?
                    && !ops.has_sync_state()?)
            })?;
            ensure!(unused, "The database was previously used by a different pair.");
            store.write(|ops| ops.meta_set(STORE_BINDING, &key))?;
        }
        Ok(())
    }

    fn verify_pair(&self, store: &oneup_store::Store) -> Result<()> {
        let key = self.store_key()?;
        let saved = store.read(|ops| ops.meta_get(STORE_BINDING))?;
        ensure!(saved.as_deref() == Some(&key), "The database belongs to a different pilot.");
        let pair = sync::pairing(store)?;
        let files = self.dir.join("files");
        let local = store.read(|ops| ops.local_root())?.context("The pilot's local scan is missing.")?;
        ensure!(
            pair.local.canonicalize()? == files
                && pair.remote == "/"
                && Path::new(&local.path).canonicalize()? == files,
            "The database's recorded pair differs from the pilot binding."
        );
        Ok(())
    }

    pub fn verify_agent_pair(&self) -> Result<()> {
        let state = fs::symlink_metadata(self.dir.join("state.db"))?;
        ensure!(
            state.is_file() && state.file_attributes() & NOT_PLAIN == 0,
            "The pilot database has an unexpected file type."
        );
        self.verify_pair(&setup::open_store(&self.dir, 1024)?)
    }

    pub async fn cleanup(&self) -> Result<()> {
        let graph = self.cloud(Aimd::new(1, 1)).await?;
        let folder = self.container(&graph).await?;
        let etag = folder.e_tag.as_deref().filter(|s| !s.is_empty()).context("The pilot folder has no eTag.")?;
        let t = &self.binding.target;
        let graph = graph.scoped(Some(&t.drive), &t.folder);
        graph.delete_item(&t.parent, etag).await.map_err(org_read::safe_error)?;
        ensure!(
            graph.item(&t.parent).await.map_err(org_read::safe_error)?.is_none(),
            "The pilot folder is still present."
        );
        println!("The synthetic cloud folder was recycled.");
        Ok(())
    }

    pub async fn files(&self) -> Result<()> {
        let graph = self.graph(Aimd::new(1, 1)).await?;
        let t = &self.binding.target;
        let page = graph.drive_children_page(&t.drive, &t.folder, None).await.map_err(org_read::safe_error)?;
        ensure!(page.next_link.is_none(), "The pilot has too many entries to inspect.");
        let mut files = Vec::new();
        for item in page.value.into_iter().filter(|item| !item.is_folder()) {
            let item = graph.organizational_file(&t.drive, &item.id).await.map_err(org_read::safe_error)?;
            files.push(serde_json::json!({"name": item.name, "quickxor": item.quick_xor_hash(), "size": item.size}));
        }
        println!("{}", serde_json::json!({"files": files}));
        Ok(())
    }

    pub async fn cloud_edit(&self, revision: Option<u8>) -> Result<()> {
        let graph = self.graph(Aimd::new(1, 1)).await?;
        let t = &self.binding.target;
        let name = "cloud-note.txt";
        let before = graph.child_named(&t.folder, name).await.map_err(org_read::safe_error)?;
        let before = if let Some(item) = before {
            let direct = graph.organizational_file(&t.drive, &item.id).await.map_err(org_read::safe_error)?;
            ensure!(
                direct.parent_id() == Some(&t.folder) && direct.name.as_deref() == Some(name),
                "Unexpected fixture identity."
            );
            let etag = direct.e_tag.filter(|s| !s.is_empty()).context("The fixture has no eTag.")?;
            Some((direct.id, etag))
        } else {
            None
        };
        if let Some(revision) = revision {
            let version = format!("synthetic cloud revision {revision}\r\n");
            let old = before.as_ref().map(|(id, tag)| (id.as_str(), tag.as_str()));
            graph.upload_small(&t.folder, name, old, version.as_bytes()).await.map_err(org_read::safe_error)?;
        } else {
            let (id, etag) = before.context("Create the synthetic cloud note first.")?;
            ensure!(
                graph.child_named(&t.parent, name).await?.is_none(),
                "The move destination already contains the note."
            );
            let item = graph.move_item(&id, &etag, &t.parent, name).await.map_err(org_read::safe_error)?;
            ensure!(
                item.id == id && item.parent_id() == Some(&t.parent),
                "The move did not reach the fixture's outside folder."
            );
        }
        Ok(())
    }

    pub async fn sync(&self, dry_run: bool, pair_only: bool, on_demand: bool) -> Result<()> {
        let graph = self.graph(Aimd::new(1, 2)).await?;
        let mut store = setup::open_store(&self.dir, 2048)?;
        self.bind_store(&mut store)?;
        store.write(|ops| ops.meta_set(setup::KEY_PRESET, "none"))?;
        sync::run(
            store,
            graph,
            oneup_rules::ExcludeSet::none(),
            &sync::Options {
                data_dir: self.dir.clone(),
                local: self.dir.join("files"),
                remote: "/".into(),
                dry_run,
                preview_limit: Some(20),
                pair_only,
                review_initial: false,
                on_demand,
                max_rounds: 10,
                answers: sync::Answers::default(),
            },
        )
        .await
    }

    async fn turn_off(&self) -> Result<()> {
        let store = setup::open_store(&self.dir, 2048)?;
        self.verify_pair(&store)?;
        let pair = sync::pairing(&store)?;
        let token = store.read(|ops| ops.meta_get(sync::KEY_TOKEN))?.context("The pilot has not been paired.")?;
        if crate::ondemand::is_on(&pair.local, &token) {
            let graph = self.graph(Aimd::new(1, 2)).await?;
            crate::ondemand::turn_off(&self.dir, store, graph).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_pilot_cannot_adopt_an_existing_sync_database() {
        let fixture = tempfile::tempdir().unwrap();
        let dir = fixture.path().canonicalize().unwrap();
        let files = dir.join("files");
        fs::create_dir(&files).unwrap();
        let pilot = Pilot {
            binding: Binding {
                account: Account {
                    client: "app".into(),
                    tenant: "tenant".into(),
                    user: "user".into(),
                    profile: "lab".into(),
                },
                target: Target {
                    drive: "drive".into(),
                    root: "root".into(),
                    parent: "parent".into(),
                    container_parent: "top".into(),
                    container_name: "outer".into(),
                    folder: "in".into(),
                    name: "sync".into(),
                },
                workspace_id: identity(&dir).unwrap(),
                files_id: identity(&files).unwrap(),
            },
            _workspace: pin(&dir, true).unwrap(),
            _files: pin(&files, true).unwrap(),
            _manifest: tempfile::tempfile().unwrap(),
            dir,
        };
        let mut used = oneup_store::Store::open_in_memory().unwrap();
        used.write(|ops| ops.meta_set(sync::KEY_LOCAL, "previous pair")).unwrap();
        assert!(pilot.bind_store(&mut used).is_err());
        assert!(used.read(|ops| ops.meta_get(STORE_BINDING)).unwrap().is_none());
        let mut fresh = oneup_store::Store::open_in_memory().unwrap();
        pilot.bind_store(&mut fresh).unwrap();
        pilot.bind_store(&mut fresh).unwrap();
        fresh.write(|ops| ops.meta_set(STORE_BINDING, "different binding")).unwrap();
        assert!(pilot.bind_store(&mut fresh).is_err());
    }
}
