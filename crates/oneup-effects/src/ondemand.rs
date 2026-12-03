//! Local effects in Files On-Demand mode (`docs/architecture/files-on-demand.md`
//! § What changes in the engine): the sync folder is OneUpDrive's own
//! Cloud Files sync root, and cloud content arrives as placeholders, never
//! as file writes (`data-safety.md` invariant 12). Every change of placeholder
//! content goes through a share-none handle on the planned item, checked by
//! file ID and stamp (invariant 5), and dehydration only through
//! `VERIFY_IN_SYNC` (invariant 11).

use std::path::PathBuf;

use oneup_cfapi::identity::Identity;
use oneup_cfapi::provider::{self, Exclusive, NewPlaceholder};
use oneup_gate::{Approved, OldCopy};
use oneup_ntfs::FileId;
use oneup_ntfs::dirent::DirEntry;
use oneup_ntfs::win;
use oneup_sync::{Hash, LocalId, LocalPre, Op};

use crate::local::{Done, Error, LocalFs, Result, Wipe, WipeEnd, WipeThen, check_placeholder, long};

/// The identity a pre-release build (0.1.28) gave the excluded folders it
/// marked for File Explorer (shelved; [`LocalFs::unmark_excluded_folder`]
/// clears them): never a synced item's, which encode an OneDrive item ID
/// (`oneup_cfapi::identity`).
pub const EXCLUDED_MARK: &[u8] = b"oneup:excluded-folder";

/// What a placeholder becomes: its identity, size and last-write time
/// (FILETIME).
#[derive(Debug, Clone)]
pub struct Version {
    pub identity: Identity,
    pub modified: i64,
}

impl LocalFs {
    /// A pin that a cloud update must preserve, bound to this incarnation
    /// of the file ID. The executor records it durably before the update.
    pub fn pinned_placeholder(&self, pre: &LocalPre) -> Result<Option<i64>> {
        let (h, _, _) = self.open_ours(pre)?;
        let info = provider::info(&h.as_file()).map_err(placeholder_error)?;
        if info.is_some_and(|i| i.pin == provider::Pin::Pinned) {
            return Ok(Some(provider::identity(&h.as_file()).map_err(placeholder_error)?.1));
        }
        Ok(None)
    }

    /// Settles a cloud update's saved pin, including after a crash. A
    /// reused file ID or a file moved out of this root is left alone.
    pub fn restore_placeholder_pin(&self, id: LocalId, created: i64) -> Result<()> {
        let h = match self.volume().open_attributes(FileId(id.0), self.hint(FileId(id.0)).as_deref()) {
            Ok(h) => h,
            Err(e) if e.is_not_found() => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if provider::identity(&h.as_file()).map_err(placeholder_error)? != (id.0, created) {
            return Ok(());
        }
        let path = long(&win::final_path(&h)?);
        if !self.is_inside_pub(&path) {
            return Ok(());
        }
        let f = provider::open(&path).map_err(placeholder_error)?;
        if provider::identity(&f).map_err(placeholder_error)? != (id.0, created) {
            return Err(Error::Changed);
        }
        if let Some(i) = provider::info(&f).map_err(placeholder_error)?
            && i.pin == provider::Pin::Unspecified
        {
            provider::set_pin(&f, provider::Pin::Pinned).map_err(placeholder_error)?;
        }
        Ok(())
    }
    /// Where item `id` is, if it's one of our **dehydrated** placeholders
    /// (judged by attributes, which never downloads anything). Read from
    /// its folder's listing where the state database last saw it, so the
    /// file itself isn't opened: any handle on it would make a program's
    /// `MoveFileEx` save over it fail meanwhile. Only if it isn't there is
    /// it opened, attribute-only.
    pub(crate) fn dehydrated_path(&self, id: FileId) -> Result<Option<PathBuf>> {
        if !self.on_demand() {
            return Ok(None);
        }
        let dehydrated = |entry: &DirEntry| {
            entry.attributes & oneup_ntfs::dirent::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0
                && entry.attributes & oneup_ntfs::dirent::FILE_ATTRIBUTE_REPARSE_POINT != 0
                && !entry.is_dir()
        };
        let hint = self.hint(id);
        if let Some(path) = &hint
            && let Ok(Some(entry)) = self.volume().listed_at(path, id)
        {
            return Ok(dehydrated(&entry).then(|| path.clone()));
        }
        let probe = self.volume().open_attributes(id, hint.as_deref()).map_err(|_| Error::Changed)?;
        let entry = win::stat_handle(&probe, id)?.ok_or(Error::Changed)?;
        Ok(if dehydrated(&entry) { Some(long(&win::final_path(&probe)?)) } else { None })
    }

    /// Opens `pre` if it's one of our dehydrated placeholders: with
    /// attribute access only (see `win::open_path_for_dehydrated`), proved to
    /// be that item and still the planned stamp.
    pub(crate) fn open_if_dehydrated(&self, pre: &LocalPre) -> Result<Option<(win::Handle, DirEntry, PathBuf)>> {
        let id = FileId(pre.id.0);
        let Some(path) = self.dehydrated_path(id)? else { return Ok(None) };
        let h = win::open_path_for_dehydrated(&path)?;
        if win::file_id(&h)?.1 != id {
            return Err(Error::Changed);
        }
        let entry = win::stat_handle(&h, id)?.ok_or(Error::Changed)?;
        check_placeholder(&entry, pre.stamp, true)?;
        if !self.is_inside_pub(&path) {
            return Err(Error::Outside);
        }
        Ok(Some((h, entry, path)))
    }

    /// While the returned hold lives, the open placeholder's content can't
    /// arrive (every fetch of it fails). `None` unless, under that hold, it
    /// is still dehydrated with the same identity: then it has no content
    /// here to lose. Also `None` while a program's fetch of it is under way:
    /// its old version's content is on its way, though none shows yet
    /// (invariant 13). It is then marked in sync (a rename may have cleared
    /// the bit; with no content, that bit protects nothing).
    pub(crate) fn hold_dehydrated(&self, h: &win::Handle) -> Option<provider::Hold> {
        let before = provider::info(&h.as_file()).ok()??;
        let hold = provider::hold(&before.identity)?;
        let now = provider::info(&h.as_file()).ok()??;
        if now.on_disk != 0 || now.identity != before.identity {
            return None;
        }
        if !now.in_sync {
            provider::set_in_sync(&h.as_file()).ok()?;
        }
        Some(hold)
    }

    /// Whether the open item is a placeholder in sync: read before one of
    /// our moves, which may clear the bit, so [`LocalFs::resync_moved`]
    /// restores only what the move cleared.
    pub(crate) fn is_in_sync(&self, h: &win::Handle) -> bool {
        matches!(provider::info(&h.as_file()), Ok(Some(i)) if i.in_sync)
    }

    /// After one of our own moves of a placeholder that was in sync
    /// ([`LocalFs::is_in_sync`] before it; never one a program edited, whose
    /// edit isn't sent yet: invariant 12): the placeholder moved through
    /// `h`, now at `at`, is in sync again. `h` stays open meanwhile:
    /// share-none with data access for one with content (so no one changed
    /// it), attribute access for a dehydrated one (no content to change).
    /// The bit is set through a second, attribute-only handle, which has
    /// the access it needs.
    pub(crate) fn resync_moved(&self, h: &win::Handle, at: &std::path::Path) {
        if !matches!(provider::info(&h.as_file()), Ok(Some(i)) if !i.in_sync) {
            return;
        }
        match provider::open(at) {
            Ok(f) => {
                if let Err(e) = provider::set_in_sync(&f) {
                    tracing::debug!(error = %e, "a moved placeholder wasn't marked in sync");
                }
            }
            Err(e) => tracing::debug!(error = %e, "a moved placeholder couldn't be reopened"),
        }
    }

    /// Opens the planned item `pre` and proves it is that item (file ID),
    /// still the planned stamp, inside the sync folder: share-none with data
    /// access when it has content here; attribute access only when it's a
    /// dehydrated placeholder (data access would download it).
    fn open_ours(&self, pre: &LocalPre) -> Result<(win::Handle, DirEntry, PathBuf)> {
        self.open_ours_with(pre, |path| win::open_path_for_placeholder(path, pre.stamp.is_none()))
    }

    /// [`Self::open_ours`] with the handle `open` gives for one with
    /// content (data-write access, to overwrite it: [`Self::free_up`]).
    fn open_ours_with(
        &self,
        pre: &LocalPre,
        open: impl FnOnce(&std::path::Path) -> oneup_ntfs::win::Result<win::Handle>,
    ) -> Result<(win::Handle, DirEntry, PathBuf)> {
        if let Some(found) = self.open_if_dehydrated(pre)? {
            return Ok(found);
        }
        let id = FileId(pre.id.0);
        let path = {
            let probe = self.volume().open_attributes(id, self.hint(id).as_deref()).map_err(|_| Error::Changed)?;
            long(&win::final_path(&probe)?)
        };
        let h = open(&path)?;
        if win::file_id(&h)?.1 != id {
            return Err(Error::Changed);
        }
        let entry = win::stat_handle(&h, id)?.ok_or(Error::Changed)?;
        check_placeholder(&entry, pre.stamp, true)?;
        if !self.is_inside_pub(&path) {
            return Err(Error::Outside);
        }
        Ok((h, entry, path))
    }

    /// Opens folder `id` to make it a placeholder: attribute access only,
    /// sharing everything, after proving it's that folder (file ID), inside
    /// the sync folder, and ordinary or ours. A folder has no content for a
    /// share-none handle to protect, and a program whose current folder it
    /// is (a console) holds a handle that refuses one (measured).
    fn open_folder_ours(&self, id: LocalId) -> Result<(win::Handle, PathBuf)> {
        let id = FileId(id.0);
        let path = {
            let probe = self.volume().open_attributes(id, self.hint(id).as_deref()).map_err(|_| Error::Changed)?;
            long(&win::final_path(&probe)?)
        };
        let h = win::open_path_for_attributes(&path)?;
        if win::file_id(&h)?.1 != id {
            return Err(Error::Changed);
        }
        let entry = win::stat_handle(&h, id)?.ok_or(Error::Changed)?;
        check_placeholder(&entry, None, true)?;
        if !self.is_inside_pub(&path) {
            return Err(Error::Outside);
        }
        Ok((h, path))
    }

    /// Whether the item at `path` may become a placeholder: it's directly in
    /// the sync folder, or its folder is a placeholder. Windows hides our
    /// placeholders from other programs, but not in the listing of an
    /// ordinary folder: there they show as reparse points, which Go programs
    /// (Docker's build context) take for special files and won't read
    /// (measured).
    fn in_placeholder_folder(&self, path: &std::path::Path) -> Result<bool> {
        let Some(dir) = path.parent() else { return Ok(false) };
        let h = win::open_path_for_attributes(dir)?;
        if win::file_id(&h)?.1 == FileId(self.root_id().0) {
            return Ok(true);
        }
        Ok(provider::info(&h.as_file()).map_err(placeholder_error)?.is_some())
    }

    /// For an approved new-file [`Op::Download`] or [`Op::MkdirLocal`]: a
    /// dehydrated placeholder (in sync) instead of downloaded content.
    pub fn place_placeholder(&self, a: &Approved, v: &Version) -> Result<Done> {
        let (to, name, folder) = match a.op() {
            Op::Download { to, name, replace: None, .. } => (*to, name, false),
            Op::MkdirLocal { to, name, .. } => (*to, name, true),
            _ => return Err(Error::WrongOp),
        };
        let (_pin, dir) = self.pin_folder_pub(to)?;
        let name = self.checked_name_pub(to, name)?;
        let identity = v.identity.encode();
        let item = NewPlaceholder { name, identity: &identity, size: v.identity.size, modified: v.modified, folder };
        match provider::create(&dir, &[item]) {
            Ok(_) => {}
            Err(e) if e.is_exists() => return Err(Error::NameTaken),
            Err(e) => return Err(placeholder_error(e)),
        }
        // Attribute access only: data access would download the new
        // placeholder at once.
        let h = if folder {
            win::open_path_for_placeholder(&dir.join(name), true)?
        } else {
            win::open_path_for_dehydrated(&dir.join(name))?
        };
        let id = win::file_id(&h)?.1;
        let entry = win::stat_handle(&h, id)?.ok_or(Error::Changed)?;
        Ok(Done::Placed { parent: to, entry, kept: None })
    }

    /// Whether the open placeholder has some but not all of its `size`
    /// bytes here: a download cut short (see [`LocalFs::open_partial`]).
    pub(crate) fn is_partial(&self, h: &win::Handle, size: i64) -> bool {
        matches!(provider::info(&h.as_file()), Ok(Some(i)) if i.on_disk > 0 && i.on_disk < size)
    }

    /// Reopens the planned placeholder `pre` at `path`, which has only part
    /// of its content here (a download cut short), share-none, for a change
    /// that needs none of that content: reading the rest would ask for a
    /// version the cloud may no longer have. With whole-file hydration a
    /// program can't write to a placeholder until all of it is here
    /// (measured: writes fail and leave nothing modified), so its bytes are
    /// only what OneUpDrive transferred of its identity's version, verified
    /// before the transfer, which OneDrive keeps. Proved under the new
    /// handle: still `pre`, in sync, nothing written here, still partial,
    /// and an identity of ours for the planned size. The returned hold
    /// keeps the rest from arriving: opening with data access asks for it,
    /// and the hold refuses that at once, before the hydration service sees
    /// it. `h`, the attribute handle it was found through, is closed first
    /// (it would make the share-none open fail).
    pub(crate) fn open_partial(
        &self,
        h: win::Handle,
        pre: &LocalPre,
        path: &std::path::Path,
    ) -> Result<(win::Handle, provider::Hold)> {
        let Some((size, _)) = pre.stamp else { return Err(Error::WrongOp) };
        let before = provider::info(&h.as_file()).map_err(placeholder_error)?.ok_or(Error::NotOrdinary)?;
        drop(h);
        // None while a fetch of it is under way: left for a later round.
        let hold = provider::hold(&before.identity).ok_or(Error::Changed)?;
        let x = win::open_path_for_placeholder(path, false)?;
        let id = FileId(pre.id.0);
        if win::file_id(&x)?.1 != id {
            return Err(Error::Changed);
        }
        let entry = win::stat_handle(&x, id)?.ok_or(Error::Changed)?;
        check_placeholder(&entry, pre.stamp, true)?;
        if !self.is_inside_pub(path) {
            return Err(Error::Outside);
        }
        let now = provider::info(&x.as_file()).map_err(placeholder_error)?.ok_or(Error::NotOrdinary)?;
        let only_ours = now.identity == before.identity
            && now.in_sync
            && now.modified == 0
            && now.on_disk > 0
            && now.on_disk < size
            && Identity::decode(&now.identity).is_some_and(|i| i.size == size);
        if !only_ours {
            return Err(Error::Changed);
        }
        Ok((x, hold))
    }

    /// For an approved [`Op::Download`] that replaces a local file (a cloud
    /// edit): the placeholder takes the new version. Dehydrated, it just
    /// changes identity. Partly here (a download cut short), it holds only
    /// bytes of the old cloud version, which OneDrive keeps: dehydrated with
    /// the new identity without reading it ([`LocalFs::open_partial`]), no
    /// copy kept. Hydrated, its content is the last synced version
    /// (checked under the share-none handle against `synced`, with Windows'
    /// own `VERIFY_IN_SYNC` on top); a copy goes to the version store unless
    /// the token says [`OldCopy::DropIfSynced`] and it proved to be that
    /// version (OneDrive's history has it). Then it's dehydrated with the new
    /// identity. An ordinary file (not yet converted) is refused: it's
    /// replaced the full-file way.
    pub fn replace_placeholder(
        &self,
        a: &Approved,
        v: &Version,
        synced: Option<&Hash>,
        pinned: Option<i64>,
    ) -> Result<Done> {
        let Op::Download { to, replace: Some(pre), .. } = a.op() else { return Err(Error::WrongOp) };
        let (h, _entry, path) = self.open_ours(pre)?;
        let info = provider::info(&h.as_file()).map_err(placeholder_error)?.ok_or(Error::NotOrdinary)?;
        let repin = info.pin == provider::Pin::Pinned;
        if repin && pinned != Some(provider::identity(&h.as_file()).map_err(placeholder_error)?.1) {
            return Err(Error::Changed);
        }
        // As for an ordinary file (`place_download`), under the share-none
        // handle: changes beside a database that aren't in it would be
        // applied to the new version. Its first bytes are read only if all
        // its content is here (reading more would ask the cloud, ourselves,
        // for it); otherwise it's judged by what's beside it alone.
        let size = pre.stamp.map_or(0, |(size, _)| u64::try_from(size).unwrap_or(0));
        let pending = self.pending_beside(&h, &path, size)?;
        if pending {
            return Err(Error::DatabaseWaits);
        }
        let identity = v.identity.encode();
        let mut kept = None;
        if info.on_disk == 0 {
            // Held: its old content can't arrive and be edited meanwhile.
            let _hold = self.hold_dehydrated(&h).ok_or(Error::Changed)?;
            let update = || provider::update_dehydrated(&h.as_file(), &identity, v.identity.size, v.modified);
            if repin { provider::updating_pinned(&h.as_file(), update) } else { update() }
                .map_err(placeholder_error)?;
        } else if pre.stamp.is_some_and(|(size, _)| info.on_disk < size) {
            return self.replace_partial(h, pre, *to, &path, v, pinned);
        } else {
            let proved = self.is_synced_pub(&h, pre, synced)?;
            if a.old_copy() != OldCopy::DropIfSynced || !proved {
                // A copy of the old content, as an ordinary file in the
                // store (never a placeholder that could need the cloud).
                kept = Some(self.copy_to_store(&h, &path)?);
            }
            // Its content is the last synced version (proved) or kept above:
            // in sync again (an earlier move may have cleared the bit), then
            // dehydrated through this same share-none handle.
            provider::set_in_sync(&h.as_file()).map_err(placeholder_error)?;
            oneup_cfapi::ours::note(pre.id.0);
            let x = Exclusive::from_file(h.into_file());
            let update = || x.dehydrate(Some((&identity, v.identity.size, v.modified)));
            if repin { provider::updating_pinned(x.file(), update) } else { update() }.map_err(placeholder_error)?;
            drop(x);
            let h = win::open_path_for_dehydrated(&path)?;
            let id = win::file_id(&h)?.1;
            let entry = win::stat_handle(&h, id)?.ok_or(Error::Changed)?;
            return Ok(Done::Placed { parent: *to, entry, kept });
        }
        let entry = win::stat_handle(&h, FileId(pre.id.0))?.ok_or(Error::Changed)?;
        Ok(Done::Placed { parent: *to, entry, kept })
    }

    /// [`LocalFs::replace_placeholder`] for one partly here: dehydrated with
    /// the new identity through the share-none handle (`VERIFY_IN_SYNC` on
    /// top), never read.
    fn replace_partial(
        &self,
        h: win::Handle,
        pre: &LocalPre,
        to: LocalId,
        path: &std::path::Path,
        v: &Version,
        pinned: Option<i64>,
    ) -> Result<Done> {
        let (x, hold) = self.open_partial(h, pre, path)?;
        oneup_cfapi::ours::note(pre.id.0);
        let x = Exclusive::from_file(x.into_file());
        let repin =
            provider::info(x.file()).map_err(placeholder_error)?.is_some_and(|i| i.pin == provider::Pin::Pinned);
        if repin && pinned != Some(provider::identity(x.file()).map_err(placeholder_error)?.1) {
            return Err(Error::Changed);
        }
        let identity = v.identity.encode();
        let update = || x.dehydrate(Some((&identity, v.identity.size, v.modified)));
        if repin { provider::updating_pinned(x.file(), update) } else { update() }.map_err(placeholder_error)?;
        drop(x);
        drop(hold);
        let h = win::open_path_for_dehydrated(path)?;
        let entry = win::stat_handle(&h, FileId(pre.id.0))?.ok_or(Error::Changed)?;
        Ok(Done::Placed { parent: to, entry, kept: None })
    }

    /// After a verified upload of `pre`: the file becomes (or stays) a
    /// placeholder in sync with `identity`, if it's still exactly what was
    /// uploaded. Best effort for the caller: if it changed meanwhile, the
    /// next round uploads again.
    pub fn mark_uploaded(&self, pre: &LocalPre, v: &Version) -> Result<()> {
        let (h, _, path) = self.open_ours(pre)?;
        if self.content_key().is_none()
            && let Some((size, _)) = pre.stamp
            && (size != v.identity.size || self.hash_present(&h, size)? != v.identity.hash)
        {
            return Err(Error::Changed);
        }
        self.mark_open_upload(pre, v, h, &path)
    }

    /// Checks the current bytes after an upload released its read handle.
    /// Bytes and the Cloud Files update must be checked on the same handle.
    /// A save can keep both the write time and the change time.
    pub fn recheck_uploaded(&self, a: &Approved, v: &Version) -> Result<Done> {
        let Op::Hash(pre) = a.op() else { return Err(Error::WrongOp) };
        let (size, mtime) = pre.stamp.ok_or(Error::WrongOp)?;
        let (h, _, path) = self.open_ours(pre)?;
        if let Some(hash) = self.identity_hash(&h, size).filter(|_| self.is_dehydrated(&h)) {
            return Ok(Done::Hashed { hash, size, mtime });
        }
        let hash = self.hash_present(&h, size)?;
        if size == v.identity.size
            && hash == v.identity.hash
            && let Err(error) = self.mark_open_upload(pre, v, h, &path)
        {
            match error {
                Error::Busy | Error::Changed => return Err(error),
                _ => tracing::debug!(%error, "a rechecked upload wasn't marked in sync"),
            }
        }
        Ok(Done::Hashed { hash, size, mtime })
    }

    fn hash_present(&self, h: &win::Handle, size: i64) -> Result<Hash> {
        if !self.readable_here(h, size) {
            return Err(Error::NotOrdinary);
        }
        let got = oneup_hash::hash_reader(&*h.as_file(), &mut vec![0u8; 1 << 20])?;
        if i64::try_from(got.len()).ok() != Some(size) {
            return Err(Error::Changed);
        }
        Ok(got.finalize())
    }

    fn mark_open_upload(&self, pre: &LocalPre, v: &Version, h: win::Handle, path: &std::path::Path) -> Result<()> {
        let identity = v.identity.encode();
        let info = provider::info(&h.as_file()).map_err(placeholder_error)?;
        if info.as_ref().is_some_and(|i| i.in_sync && i.modified == 0 && i.identity == identity) {
            return Ok(());
        }
        oneup_cfapi::ours::note(pre.id.0);
        let x = Exclusive::from_file(h.into_file());
        if let Some(i) = info {
            // Bytes written here stay "modified" otherwise, and could never
            // be freed (measured, `oneup-cfapi` tests).
            if i.modified > 0 && i.on_disk >= v.identity.size {
                x.revalidate(&identity, v.identity.size).map_err(placeholder_error)?;
            } else {
                x.mark_in_sync(&identity).map_err(placeholder_error)?;
            }
        } else if self.in_placeholder_folder(path)? {
            x.convert(&identity).map_err(placeholder_error)?;
        }
        // Otherwise it stays ordinary until its folder is a placeholder
        // (`convert_folder`, then the leftovers pass).
        Ok(())
    }

    /// After a move that gave the cloud item a new ID (a vault entry
    /// rebuilt): the placeholder `pre` names it from now on. A dehydrated one
    /// stays dehydrated (attribute access only: opening it for data would
    /// download it); one with content goes as after an upload. Best effort.
    pub fn renew_identity(&self, pre: &LocalPre, v: &Version) -> Result<()> {
        match self.open_if_dehydrated(pre)? {
            Some((h, _, _)) => {
                // Held, and in sync again (the move cleared the bit; with no
                // content here, it protects nothing).
                let _hold = self.hold_dehydrated(&h).ok_or(Error::Changed)?;
                provider::update_dehydrated(&h.as_file(), &v.identity.encode(), v.identity.size, v.modified)
                    .map_err(placeholder_error)
            }
            None => self.mark_uploaded(pre, v),
        }
    }

    /// The hash of one of our placeholders without reading it, when its
    /// identity vouches for the content: dehydrated, or in sync with all of
    /// it on disk. `None`: read it the ordinary way (it's hydrated and was
    /// edited), or not one of ours.
    pub(crate) fn identity_hash(&self, h: &win::Handle, size: i64) -> Option<Hash> {
        let info = provider::info(&h.as_file()).ok()??;
        let id = Identity::decode(&info.identity)?;
        let vouches = id.size == size && (info.on_disk == 0 || (info.in_sync && info.on_disk >= size));
        vouches.then_some(id.hash)
    }

    /// Whether the open placeholder has all its content on disk (reading it
    /// then never asks the cloud). Not a placeholder: true, unless its
    /// attributes or reparse tag say it is one after all (then nothing
    /// vouches for its content). Removing the OneDrive copy relies on this
    /// ([`LocalFs::has_content`]), so any doubt answers false.
    pub(crate) fn fully_on_disk(&self, h: &win::Handle, size: i64) -> bool {
        match provider::info(&h.as_file()) {
            Ok(Some(i)) => i.on_disk >= size,
            Ok(None) => win::attribute_tag(h).is_ok_and(|(attributes, tag)| !looks_like_placeholder(attributes, tag)),
            Err(_) => false,
        }
    }

    /// Whether the open file is an ordinary one: not a placeholder (ours or
    /// another program's), nothing about it pointing to content kept
    /// elsewhere. Any doubt answers false.
    pub(crate) fn is_ordinary(&self, h: &win::Handle) -> bool {
        matches!(provider::info(&h.as_file()), Ok(None))
            && win::attribute_tag(h).is_ok_and(|(attributes, tag)| !looks_like_placeholder(attributes, tag))
    }

    /// Whether the open file's content may be read: an ordinary file, or
    /// one of OneUpDrive's own placeholders (its identity decodes as ours)
    /// with all its content here. Another provider's placeholder, hydrated
    /// or not, never is (AGENTS.md); any doubt answers false.
    pub(crate) fn readable_here(&self, h: &win::Handle, size: i64) -> bool {
        match provider::info(&h.as_file()) {
            Ok(Some(i)) => Identity::decode(&i.identity).is_some() && i.on_disk >= size,
            Ok(None) => win::attribute_tag(h).is_ok_and(|(attributes, tag)| !looks_like_placeholder(attributes, tag)),
            Err(_) => false,
        }
    }

    /// Whether the open placeholder holds no content here (dehydrated).
    pub(crate) fn is_dehydrated(&self, h: &win::Handle) -> bool {
        matches!(provider::info(&h.as_file()), Ok(Some(i)) if i.on_disk == 0)
    }

    /// Turns a placeholder just moved into the version store into an
    /// ordinary file, so a kept copy never depends on the cloud.
    pub(crate) fn revert_kept(&self, kept: &std::path::Path, size: i64) {
        let Ok(f) = provider::open(kept) else { return };
        if let Err(e) = provider::revert(&f, size) {
            tracing::warn!(error = %e, "a kept placeholder couldn't be made an ordinary file");
        }
    }

    /// Whether the item `pre` is still here as planned, with all its
    /// content (a placeholder: fully on disk; a folder: there). What
    /// removing its OneDrive copy needs first ([`Op::PruneRemote`]).
    pub fn has_content(&self, pre: &LocalPre) -> Result<bool> {
        let (h, entry, _) = match self.open_ours(pre) {
            Ok(found) => found,
            Err(Error::Changed) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(entry.is_dir() || self.fully_on_disk(&h, i64::try_from(entry.size).unwrap_or(i64::MAX)))
    }

    /// After its OneDrive copy was removed: the placeholder `pre` becomes
    /// an ordinary item, so it no longer depends on OneDrive. Refused
    /// (nothing changed) unless all its content is here. Not a placeholder:
    /// nothing to do.
    pub fn make_ordinary(&self, pre: &LocalPre) -> Result<()> {
        let (h, entry, _) = self.open_ours(pre)?;
        if provider::info(&h.as_file()).map_err(placeholder_error)?.is_none() {
            return Ok(());
        }
        let size = if entry.is_dir() { 0 } else { i64::try_from(entry.size).unwrap_or(i64::MAX) };
        provider::revert(&h.as_file(), size).map_err(placeholder_error)
    }

    /// For an approved [`Op::Dehydrate`] ("Free up space"): frees the
    /// placeholder's content, keeping the placeholder (`data-safety.md`
    /// invariant 11). Only if, read under a share-none handle, the content
    /// hashes to the op's hash, which the caller checked is the cloud's
    /// current version, and Windows still has it in sync (`VERIFY_IN_SYNC`).
    /// For a vault pair the hash is the content's keyed hash
    /// ([`LocalFs::set_content_key`]), and the decrypted content is
    /// overwritten with zeros through the same handle before it's freed, so
    /// it doesn't linger in the freed space. Never a pinned placeholder,
    /// except while a vault pair locks ([`LocalFs::set_locking`]): then it
    /// is freed and stays pinned.
    pub fn free_up(&self, a: &Approved) -> Result<Done> {
        let Op::Dehydrate { local, hash } = a.op() else { return Err(Error::WrongOp) };
        let Some((size, _)) = local.stamp else { return Err(Error::WrongOp) };
        let wipe = self.wipes();
        let (h, _entry, path) =
            if wipe { self.open_ours_with(local, win::open_path_for_wipe)? } else { self.open_ours(local)? };
        let info = provider::info(&h.as_file()).map_err(placeholder_error)?.ok_or(Error::NotOrdinary)?;
        if info.on_disk == 0 {
            return Err(Error::Changed); // already free
        }
        if info.on_disk < size || !info.in_sync {
            return Err(Error::Changed);
        }
        // "Always keep on this device" (by the user or a pin rule) wins over
        // anything that would free it, whoever planned it and whenever the
        // pin was set: read on this share-none handle, just before acting.
        let key = self.content_key();
        // Locked, without keys: in sync (checked above) is all there is.
        let unkeyed = key.is_none() && self.clearing_locked();
        let pinned = info.pin == provider::Pin::Pinned;
        if pinned && !((key.is_some() && self.locking()) || unkeyed) {
            return Err(Error::Changed);
        }
        if !unkeyed {
            let mut buf = vec![0u8; 1 << 20];
            let got = oneup_hash::digest_reader(&*h.as_file(), key, &mut buf)?;
            let content = if key.is_some() { got.mac() } else { Some(got.finalize()) };
            if i64::try_from(got.len()).ok() != Some(size) || content != Some(*hash) {
                tracing::warn!("a file to free up differs from its cloud version, so it was kept");
                return Err(Error::Changed);
            }
        }
        if wipe {
            // Verified: from here a crash or a failure leaves a record, the
            // file isn't sent while it stands, and it's finished later
            // ([`LocalFs::finish_wipe`]).
            let stamp = local.stamp.ok_or(Error::WrongOp)?;
            self.journal_wipe(local.id.0, Some(Wipe { stamp, then: WipeThen::Free }))?;
            win::overwrite_with_zeros(&h, u64::try_from(size).unwrap_or(0))?;
            // Once more if it failed: the content is zeros now.
            let h = match self.dehydrate_kept_pin(h, local.id.0, pinned, true) {
                Ok(()) => None,
                Err(e) => {
                    tracing::warn!(error = %e, "freeing an overwritten copy failed; trying again");
                    Some(self.open_ours_with(local, win::open_path_for_wipe)?)
                }
            };
            if let Some((h, _, _)) = h {
                self.dehydrate_kept_pin(h, local.id.0, pinned, true)?;
            }
            if let Err(e) = self.journal_wipe(local.id.0, None) {
                tracing::debug!(error = %e, "a finished overwrite stays recorded until it's looked at again");
            }
        } else {
            self.dehydrate_kept_pin(h, local.id.0, pinned, false)?;
        }
        let h = win::open_path_for_dehydrated(&path)?;
        let entry = win::stat_handle(&h, FileId(local.id.0))?.ok_or(Error::Changed)?;
        Ok(Done::Freed { entry })
    }

    /// The keyed hash of a vault pair's decrypted copy `pre` that Windows
    /// still has in sync (nothing but the provider wrote it since it was
    /// placed or sent), read under a share-none handle: for a copy decrypted
    /// before keyed hashes were recorded, so locking can free it
    /// ([`LocalFs::free_up`] checks it again). `None` if it isn't in sync,
    /// isn't all here, or this isn't a vault pair. Reads only.
    pub fn keyed_hash_in_sync(&self, pre: &LocalPre) -> Result<Option<Hash>> {
        let (Some(key), Some((size, _))) = (self.content_key(), pre.stamp) else { return Ok(None) };
        let (h, _, _) = self.open_ours(pre)?;
        let Some(info) = provider::info(&h.as_file()).map_err(placeholder_error)? else { return Ok(None) };
        if !info.in_sync || info.on_disk < size || info.on_disk == 0 {
            return Ok(None);
        }
        let got = oneup_hash::digest_reader(&*h.as_file(), Some(key), &mut vec![0u8; 1 << 20])?;
        Ok(if i64::try_from(got.len()).ok() == Some(size) { got.mac() } else { None })
    }

    /// For an approved [`Op::Discard`] (a vault left unlocked by an unclean
    /// shutdown, whose unsent changes the user chose not to keep): the
    /// file, opened by ID at its planned stamp under a share-none handle,
    /// is overwritten with zeros, then a synced placeholder goes back to
    /// its synced version, online-only ([`Exclusive::dehydrate_to_synced`]),
    /// and a new ordinary file is deleted. Anything else (an online-only
    /// file, a synced ordinary file, a placeholder without a synced record)
    /// is refused before a byte changes.
    pub fn discard(&self, a: &Approved) -> Result<Done> {
        let Op::Discard { local, synced } = a.op() else { return Err(Error::WrongOp) };
        let Some((size, _)) = local.stamp else { return Err(Error::WrongOp) };
        let (h, _entry, path) = self.open_ours_with(local, win::open_path_for_wipe)?;
        let info = provider::info(&h.as_file()).map_err(placeholder_error)?;
        let then = match (&info, synced) {
            // All of the edit here: a part missing can't be overwritten.
            (Some(i), Some((synced_size, synced_mtime))) if i.on_disk >= size => {
                WipeThen::Revert { size: *synced_size, mtime: *synced_mtime }
            }
            (None, None) => WipeThen::Delete,
            _ => return Err(Error::Changed),
        };
        let stamp = local.stamp.ok_or(Error::WrongOp)?;
        // Recorded first: a crash leaves zeros that are never sent, and the
        // next start finishes the job ([`LocalFs::finish_wipe`]).
        self.journal_wipe(local.id.0, Some(Wipe { stamp, then }))?;
        win::overwrite_with_zeros(&h, u64::try_from(size).unwrap_or(0))?;
        let pinned = info.is_some_and(|i| i.pin == provider::Pin::Pinned);
        self.after_discard(h, local.id.0, then, pinned)?;
        self.journal_wipe(local.id.0, None)?;
        if then == WipeThen::Delete {
            return Ok(Done::Discarded);
        }
        let h = win::open_path_for_dehydrated(&path)?;
        let entry = win::stat_handle(&h, FileId(local.id.0))?.ok_or(Error::Changed)?;
        Ok(Done::Freed { entry })
    }

    /// What follows a discard's zeros ([`LocalFs::discard`], and
    /// [`LocalFs::finish_wipe`] after a crash): back to the synced version,
    /// keeping a pin, or deleted.
    fn after_discard(&self, h: win::Handle, id: u128, then: WipeThen, pinned: bool) -> Result<()> {
        let WipeThen::Revert { size, mtime } = then else {
            return Ok(win::delete_handle(&h)?);
        };
        oneup_cfapi::ours::note(id);
        let file = h.into_file();
        if pinned {
            provider::set_pin(&file, provider::Pin::Unspecified).map_err(placeholder_error)?;
        }
        let ex = Exclusive::from_file(file);
        let back = ex.dehydrate_to_synced(size, mtime).map_err(placeholder_error);
        if pinned && let Err(e) = provider::set_pin(ex.file(), provider::Pin::Pinned) {
            tracing::warn!(error = %e, "a discarded change's file lost its pin");
        }
        back
    }

    /// After a crash: finishes overwriting and freeing file `id`, which
    /// [`LocalFs::free_up`] recorded as verified at `stamp` before it began
    /// ([`LocalFs::set_wipe_journal`]). It's the synced version, or zeros
    /// from the start where the overwrite got to, unless another program
    /// wrote it since: its stamp must be the same, and it must still be in
    /// sync (nothing written yet) or begin with zeros (written by us; the
    /// in-sync state is gone). Otherwise it's kept. The record goes either
    /// way. Needs no keys, so a locked vault's folder is cleaned too.
    ///
    /// A discard's record ([`WipeThen::Revert`], [`WipeThen::Delete`]) is
    /// finished if the file still has the stamp it had: its change was being
    /// thrown away by the user's choice, so what it holds now doesn't matter.
    pub fn finish_wipe(&self, id: u128, wipe: Wipe) -> Result<WipeEnd> {
        let stamp = wipe.stamp;
        let pre = LocalPre { id: LocalId(id), stamp: Some(stamp) };
        let opened = match self.open_ours_with(&pre, win::open_path_for_wipe) {
            Ok(found) => Some(found),
            Err(Error::Changed) => None,
            Err(e) => return Err(e),
        };
        let end = match opened {
            None => WipeEnd::Kept,
            Some((h, _, _)) if wipe.then != WipeThen::Free => {
                let pinned = provider::info(&h.as_file())
                    .map_err(placeholder_error)?
                    .is_some_and(|i| i.pin == provider::Pin::Pinned);
                win::overwrite_with_zeros(&h, u64::try_from(stamp.0).unwrap_or(0))?;
                self.after_discard(h, id, wipe.then, pinned)?;
                WipeEnd::Freed
            }
            Some((h, _, _)) => {
                let info = provider::info(&h.as_file()).map_err(placeholder_error)?.ok_or(Error::NotOrdinary)?;
                if info.on_disk == 0 {
                    WipeEnd::AlreadyFree
                } else if info.in_sync || starts_with_zeros(&h, stamp.0)? {
                    win::overwrite_with_zeros(&h, u64::try_from(stamp.0).unwrap_or(0))?;
                    self.dehydrate_kept_pin(h, id, info.pin == provider::Pin::Pinned, true)?;
                    WipeEnd::Freed
                } else {
                    tracing::warn!("a file being cleared when OneUpDrive stopped was changed since, so it was kept");
                    WipeEnd::Kept
                }
            }
        };
        self.journal_wipe(id, None)?;
        Ok(end)
    }

    /// Frees the content through `h` (share-none, checked by the caller),
    /// keeping a pin: Windows won't free a pinned file, so its pin is
    /// cleared on the same handle for the call and set again after.
    /// `overwritten`: the caller overwrote the verified content through `h`,
    /// which cleared its in-sync state ([`Exclusive::dehydrate_overwritten`]).
    fn dehydrate_kept_pin(&self, h: win::Handle, id: u128, pinned: bool, overwritten: bool) -> Result<()> {
        oneup_cfapi::ours::note(id);
        let file = h.into_file();
        if pinned {
            provider::set_pin(&file, provider::Pin::Unspecified).map_err(placeholder_error)?;
        }
        let ex = Exclusive::from_file(file);
        let freed = if overwritten { ex.dehydrate_overwritten() } else { ex.dehydrate(None) };
        let freed = freed.map_err(placeholder_error);
        if pinned && let Err(e) = provider::set_pin(ex.file(), provider::Pin::Pinned) {
            tracing::warn!(error = %e, "a pinned file freed while its vault locked lost its pin");
        }
        freed
    }

    /// Turning Files On-Demand on: the synced item `pre` becomes a
    /// placeholder that keeps its content, in sync with `v`. Only if, under a
    /// share-none handle, it is still the planned stamp (for a file, the
    /// caller checked that the hash recorded for that stamp is the synced
    /// version's; `stamp: None` is a folder). Already a placeholder: nothing
    /// to do. Only inside a placeholder folder or directly in the sync
    /// folder: otherwise [`Error::FolderNotPlaceholder`], tried again later.
    pub fn convert_in_sync(&self, pre: &LocalPre, v: &Version) -> Result<()> {
        if pre.stamp.is_none() {
            return self.convert_folder_only(pre.id, v);
        }
        let (h, _, path) = self.open_ours(pre)?;
        if provider::info(&h.as_file()).map_err(placeholder_error)?.is_some() {
            return Ok(());
        }
        if !self.in_placeholder_folder(&path)? {
            return Err(Error::FolderNotPlaceholder);
        }
        if self.content_key().is_none()
            && let Some((size, _)) = pre.stamp
            && (size != v.identity.size || self.hash_present(&h, size)? != v.identity.hash)
        {
            return Err(Error::Changed);
        }
        Exclusive::from_file(h.into_file()).convert(&v.identity.encode()).map_err(placeholder_error)
    }

    /// Converts a local folder to a placeholder in sync (after it was
    /// created in OneDrive), so placeholders below it are ordinary children
    /// of a placeholder folder. Best effort.
    pub fn convert_folder(&self, id: LocalId, v: &Version) -> Result<()> {
        // A folder an earlier build marked excluded, synced now (the rules
        // changed): its pin is cleared first.
        self.unmark_excluded_folder(id.0)?;
        self.convert_folder_only(id, v)
    }

    /// Folder `id` becomes a placeholder in sync, if its own folder is one
    /// (or it's directly in the sync folder). Nothing of its content
    /// changes, so no share-none handle is needed ([`Self::open_folder_ours`]).
    fn convert_folder_only(&self, id: LocalId, v: &Version) -> Result<()> {
        let (h, path) = self.open_folder_ours(id)?;
        if provider::info(&h.as_file()).map_err(placeholder_error)?.is_some() {
            return Ok(());
        }
        if !self.in_placeholder_folder(&path)? {
            return Err(Error::FolderNotPlaceholder);
        }
        provider::convert_folder(&h.as_file(), &v.identity.encode()).map_err(placeholder_error)
    }

    /// Clears a mark left by a pre-release build that marked excluded
    /// folders for File Explorer (since shelved): the folder's *excluded* pin back to
    /// unspecified. The folder stays a placeholder (in sync, with the mark's
    /// identity, which nothing reads for a folder), and is **never
    /// reverted**: reverting a marked folder has removed
    /// an online-only placeholder inside it (one the OneDrive app had left
    /// in an excluded folder; its content was still in OneDrive).
    /// Only such a mark; `Ok(true)` if its pin was changed.
    pub fn unmark_excluded_folder(&self, id: u128) -> Result<bool> {
        let Some(path) = self.folder_path(id)? else { return Ok(false) };
        let f = provider::open(&path).map_err(placeholder_error)?;
        match provider::info(&f).map_err(placeholder_error)? {
            Some(i) if i.identity == EXCLUDED_MARK && i.pin == provider::Pin::Excluded => {
                provider::set_pin(&f, provider::Pin::Unspecified).map_err(placeholder_error)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Where the folder `id` is, if it's a folder inside the sync folder
    /// (by attributes, through an attribute-only handle).
    fn folder_path(&self, id: u128) -> Result<Option<PathBuf>> {
        let Ok(probe) = self.volume().open_attributes(FileId(id), self.hint(FileId(id)).as_deref()) else {
            return Ok(None);
        };
        let Some(entry) = win::stat_handle(&probe, FileId(id))? else { return Ok(None) };
        if !entry.is_dir() {
            return Ok(None);
        }
        let path = long(&win::final_path(&probe)?);
        Ok(self.is_inside_pub(&path).then_some(path))
    }
}

/// Whether the open file's first block of [`win::overwrite_with_zeros`]
/// (all of a smaller file) is zeros: what an overwrite cut short leaves.
fn starts_with_zeros(h: &win::Handle, size: i64) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let block = i64::try_from(win::ZEROS_BLOCK).unwrap_or(i64::MAX);
    let want = usize::try_from(size.clamp(0, block)).unwrap_or(0);
    let mut buf = vec![0u8; want];
    let f = h.as_file();
    let mut file: &std::fs::File = &f;
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buf)?;
    Ok(buf.iter().all(|b| *b == 0))
}

/// Whether a file's attributes or reparse tag mark a cloud placeholder or
/// content that isn't here (offline, recalled on open or data access).
fn looks_like_placeholder(attributes: u32, reparse_tag: u32) -> bool {
    use oneup_ntfs::dirent::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    };
    attributes & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN) != 0
        || oneup_cfapi::placeholder_state(attributes, reparse_tag).is_placeholder()
}

fn placeholder_error(e: provider::Error) -> Error {
    match e {
        provider::Error::Io(io) => io.into(),
        provider::Error::Win { ref source, .. } if win::windows_error_is_busy(source) => Error::Busy,
        provider::Error::NotPlaceholder => Error::NotOrdinary,
        // Hydrated, or Windows refused (e.g. VERIFY_IN_SYNC after an edit):
        // nothing was changed; plan again.
        provider::Error::Hydrated | provider::Error::Win { .. } => {
            tracing::debug!(error = %e, "a placeholder change was refused");
            Error::Changed
        }
    }
}
