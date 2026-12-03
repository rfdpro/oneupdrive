//! Windows-user credentials and inventory for a named organizational qualification profile.

mod inventory;
mod view;

pub use inventory::OrgInventoryStore;
pub use view::OrgViewRoot;

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read as _};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result, bail};
use oneup_graph::auth::TenantId;
use oneup_graph::{Error, TokenStore};
use oneup_ntfs::dirent::NOT_PLAIN;
use zeroize::Zeroizing;

const ENVELOPE: &str = "qualification.dpapi";
const LOCK: &str = "profile.lock";
const VERSION: &str = "oneup-org-qualification-v1";
const MAX_SEALED_BYTES: u64 = 64 * 1024;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;

fn not_initialized() -> Error {
    Error::Invalid("Qualification profile has no saved sign-in. Run org-check with --sign-in.")
}

fn unreadable() -> Error {
    Error::Invalid("Qualification profile cannot be read or decrypted.")
}

/// Keeps the profile locked for the entire diagnostic session, including the browser flow.
pub struct OrgProfileStore {
    path: PathBuf,
    binding: Vec<u8>,
    initialized: Mutex<bool>,
    inventory_open: Mutex<()>,
    _lock: File,
    _dir: File,
    _namespace: File,
}

impl OrgProfileStore {
    /// Opens an existing profile. Only explicit sign-in may initialize a new profile.
    pub fn open(
        namespace: &Path,
        profile: &str,
        tenant: &TenantId,
        user: &str,
        client_id: &str,
        scope: &str,
        sign_in: bool,
    ) -> Result<Self> {
        if profile.is_empty()
            || profile.len() > 40
            || !profile.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            bail!("Use 1 to 40 lowercase letters, digits or hyphens for the qualification profile name.");
        }
        oneup_cfapi::expose_placeholders()?;
        let parent = namespace.parent().context("Missing qualification profile parent directory")?.canonicalize()?;
        require_unsynced(&parent)?;
        let namespace = parent.join(namespace.file_name().context("Missing qualification profile namespace")?);
        let namespace_handle = pin_directory(&namespace, sign_in)?;
        let dir = namespace.join(format!("profile-{profile}"));
        let dir_handle = pin_directory(&dir, sign_in)?;
        let path = dir.join(ENVELOPE);

        let lock_path = dir.join(LOCK);
        check_file_entry(&lock_path)?;
        let lock = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(sign_in)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&lock_path)
        {
            Ok(lock) => lock,
            Err(err) if err.raw_os_error() == Some(32) => bail!("The qualification profile is in use."),
            Err(err) if err.kind() == io::ErrorKind::NotFound && !sign_in => return Err(not_initialized().into()),
            Err(err) => return Err(err).context("Opening the qualification profile lock"),
        };
        check_file_handle(&lock_path, &lock)?;

        // The JSON array binds the exact scope and frames each field separately. The line
        // break separates the header from the opaque token, which is never parsed as JSON.
        let mut binding = serde_json::to_vec(&[VERSION, &tenant.to_string(), user, client_id, scope])?;
        binding.push(b'\n');
        let mut store = Self {
            path,
            binding,
            initialized: Mutex::new(false),
            inventory_open: Mutex::new(()),
            _lock: lock,
            _dir: dir_handle,
            _namespace: namespace_handle,
        };
        let initialized = store.read_envelope()?.is_some();
        if !initialized && !sign_in {
            return Err(not_initialized().into());
        }
        store.initialized = Mutex::new(initialized);
        Ok(store)
    }

    fn read_envelope(&self) -> oneup_graph::Result<Option<Zeroizing<Vec<u8>>>> {
        if !check_file_entry(&self.path)? {
            return Ok(None);
        }
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&self.path)?;
        check_file_handle(&self.path, &file)?;
        let mut sealed = Vec::new();
        file.take(MAX_SEALED_BYTES + 1).read_to_end(&mut sealed)?;
        if sealed.len() as u64 > MAX_SEALED_BYTES {
            return Err(unreadable());
        }
        let mut plain = oneup_sys::dpapi::unprotect(&sealed).map_err(|_| unreadable())?;
        let Some(token) = plain.strip_prefix(self.binding.as_slice()) else {
            return Err(Error::Invalid("Qualification profile does not match the tenant, user, app or scope."));
        };
        if token.is_empty() || std::str::from_utf8(token).is_err() {
            return Err(unreadable());
        }
        Ok(Some(Zeroizing::new(plain.split_off(self.binding.len()))))
    }

    fn read_current(&self, initialized: bool) -> oneup_graph::Result<Option<Zeroizing<Vec<u8>>>> {
        let token = self.read_envelope()?;
        if initialized && token.is_none() {
            return Err(not_initialized());
        }
        Ok(token)
    }

    fn lock_state(&self) -> oneup_graph::Result<std::sync::MutexGuard<'_, bool>> {
        self.initialized.lock().map_err(|_| unreadable())
    }
}

impl TokenStore for OrgProfileStore {
    fn load(&self) -> oneup_graph::Result<Option<String>> {
        let initialized = self.lock_state()?;
        self.read_current(*initialized)?
            .map(|mut token| {
                String::from_utf8(std::mem::take(&mut *token)).map_err(|e| {
                    *token = e.into_bytes();
                    unreadable()
                })
            })
            .transpose()
    }

    fn save(&self, refresh_token: &str) -> oneup_graph::Result<()> {
        let mut initialized = self.lock_state()?;
        self.read_current(*initialized)?;
        let size = self.binding.len().saturating_add(refresh_token.len());
        if refresh_token.is_empty() || size as u64 > MAX_SEALED_BYTES {
            return Err(Error::Invalid("The sign-in service returned an invalid refresh token."));
        }
        let mut plain = Zeroizing::new(Vec::with_capacity(size));
        plain.extend_from_slice(&self.binding);
        plain.extend_from_slice(refresh_token.as_bytes());
        let sealed = oneup_sys::dpapi::protect(&plain)?;
        if sealed.len() as u64 > MAX_SEALED_BYTES {
            return Err(Error::Invalid("The sign-in service returned an invalid refresh token."));
        }
        crate::ownfile::write(&self.path, &sealed)?;
        *initialized = true;
        self.note_refused(false)
    }

    fn clear(&self) -> oneup_graph::Result<()> {
        let mut initialized = self.lock_state()?;
        if self.read_current(*initialized)?.is_some() {
            fs::remove_file(&self.path)?;
            *initialized = false;
        }
        self.note_refused(false)
    }

    fn note_refused(&self, refused: bool) -> oneup_graph::Result<()> {
        let note = self.path.with_extension("refused");
        let exists = check_file_entry(&note)?;
        if refused {
            crate::ownfile::write(&note, b"")?;
        } else if exists {
            fs::remove_file(note)?;
        }
        Ok(())
    }
}

pub(crate) fn pin_directory(path: &Path, create: bool) -> Result<File> {
    if create {
        match fs::create_dir(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).context("Creating the qualification profile directory"),
        }
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(not_initialized().into()),
        Err(err) => return Err(err).context("Checking the qualification profile directory"),
    };
    if !metadata.is_dir() || metadata.file_attributes() & NOT_PLAIN != 0 {
        bail!("The qualification profile directory must be an ordinary directory.");
    }
    // Deny delete sharing so the two checked directories cannot be renamed or replaced
    // during the session. Open the directory itself even if the name changed since stat.
    let directory = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & NOT_PLAIN != 0 || path.canonicalize()? != path {
        bail!("The qualification profile directory has an unexpected name or location.");
    }
    require_unsynced(path)?;
    Ok(directory)
}

pub(crate) fn require_unsynced(path: &Path) -> Result<()> {
    if oneup_cfapi::provider::registration(path).is_some() {
        bail!("Qualification profiles must be outside sync roots.");
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor.join(".oneup").join("root.marker")) {
            Ok(_) => bail!("Qualification profiles must be outside sync roots."),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("Checking qualification profile placement"),
        }
    }
    Ok(())
}

fn check_file_entry(path: &Path) -> oneup_graph::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            check_regular(&metadata)?;
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn check_file_handle(path: &Path, file: &File) -> oneup_graph::Result<()> {
    check_regular(&file.metadata()?)?;
    if oneup_sys::fs_links::all_links(path)?.len() != 1 {
        return Err(Error::Invalid("Qualification profile files must have only one name."));
    }
    Ok(())
}

fn check_regular(metadata: &Metadata) -> oneup_graph::Result<()> {
    if !metadata.is_file() || metadata.file_attributes() & NOT_PLAIN != 0 {
        return Err(Error::Invalid("Qualification profile files must be ordinary files."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const USER: &str = "11111111-2222-3333-4444-555555555555";
    const CLIENT: &str = "22222222-3333-4444-5555-666666666666";
    const SCOPE: &str = "User.Read Files.Read offline_access";

    fn tenant() -> TenantId {
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".parse().unwrap()
    }

    fn open(namespace: &Path, sign_in: bool) -> Result<OrgProfileStore> {
        OrgProfileStore::open(namespace, "lab", &tenant(), USER, CLIENT, SCOPE, sign_in)
    }

    #[test]
    fn a_namespace_inside_a_sync_root_is_refused_before_creation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("cloud-root");
        fs::create_dir(&root).unwrap();
        let namespace = root.join("lab-namespace");
        oneup_cfapi::provider::register(&root, b"qualification-profile-fixture").unwrap();
        let result = open(&namespace, true);
        let was_created = namespace.exists();
        oneup_cfapi::provider::unregister(&root).unwrap();
        assert!(!was_created);
        assert!(matches!(result, Err(e) if e.to_string().contains("outside sync roots")));
    }

    #[test]
    fn a_namespace_inside_a_plain_root_is_refused_before_creation() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("plain-root");
        let parent = root.join("nested");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir(root.join(".oneup")).unwrap();
        fs::write(root.join(".oneup").join("root.marker"), b"fixture").unwrap();
        let namespace = parent.join("lab-namespace");
        assert!(matches!(open(&namespace, true), Err(e) if e.to_string().contains("outside sync roots")));
        assert!(!namespace.exists());
    }

    #[test]
    fn profile_resumes_rotates_and_forgets_a_sealed_credential() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        assert!(open(&namespace, false).is_err());
        assert!(!namespace.exists());

        let store = open(&namespace, true).unwrap();
        let path = store.path.clone();
        assert_eq!(store.load().unwrap(), None);
        store.save("first-credential").unwrap();
        let sealed = fs::read(&path).unwrap();
        for secret in [USER, CLIENT, SCOPE, "first-credential"] {
            assert!(!sealed.windows(secret.len()).any(|bytes| bytes == secret.as_bytes()));
        }
        drop(store);

        let uppercase_tenant = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE".parse().unwrap();
        let resumed = OrgProfileStore::open(&namespace, "lab", &uppercase_tenant, USER, CLIENT, SCOPE, false).unwrap();
        assert_eq!(resumed.load().unwrap().as_deref(), Some("first-credential"));
        resumed.save("rotated-credential").unwrap();
        drop(resumed);

        let resumed = open(&namespace, false).unwrap();
        assert_eq!(resumed.load().unwrap().as_deref(), Some("rotated-credential"));
        resumed.clear().unwrap();
        assert!(!path.exists());
        assert!(resumed.load().unwrap().is_none());
        drop(resumed);
        assert!(open(&namespace, false).is_err());
        assert!(open(&namespace, true).is_ok());
    }

    #[test]
    fn all_binding_fields_must_match_even_during_sign_in() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let store = open(&namespace, true).unwrap();
        store.save("profile-credential").unwrap();
        let path = store.path.clone();
        drop(store);
        let sealed = fs::read(&path).unwrap();

        let other_tenant = "11111111-2222-3333-4444-555555555555".parse().unwrap();
        for (tenant, user, client, scope) in [
            (other_tenant, USER, CLIENT, SCOPE),
            (tenant(), CLIENT, CLIENT, SCOPE),
            (tenant(), USER, USER, SCOPE),
            (tenant(), USER, CLIENT, "Files.Read User.Read offline_access"),
        ] {
            for sign_in in [false, true] {
                assert!(OrgProfileStore::open(&namespace, "lab", &tenant, user, client, scope, sign_in).is_err());
                assert_eq!(fs::read(&path).unwrap(), sealed);
            }
        }
    }

    #[test]
    fn malformed_envelope_refuses_refresh_rotation_and_clear() {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let store = open(&namespace, true).unwrap();
        store.save("profile-credential").unwrap();
        let path = store.path.clone();
        fs::write(&path, b"damaged envelope").unwrap();
        assert!(store.load().is_err());
        assert!(store.save("replacement").is_err());
        assert!(store.clear().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"damaged envelope");
        drop(store);
        assert!(open(&namespace, false).is_err());
        assert!(open(&namespace, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"damaged envelope");
    }

    #[test]
    fn qualification_profile_lock_excludes_another_process() {
        const FIXTURE: &str = "ONEUP_TEST_ORG_PROFILE_LOCK_FIXTURE";
        const PREFIX: &str = "oneup-org-lock-";
        if let Some(path) = std::env::var_os(FIXTURE) {
            let fixture = Path::new(&path).canonicalize().unwrap();
            assert_eq!(fixture.parent(), Some(std::env::temp_dir().canonicalize().unwrap().as_path()));
            assert!(fixture.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(PREFIX)));
            let namespace = fixture.join("lab-namespace");
            let Err(error) = open(&namespace, false) else {
                panic!("another process opened the locked qualification profile");
            };
            assert_eq!(error.to_string(), "The qualification profile is in use.");
            assert!(OrgProfileStore::open(&namespace, "other", &tenant(), USER, CLIENT, SCOPE, true).is_ok());
            return;
        }
        let fixture = tempfile::Builder::new().prefix(PREFIX).tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let store = open(&namespace, true).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "org_profile::tests::qualification_profile_lock_excludes_another_process"])
            .env(FIXTURE, fixture.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
        drop(store);
        assert!(open(&namespace, true).is_ok());
    }

    #[test]
    fn reparse_directories_and_hard_linked_files_are_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let outside = fixture.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let junction = |link: &Path| {
            let output = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };

        let linked_namespace = fixture.path().join("linked-namespace");
        junction(&linked_namespace);
        assert!(open(&linked_namespace, true).is_err());

        let namespace = fixture.path().join("lab-namespace");
        fs::create_dir(&namespace).unwrap();
        junction(&namespace.join("profile-lab"));
        assert!(open(&namespace, true).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        let store = open(&fixture.path().join("other-namespace"), true).unwrap();
        store.save("profile-credential").unwrap();
        let path = store.path.clone();
        let outside_file = outside.join("unrelated");
        fs::hard_link(&path, &outside_file).unwrap();
        assert!(store.load().is_err());
        assert!(store.clear().is_err());
        drop(store);
        assert_eq!(fs::read(&path).unwrap(), fs::read(&outside_file).unwrap());

        let lock = path.with_file_name(LOCK);
        fs::hard_link(lock, outside.join("other-lock")).unwrap();
        let Err(error) = open(&fixture.path().join("other-namespace"), true) else {
            panic!("hard-linked lock was accepted");
        };
        assert_eq!(error.to_string(), "Qualification profile files must have only one name.");
    }
}
