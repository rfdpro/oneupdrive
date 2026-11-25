use std::io::{Read as _, Write as _};
use std::ops::{Deref, DerefMut};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicU64, Ordering};

use oneup_ntfs::win;
use oneup_store::{QUALIFICATION_INVENTORY_APP_ID, Store};

use super::*;

const DIRECTORY: &str = "inventory";
const DATABASE: &str = "inventory.db";
const WAL: &str = "inventory.db-wal";
const SHM: &str = "inventory.db-shm";
const JOURNAL: &str = "inventory.db-journal";
const OWNER: &str = "inventory.dpapi";
const CACHE_KIB: u32 = 2048;

/// A provisioned inventory and the profile and path guards it needs to stay open.
pub struct OrgInventoryStore<'profile> {
    // SQLite closes before the files and profile lock are released.
    store: Store,
    _files: [File; 3],
    _directory: File,
    _profile: MutexGuard<'profile, ()>,
}

impl Deref for OrgInventoryStore<'_> {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl DerefMut for OrgInventoryStore<'_> {
    fn deref_mut(&mut self) -> &mut Store {
        &mut self.store
    }
}

impl OrgProfileStore {
    /// Frames the profile's exact authentication metadata and the verified inventory target.
    pub fn inventory_binding(&self, drive_id: &str, root_id: &str) -> Result<String> {
        let profile = self
            .path
            .parent()
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .context("Missing qualification profile name")?;
        let auth = std::str::from_utf8(&self.binding).context("Invalid qualification profile identity")?;
        Ok(serde_json::to_string(&["oneup-org-inventory-target-v1", profile, auth, drive_id, root_id])?)
    }

    /// Opens a profile's only inventory. Call after checking the connected account,
    /// drive and root. The inventory cannot outlive the profile session lock.
    pub fn open_inventory(&self) -> Result<OrgInventoryStore<'_>> {
        self.open_inventory_impl(true)
    }

    /// Opens an existing inventory for qualification without provisioning a new one.
    pub fn open_existing_inventory(&self) -> Result<OrgInventoryStore<'_>> {
        self.open_inventory_impl(false)
    }

    fn open_inventory_impl(&self, create: bool) -> Result<OrgInventoryStore<'_>> {
        let profile = self.inventory_open.try_lock().map_err(|_| anyhow::anyhow!("The inventory is in use."))?;
        let profile_dir = self.path.parent().context("Missing qualification profile directory")?;
        require_unsynced(profile_dir)?;
        let dir = profile_dir.join(DIRECTORY);
        match fs::symlink_metadata(&dir) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !create {
                    bail!("Run org-check inventory for this profile first.");
                }
                self.provision_inventory(profile_dir, &dir)?;
            }
            Err(err) => return Err(err).context("Checking the qualification inventory directory"),
        }
        let directory = pin_directory(&dir, false)?;
        let files = pin_database_files(&dir)?;
        let owner = pin_file(&dir.join(OWNER), FILE_SHARE_READ)?;
        let mut sealed = Vec::new();
        owner.take(MAX_SEALED_BYTES + 1).read_to_end(&mut sealed)?;
        let expected = self.inventory_owner_binding(profile_dir, &dir)?;
        if sealed.len() as u64 > MAX_SEALED_BYTES
            || !oneup_sys::dpapi::unprotect(&sealed).is_ok_and(|binding| *binding == expected)
        {
            bail!("The qualification inventory files do not match their profile.");
        }
        let store = Store::open_claimed_inventory(&dir.join(DATABASE), CACHE_KIB)?;
        Ok(OrgInventoryStore { store, _files: files, _directory: directory, _profile: profile })
    }

    fn provision_inventory(&self, profile_dir: &Path, target: &Path) -> Result<()> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let staging = loop {
            let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = profile_dir.join(format!(".inventory-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err).context("Staging the qualification inventory"),
            }
        };
        let handle = win::open_path_for_change(&staging, true)?;
        let metadata = handle.as_file().metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & NOT_PLAIN != 0 || staging.canonicalize()? != staging {
            bail!("The qualification inventory directory has an unexpected name or location.");
        }
        require_unsynced(&staging)?;
        let database = staging.join(DATABASE);
        let reservation = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&database)?;
        Store::provision_inventory(&database, CACHE_KIB)?;
        drop(reservation);
        for name in [WAL, SHM] {
            File::create_new(staging.join(name))?.sync_all()?;
        }
        let files = pin_database_files(&staging)?;
        let sealed = oneup_sys::dpapi::protect(&self.inventory_owner_binding(profile_dir, &staging)?)?;
        let mut owner = File::create_new(staging.join(OWNER))?;
        owner.write_all(&sealed)?;
        owner.sync_all()?;
        drop(owner);
        drop(files);
        // Publishing last lets a retry use a fresh staging directory after an interrupted bootstrap.
        win::rename_handle(&handle, target).context("Publishing the qualification inventory")
    }

    fn inventory_owner_binding(&self, profile_dir: &Path, inventory_dir: &Path) -> Result<Vec<u8>> {
        let mut binding = b"oneup-org-inventory-v1\n".to_vec();
        binding.extend_from_slice(&self.binding);
        for path in
            [profile_dir.to_owned(), inventory_dir.join(DATABASE), inventory_dir.join(WAL), inventory_dir.join(SHM)]
        {
            let (volume, id) = win::file_id(&win::open_path_for_attributes(&path)?)?;
            binding.extend_from_slice(&volume.to_le_bytes());
            binding.extend_from_slice(&id.to_le_bytes());
        }
        Ok(binding)
    }
}

fn pin_database_files(dir: &Path) -> Result<[File; 3]> {
    if check_file_entry(&dir.join(JOURNAL))? {
        bail!("The qualification inventory has an unexpected rollback journal.");
    }
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let mut database = pin_file(&dir.join(DATABASE), share)?;
    let mut header = [0; 72];
    // Validate SQLite's file header before opening the database with write access.
    database.read_exact(&mut header).context("Reading the qualification inventory header")?;
    if &header[..16] != b"SQLite format 3\0"
        || header[18..20] != [2, 2]
        || header[68..72] != QUALIFICATION_INVENTORY_APP_ID
    {
        bail!("The database is not a qualification inventory.");
    }
    let wal = pin_file(&dir.join(WAL), share)?;
    let shm = pin_file(&dir.join(SHM), share)?;
    Ok([database, wal, shm])
}

fn pin_file(path: &Path, share: u32) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .context("Opening a qualification inventory file")?;
    check_file_handle(path, &file)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn open(namespace: &Path, name: &str) -> OrgProfileStore {
        let tenant = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".parse().unwrap();
        OrgProfileStore::open(namespace, name, &tenant, "user", "app", "scope", true).unwrap()
    }

    #[test]
    fn inventory_is_lazy_locked_and_isolated_by_profile() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let profile = open(&namespace, "lab");
        let dir = namespace.join("profile-lab").join(DIRECTORY);
        assert!(profile.open_existing_inventory().is_err());
        assert!(!dir.exists());
        let mut inventory = profile.open_inventory().unwrap();
        inventory.write_durable(|ops| ops.meta_set_ahead("inventory-test", "committed")).unwrap();
        assert!(profile.open_inventory().is_err());
        assert!(fs::rename(dir.join(WAL), dir.join("swapped")).is_err());
        drop(inventory);
        drop(profile);
        let profile = open(&namespace, "lab");
        let inventory = profile.open_existing_inventory().unwrap();
        assert_eq!(inventory.read(|ops| ops.meta_get("inventory-test")).unwrap().as_deref(), Some("committed"));
        let another = open(&namespace, "other");
        assert!(another.open_inventory().unwrap().read(|ops| ops.meta_get("inventory-test")).unwrap().is_none());
    }

    #[test]
    fn an_unrelated_database_is_left_intact() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let profile = open(&namespace, "lab");
        let dir = namespace.join("profile-lab").join(DIRECTORY);
        fs::create_dir(&dir).unwrap();
        let db = dir.join(DATABASE);
        let unrelated = rusqlite::Connection::open(&db).unwrap();
        unrelated.execute_batch("CREATE TABLE keep_this(content); INSERT INTO keep_this VALUES (1);").unwrap();
        drop(unrelated);
        let original = fs::read(&db).unwrap();
        assert!(profile.open_inventory().is_err());
        assert_eq!(fs::read(&db).unwrap(), original);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn unrelated_or_hard_linked_inventory_sidecars_are_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let profile = open(&namespace, "lab");
        let dir = namespace.join("profile-lab").join(DIRECTORY);
        drop(profile.open_inventory().unwrap());

        let link = fixture.path().join("other-wal-name");
        let wal = dir.join(WAL);
        fs::hard_link(&wal, &link).unwrap();
        assert!(profile.open_inventory().is_err());
        fs::remove_file(link).unwrap();

        let journal = dir.join(JOURNAL);
        fs::write(&journal, b"unrelated journal").unwrap();
        assert!(profile.open_inventory().is_err());
        assert_eq!(fs::read(&journal).unwrap(), b"unrelated journal");
        fs::remove_file(journal).unwrap();

        // Hold the original at another name so the replacement has a separate identity.
        fs::rename(&wal, fixture.path().join("owned-wal")).unwrap();
        fs::write(&wal, b"unrelated WAL").unwrap();
        assert!(profile.open_inventory().is_err());
        assert_eq!(fs::read(&wal).unwrap(), b"unrelated WAL");
    }

    #[test]
    fn an_inventory_directory_junction_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let profile = open(&namespace, "lab");
        let outside = fixture.path().join("unrelated");
        fs::create_dir(&outside).unwrap();
        let dir = namespace.join("profile-lab").join(DIRECTORY);
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&dir)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(profile.open_inventory().is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn committed_inventory_recovers_after_a_process_exits_without_dropping_store() {
        const FIXTURE: &str = "ONEUP_TEST_ORG_INVENTORY_WAL_FIXTURE";
        const PREFIX: &str = "oneup-org-inventory-wal-";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let fixture = Path::new(&path).canonicalize().unwrap();
            assert_eq!(fixture.parent(), Some(std::env::temp_dir().canonicalize().unwrap().as_path()));
            assert!(fixture.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(PREFIX)));
            let profile = open(&fixture.join("lab-namespace"), "lab");
            let mut inventory = profile.open_inventory().unwrap();
            inventory.write_durable(|ops| ops.meta_set_ahead("inventory-test", "committed")).unwrap();
            std::process::exit(0);
        }
        let fixture = tempfile::Builder::new().prefix(PREFIX).tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "org_profile::inventory::tests::committed_inventory_recovers_after_a_process_exits_without_dropping_store"])
            .env(FIXTURE, fixture.path())
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let wal = namespace.join("profile-lab").join(DIRECTORY).join(WAL);
        assert!(fs::metadata(wal).unwrap().len() > 32);
        let profile = open(&namespace, "lab");
        let inventory = profile.open_inventory().unwrap();
        assert_eq!(inventory.read(|ops| ops.meta_get("inventory-test")).unwrap().as_deref(), Some("committed"));
    }
}
