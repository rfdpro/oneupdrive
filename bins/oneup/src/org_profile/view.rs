//! Ownership checks for the profile's isolated Explorer snapshot.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use oneup_cfapi::{PROVIDER_NAME, PlaceholderState, placeholder_state, provider};
use oneup_ntfs::FileId;
use oneup_ntfs::dirent::FILE_ATTRIBUTE_DIRECTORY;
use oneup_ntfs::win;
use sha2::{Digest as _, Sha256};

use super::*;

const VIEW: &str = "explorer";
const MANIFEST: &str = "explorer.dpapi";
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const DELETE: u32 = 0x0001_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

/// The verified view root. Keep it alive while the provider uses its path.
pub struct OrgViewRoot<'profile> {
    path: PathBuf,
    identity: Vec<u8>,
    id: u128,
    registered: bool,
    _directory: File,
    _profile: &'profile OrgProfileStore,
}

impl OrgViewRoot<'_> {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn registration_identity(&self) -> &[u8] {
        &self.identity
    }

    pub fn file_id(&self) -> u128 {
        self.id
    }

    pub fn is_registered(&self) -> bool {
        self.registered
    }
}

impl OrgProfileStore {
    /// Call with the verified inventory binding, folder ID and sealed snapshot digest.
    pub fn open_view_root(&self, binding: &str, scope_id: &str, snapshot_id: &str) -> Result<OrgViewRoot<'_>> {
        if binding.is_empty()
            || scope_id.is_empty()
            || snapshot_id.len() != 64
            || !snapshot_id.bytes().all(|byte| byte.is_ascii_hexdigit())
            || binding.len().saturating_add(scope_id.len()) > (MAX_SEALED_BYTES / 2) as usize
        {
            bail!("Invalid Explorer view identity.");
        }

        let _state = self.lock_state()?;
        let profile_dir = self.view_profile_dir()?;
        let path = profile_dir.join(VIEW);
        let manifest = profile_dir.join(MANIFEST);
        let claimed = check_file_entry(&manifest)?;
        let created_id = if claimed {
            None
        } else {
            match fs::symlink_metadata(&path) {
                Ok(_) => bail!("The Explorer view directory already exists without a profile manifest."),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err).context("Checking the Explorer view directory"),
            }
            Some(publish_directory(profile_dir, &path)?)
        };

        let directory = win::open_path_for_change(&path, true).context("Pinning the Explorer view directory")?;
        let (volume, id) = win::file_id(&directory)?;
        let (attributes, tag) = win::attribute_tag(&directory)?;
        let state = placeholder_state(attributes, tag);
        let cloud_root = state.0 != PlaceholderState::INVALID && state.0 & PlaceholderState::SYNC_ROOT != 0;
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || created_id.is_some_and(|expected| (volume, id) != expected)
            || (attributes & NOT_PLAIN != 0 && !(claimed && cloud_root))
            || path.canonicalize()? != path
        {
            bail!("The Explorer view directory has an unexpected name or location.");
        }
        let (profile_volume, profile_id) = win::file_id(&win::open_path_for_attributes(profile_dir)?)?;
        let mut expected = serde_json::to_vec(&[
            "oneup-org-explorer-v1",
            std::str::from_utf8(&self.binding).context("Invalid qualification profile identity")?,
            binding,
            scope_id,
            snapshot_id,
        ])?;
        expected.extend_from_slice(&profile_volume.to_le_bytes());
        expected.extend_from_slice(&profile_id.to_le_bytes());
        expected.extend_from_slice(&volume.to_le_bytes());
        expected.extend_from_slice(&id.to_le_bytes());
        let mut identity = b"oneup-org-explorer-v1\0".to_vec();
        identity.extend_from_slice(&Sha256::digest(&expected));
        if claimed {
            check_manifest(&manifest, &expected)?;
        }
        let registered = match provider::registration_checked(&path)? {
            Some((name, bytes)) if claimed && name == PROVIDER_NAME && bytes == identity => true,
            Some(_) => bail!("The Explorer view directory is already registered to another sync root."),
            None => false,
        };
        if attributes & NOT_PLAIN != 0 && !registered {
            bail!("The Explorer view directory has unexpected reparse attributes.");
        }
        if !registered && fs::read_dir(&path)?.next().is_some() {
            bail!("The unregistered Explorer view directory must be empty.");
        }
        if !claimed {
            write_manifest(profile_dir, &manifest, &expected)?;
        }
        self.view_profile_dir()?;
        Ok(OrgViewRoot { path, identity, id: id.0, registered, _directory: directory.into_file(), _profile: self })
    }

    /// A handle for verified hydration data. Windows removes the file on close.
    pub fn create_view_staging_file(&self) -> Result<File> {
        let profile_dir = self.view_profile_dir()?;
        create_unused(profile_dir, |path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
                .share_mode(0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE)
                .open(path)
        })
        .context("Opening Explorer hydration staging")
    }

    fn view_profile_dir(&self) -> Result<&Path> {
        let dir = self.path.parent().context("Missing qualification profile directory")?;
        if dir.canonicalize()? != dir {
            bail!("The qualification profile has an unexpected location.");
        }
        if provider::registration_checked(dir)?.is_some() {
            bail!("Qualification profiles must be outside sync roots.");
        }
        require_unsynced(dir)?;
        Ok(dir)
    }
}

fn create_unused<T>(parent: &Path, mut create: impl FnMut(&Path) -> io::Result<T>) -> io::Result<T> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".explorer-{}-{n}.tmp", std::process::id()));
        match create(&path) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result,
        }
    }
}

fn publish_directory(profile_dir: &Path, target: &Path) -> Result<(u64, FileId)> {
    let path = create_unused(profile_dir, |path| fs::create_dir(path).map(|()| path.to_owned()))?;
    let directory = win::open_path_for_change(&path, true)?;
    let (attributes, _) = win::attribute_tag(&directory)?;
    if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 || attributes & NOT_PLAIN != 0 || path.canonicalize()? != path {
        bail!("The staged Explorer view directory has an unexpected name or location.");
    }
    if fs::read_dir(&path)?.next().is_some() {
        bail!("The staged Explorer view directory must be empty.");
    }
    require_unsynced(&path)?;
    let id = win::file_id(&directory)?;
    win::rename_handle(&directory, target).context("Publishing the Explorer view directory")?;
    Ok(id)
}

fn check_manifest(path: &Path, expected: &[u8]) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    check_file_handle(path, &file)?;
    let mut sealed = Vec::new();
    file.take(MAX_SEALED_BYTES + 1).read_to_end(&mut sealed)?;
    if sealed.len() as u64 > MAX_SEALED_BYTES
        || !oneup_sys::dpapi::unprotect(&sealed).is_ok_and(|bytes| *bytes == expected)
    {
        bail!("The Explorer view does not match this profile, folder, or inventory snapshot.");
    }
    Ok(())
}

fn write_manifest(profile_dir: &Path, target: &Path, expected: &[u8]) -> Result<()> {
    let sealed = oneup_sys::dpapi::protect(expected)?;
    if sealed.len() as u64 > MAX_SEALED_BYTES {
        bail!("The Explorer view identity is too large.");
    }
    let (path, mut file) = create_unused(profile_dir, |path| {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map(|file| (path.to_owned(), file))
    })?;
    file.write_all(&sealed)?;
    file.sync_all()?;
    drop(file);

    // Publish without a replace. If interrupted, the existing directory will
    // only be usable when a complete manifest proves its ownership.
    let handle = win::open_path_for_change(&path, false)?;
    check_file_handle(&path, &handle.as_file())?;
    let mut bytes = Vec::new();
    (&*handle.as_file()).take(MAX_SEALED_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes != sealed {
        bail!("The staged Explorer view manifest changed.");
    }
    win::rename_handle(&handle, target).context("Publishing the Explorer view manifest")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::io::{Seek as _, SeekFrom};

    use super::*;

    const FOLDER: &str = "folder-item";
    const SNAPSHOT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_SNAPSHOT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn store(fixture: &Path, sign_in: bool) -> OrgProfileStore {
        let tenant = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".parse().unwrap();
        let store =
            OrgProfileStore::open(&fixture.join("org"), "lab", &tenant, "user", "app", "Files.Read", sign_in).unwrap();
        if sign_in {
            store.save("fixture-credential").unwrap();
        }
        store
    }

    fn view(store: &OrgProfileStore) -> Result<OrgViewRoot<'_>> {
        let binding = store.inventory_binding("drive", "root")?;
        store.open_view_root(&binding, FOLDER, SNAPSHOT)
    }

    // Drop only registrations these tests create, and always before removing the temp directory.
    struct TestRegistration(PathBuf);

    impl Drop for TestRegistration {
        fn drop(&mut self) {
            provider::unregister(&self.0).unwrap();
        }
    }

    #[test]
    fn a_registered_view_reopens_with_the_same_identity() {
        let fixture = tempfile::tempdir().unwrap();
        let first = store(fixture.path(), true);
        let root = view(&first).unwrap();
        assert!(!root.is_registered());
        let path = root.path().to_owned();
        let file_id = root.file_id();
        let identity = root.registration_identity().to_vec();
        provider::register_on_demand(&path, &identity).unwrap();
        let _registration = TestRegistration(path.clone());
        drop(root);
        drop(first);

        let reopened = store(fixture.path(), false);
        let root = view(&reopened).unwrap();
        assert!(root.is_registered());
        assert_eq!(root.path(), path);
        assert_eq!(root.file_id(), file_id);
        assert_eq!(root.registration_identity(), identity);
    }

    #[test]
    fn an_existing_folder_without_a_manifest_is_left_alone() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        let profile = store.path.parent().unwrap();
        let foreign = profile.join(VIEW);
        fs::create_dir(&foreign).unwrap();
        let file = foreign.join("existing");
        fs::write(&file, b"untouched").unwrap();
        assert!(view(&store).is_err());
        assert!(!profile.join(MANIFEST).exists());
        assert_eq!(fs::read(file).unwrap(), b"untouched");
    }

    #[test]
    fn a_different_cloud_target_or_snapshot_cannot_reuse_the_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        let root = view(&store).unwrap();
        let identity = root.registration_identity().to_vec();
        drop(root);
        let manifest = store.path.with_file_name(MANIFEST);
        let sealed = fs::read(&manifest).unwrap();
        let binding = store.inventory_binding("drive", "root").unwrap();
        let other_drive = store.inventory_binding("other-drive", "root").unwrap();
        for (binding, folder, snapshot) in [
            (other_drive.as_str(), FOLDER, SNAPSHOT),
            (binding.as_str(), "other-folder", SNAPSHOT),
            (binding.as_str(), FOLDER, OTHER_SNAPSHOT),
        ] {
            assert!(store.open_view_root(binding, folder, snapshot).is_err());
            assert_eq!(fs::read(&manifest).unwrap(), sealed);
        }
        assert!(!sealed.windows(FOLDER.len()).any(|window| window == FOLDER.as_bytes()));
        assert_eq!(view(&store).unwrap().registration_identity(), identity);
    }

    #[test]
    fn a_foreign_registration_is_left_alone() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        let path = view(&store).unwrap().path().to_owned();
        provider::register(&path, b"foreign-identity").unwrap();
        let _registration = TestRegistration(path.clone());
        assert!(view(&store).is_err());
        assert_eq!(provider::registration(&path).unwrap().1, b"foreign-identity");
    }

    #[test]
    fn a_new_parent_registration_blocks_resume() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        drop(view(&store).unwrap());
        let parent = fixture.path().canonicalize().unwrap();
        provider::register(&parent, b"foreign-parent").unwrap();
        let _registration = TestRegistration(parent.clone());
        assert!(view(&store).is_err());
        assert!(store.create_view_staging_file().is_err());
    }

    #[test]
    fn a_hard_linked_manifest_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        drop(view(&store).unwrap());
        let manifest = store.path.with_file_name(MANIFEST);
        let other = fixture.path().join("other");
        fs::hard_link(&manifest, &other).unwrap();
        assert!(view(&store).is_err());
        assert_eq!(fs::read(manifest).unwrap(), fs::read(other).unwrap());
    }

    #[test]
    fn a_replacement_directory_or_junction_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        let view_root = view(&store).unwrap();
        let root = view_root.path().to_owned();
        let moved = root.with_file_name("moved");
        assert!(fs::rename(&root, &moved).is_err());
        drop(view_root);
        fs::rename(&root, &moved).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(view(&store).is_err());
        fs::remove_dir(&root).unwrap();

        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&root)
            .arg(&moved)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(view(&store).is_err());
        assert!(moved.is_dir());
    }

    #[test]
    fn hydration_stages_under_the_profile_and_cleans_up_on_close() {
        let fixture = tempfile::tempdir().unwrap();
        let store = store(fixture.path(), true);
        let root = view(&store).unwrap();
        let profile = root.path().parent().unwrap();
        let mut file = store.create_view_staging_file().unwrap();
        file.write_all(b"download").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"download");
        let stages = || {
            fs::read_dir(profile)
                .unwrap()
                .filter(|entry| entry.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp"))
                .count()
        };
        assert_eq!(stages(), 1);
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        drop(file);
        assert_eq!(stages(), 0);
    }
}
