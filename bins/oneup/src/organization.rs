//! A work or school account and its selected sync root in a normal data folder.

use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use oneup_graph::auth::{OrganizationalUserId, TenantId};
use oneup_graph::{Aimd, Auth, Graph};
use oneup_store::Store;
use sha2::{Digest, Sha256};

use crate::{org_profile::OrgProfileStore, org_read};

const ACCOUNT: &str = "work-account.dpapi";
const SIGN_IN: &str = "work-sign-in";
const TARGET: &str = "sync.organizational_target";
const SCOPE: &str = "Files.ReadWrite.All Sites.Read.All offline_access User.Read";

#[derive(PartialEq, Eq)]
pub struct Account {
    pub tenant: TenantId,
    pub user: OrganizationalUserId,
    pub client: String,
}

impl Account {
    fn fingerprint(&self) -> String {
        let value = format!("{}\n{}\n{}\n{SCOPE}", self.tenant, self.user, self.client);
        format!("{:x}", Sha256::digest(value.as_bytes()))
    }

    pub fn auth(&self, dir: &Path, sign_in: bool) -> Result<Arc<Auth>> {
        let profile = Arc::new(OrgProfileStore::open(
            &dir.join(SIGN_IN),
            "account",
            &self.tenant,
            &self.user.to_string(),
            &self.client,
            SCOPE,
            sign_in,
        )?);
        Ok(Arc::new(Auth::new_for_organizational_user(
            self.client.clone(),
            SCOPE,
            org_read::shared_token_store(&profile),
            self.tenant.clone(),
            self.user.clone(),
        )?))
    }
}

pub async fn sign_in(auth: &Auth) -> Result<()> {
    eprintln!("In the browser, sign in with the selected work or school account.");
    let (launch_error, error) = tokio::sync::oneshot::channel();
    let launch = |url: &str| {
        if let Err(e) = std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", url]).spawn() {
            let _ = launch_error.send(e);
        }
    };
    tokio::select! {
        signed_in = auth.sign_in_with_browser(true, launch) => signed_in.map_err(org_read::safe_error),
        Ok(error) = error => Err(error).context("Opening the browser"),
    }
}

fn directory_key(dir: &Path) -> Result<String> {
    let (volume, id) = oneup_ntfs::win::file_id(&oneup_ntfs::win::open_path_for_attributes(dir)?)?;
    Ok(format!("{volume:016x}{:032x}", id.0))
}

pub fn is_work(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(dir.join(ACCOUNT)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub fn signed_in(dir: &Path) -> bool {
    let token = match is_work(dir) {
        Ok(true) => dir.join(SIGN_IN).join("profile-account").join("qualification.dpapi"),
        Ok(false) => dir.join("token.dpapi"),
        Err(_) => return false,
    };
    oneup_graph::usable_sign_in(&token)
}

pub fn read(dir: &Path) -> Result<Option<Account>> {
    if !is_work(dir)? {
        return Ok(None);
    }
    oneup_cfapi::expose_placeholders()?;
    let mut file = OpenOptions::new().read(true).share_mode(1).custom_flags(0x0020_0000).open(dir.join(ACCOUNT))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.file_attributes() & oneup_ntfs::dirent::NOT_PLAIN == 0,
        "Invalid work account file."
    );
    let mut sealed = Vec::new();
    (&mut file).take(16_385).read_to_end(&mut sealed)?;
    ensure!(sealed.len() <= 16_384, "Invalid work account file.");
    let opened = oneup_sys::dpapi::unprotect(&sealed)?;
    let [version, identity, tenant, user, client]: [String; 5] =
        serde_json::from_slice(&opened).context("Invalid work account file")?;
    ensure!(version == "oneup-work-account-v1", "Unsupported work account file.");
    ensure!(directory_key(dir)? == identity, "The work account belongs to another data folder.");
    Ok(Some(Account { tenant: tenant.parse()?, user: user.parse()?, client }))
}

/// Refuse account types that already own this directory before opening its lock or database.
pub fn check_new_account(dir: &Path) -> Result<()> {
    ensure!(
        !crate::test_account::same_dir(dir, &crate::test_account::default_dir()?)
            && !crate::vaultpair::is_child_dir(dir)
            && !crate::org_pilot::is_pilot(dir)?
            && crate::test_account::load(dir)?.is_none(),
        "Choose a separate data folder for this work or school account."
    );
    for file in ["token.dpapi", crate::setup::SHARED_MARKER, crate::accounts::SIGNED_IN_FILE] {
        ensure!(!dir.join(file).try_exists()?, "This data folder is already used by a Microsoft account.");
    }
    Ok(())
}

/// Run under the data folder lease. An existing identity survives logout.
pub fn register(dir: &Path, account: &Account) -> Result<()> {
    if let Some(saved) = read(dir)? {
        ensure!(saved == *account, "Use a separate data folder for a different work account or application.");
        return Ok(());
    }
    check_new_account(dir)?;
    let canonical = dir.canonicalize()?;
    let _pin = crate::org_profile::pin_directory(&canonical, false)?;
    crate::org_profile::require_unsynced(&canonical)?;
    if dir.join("state.db").try_exists()? {
        let store = crate::setup::open_store(dir, 1024)?;
        ensure!(
            store.read(|ops| Ok(ops.meta_get(crate::sync::KEY_LOCAL)?.is_none()
                && ops.local_root()?.is_none()
                && !ops.has_remote_entries()?
                && !ops.has_sync_state()?))?,
            "This data folder already contains sync state."
        );
    }
    let value = serde_json::to_vec(&[
        "oneup-work-account-v1",
        &directory_key(&canonical)?,
        &account.tenant.to_string(),
        &account.user.to_string(),
        &account.client,
    ])?;
    crate::ownfile::write(&canonical.join(ACCOUNT), &oneup_sys::dpapi::protect(&value)?)?;
    Ok(())
}

struct Target {
    drive: String,
    root: String,
    folder: String,
}

fn target(store: &Store, account: &Account) -> Result<Option<Target>> {
    let Some(saved) = store.read(|ops| ops.meta_get(TARGET))? else { return Ok(None) };
    let [version, who, drive, root, folder]: [String; 5] = serde_json::from_str(&saved)?;
    ensure!(
        version == "oneup-work-target-v1" && who == account.fingerprint(),
        "The sync target belongs to another account."
    );
    if let Some(row) = store.read(|ops| ops.remote_root())? {
        ensure!(row.id == folder, "The work sync target differs from the saved remote tree.");
    }
    Ok(Some(Target { drive, root, folder }))
}

/// Select once from Graph IDs. Reopening a pair verifies the same drive and folder.
pub async fn graph(
    dir: &Path,
    account: &Account,
    store: &mut Store,
    limiter: Arc<Aimd>,
    selected: Option<(&str, Option<&str>)>,
) -> Result<Arc<Graph>> {
    let saved = target(store, account)?;
    let (drive, folder) = match (&saved, selected) {
        (Some(saved), Some((drive, folder))) => {
            ensure!(
                drive == saved.drive && folder.unwrap_or(&saved.root) == saved.folder,
                "This data folder already syncs a different drive or folder."
            );
            (drive, Some(saved.folder.as_str()))
        }
        (Some(saved), None) => (saved.drive.as_str(), Some(saved.folder.as_str())),
        (None, Some(selection)) => {
            ensure!(
                store.read(|ops| Ok(ops.meta_get(crate::sync::KEY_LOCAL)?.is_none()
                    && !ops.has_remote_entries()?
                    && !ops.has_sync_state()?))?,
                "Select a work sync target in an unused data folder."
            );
            selection
        }
        (None, None) => anyhow::bail!("Select a work drive with oneup sync --drive-id."),
    };
    let graph = Graph::new(crate::setup::http()?, account.auth(dir, false)?, limiter);
    let root = org_read::inventory_root(&graph, drive).await?;
    if let Some(saved) = &saved {
        ensure!(saved.root == root, "The work drive's root changed.");
    }
    let folder = folder.unwrap_or(&root);
    org_read::Scope { graph: &graph, drive, root: &root, folder }.verify_folder(folder).await?;
    if saved.is_none() {
        let data = serde_json::to_string(&["oneup-work-target-v1", &account.fingerprint(), drive, &root, folder])?;
        store.write(|ops| ops.meta_set(TARGET, &data))?;
    }
    Ok(Arc::new(graph.organizational_sync(drive, folder, folder == root)))
}

pub fn saved_graph(dir: &Path, account: &Account, store: &Store, limiter: Arc<Aimd>) -> Result<Arc<Graph>> {
    let target = target(store, account)?.context("Run oneup sync to choose a work drive or folder first.")?;
    let auth = account.auth(dir, false)?;
    if !auth.is_signed_in()? {
        return Err(oneup_graph::Error::NotSignedIn.into());
    }
    Ok(Arc::new(Graph::new(crate::setup::http()?, auth, limiter).organizational_sync(
        &target.drive,
        &target.folder,
        target.folder == target.root,
    )))
}

pub fn pin_data(dir: &Path) -> Result<File> {
    crate::org_profile::pin_directory(&dir.canonicalize().context("Opening the work account data folder")?, false)
}

pub fn check_local(dir: &Path, local: &Path) -> Result<()> {
    use oneup_local::coexist::is_within;

    let local = local.canonicalize().context("Create the local sync folder first.")?;
    let data = dir.canonicalize()?;
    let overlaps = |a: &Path, b: &Path| is_within(a, b) || is_within(b, a);
    ensure!(!overlaps(&local, &data), "Choose separate sync and data folders.");
    let mut others = crate::datafolders::all_strict()?;
    others.extend(crate::accounts::list().into_iter().map(|account| account.dir));
    for other in others {
        if crate::test_account::same_dir(&other, &data) {
            continue;
        }
        let db = other.join("state.db");
        if db.try_exists()?
            && let Some(root) = Store::peek_meta(&db, crate::sync::KEY_LOCAL)?
        {
            let root = Path::new(&root);
            let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
            ensure!(
                !overlaps(&local, &canonical_root) && !overlaps(&data, &canonical_root),
                "Choose folders outside the other account's sync folder."
            );
        }
        let other = other.canonicalize().unwrap_or(other);
        ensure!(
            !overlaps(&local, &other) && !overlaps(&data, &other),
            "Choose folders outside the other account's data folder."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            tenant: "01111111-1111-4111-8111-111111111111".parse().unwrap(),
            user: "02222222-2222-4222-8222-222222222222".parse().unwrap(),
            client: "03333333-3333-4333-8333-333333333333".into(),
        }
    }

    #[test]
    fn account_and_credentials_stay_bound_through_sign_out() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("work");
        let _lock = crate::setup::DirLock::acquire(&dir).unwrap();
        let a = account();
        register(&dir, &a).unwrap();
        assert!(read(&dir).unwrap().is_some_and(|saved| saved == a));
        assert!(!signed_in(&dir));
        let profile = a.auth(&dir, true).unwrap();
        assert!(!profile.is_signed_in().unwrap());
        drop(profile);
        let credentials = OrgProfileStore::open(
            &dir.join(SIGN_IN),
            "account",
            &a.tenant,
            &a.user.to_string(),
            &a.client,
            SCOPE,
            true,
        )
        .unwrap();
        use oneup_graph::TokenStore;
        credentials.save("fixture-refresh").unwrap();
        assert!(signed_in(&dir));
        credentials.note_refused(true).unwrap();
        assert!(!signed_in(&dir));
        credentials.save("fixture-renewed").unwrap();
        assert!(signed_in(&dir));
        credentials.clear().unwrap();
        assert!(!signed_in(&dir));
        drop(credentials);
        assert!(read(&dir).unwrap().is_some_and(|saved| saved == a));
        let mut other = account();
        other.user = "04444444-4444-4444-8444-444444444444".parse().unwrap();
        assert!(register(&dir, &other).is_err());
        let copy = home.path().join("copied");
        fs::create_dir(&copy).unwrap();
        fs::copy(dir.join(ACCOUNT), copy.join(ACCOUNT)).unwrap();
        assert!(read(&copy).is_err());
    }

    #[test]
    fn target_requires_same_account_and_rejects_a_conflicting_tree() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db"), 1024).unwrap();
        let a = account();
        let data =
            serde_json::to_string(&["oneup-work-target-v1", &a.fingerprint(), "drive", "root", "folder"]).unwrap();
        store.write(|ops| ops.meta_set(TARGET, &data)).unwrap();
        let saved = target(&store, &a).unwrap().unwrap();
        assert_eq!((saved.drive.as_str(), saved.root.as_str(), saved.folder.as_str()), ("drive", "root", "folder"));
        let mut other = account();
        other.client.push('x');
        assert!(target(&store, &other).is_err());
        store
            .write(|ops| {
                ops.upsert_item(
                    &oneup_store::RemoteRow {
                        id: "wrong-folder".into(),
                        parent_id: None,
                        name: String::new(),
                        kind: oneup_store::Kind::Root,
                        size: 0,
                        etag: None,
                        qxh: None,
                        mtime_ms: None,
                    },
                    false,
                )
            })
            .unwrap();
        assert!(target(&store, &a).is_err());
    }
}
