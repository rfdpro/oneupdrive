//! Conservative drive-root delta ingestion for organizational inventory.
//!
//! A durable inventory store is bound to one account and drive. The caller
//! validates the drive and seals each continuation for that binding before
//! applying its page. Completed inventories also support read-only Explorer views.

use std::collections::HashSet;

use oneup_graph::{DriveItem, Page};
use oneup_rules::ExcludeSet;
use oneup_store::{ItemState, Kind, Ops, RemoteRow, Store};

use crate::ingest::{self, Mode, Tally};

const BINDING_KEY: &str = "org_inventory.binding";
const ROOT_KEY: &str = "org_inventory.root";
const CHECKPOINT_KEY: &str = "org_inventory.checkpoint";
const MAX_SEALED_CHECKPOINT_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Blocked {
    #[error("Sign in again to read the organizational drive")]
    Reauthenticate,
    #[error("The organization requires additional sign-in claims")]
    ClaimsChallenge,
    #[error("Access to the organizational drive was denied")]
    AccessDenied,
    #[error("The organizational drive or a requested item could not be found")]
    VisibilityUnknown,
    #[error("The organizational change position expired")]
    CursorExpired,
    #[error("A removal from the organizational change feed could not be verified")]
    UnverifiedRemoval,
    #[error("The organizational change feed returned an incomplete item")]
    IncompleteItem,
    #[error("The organizational change feed and inventory disagree about the drive root")]
    RootMismatch,
    #[error("The organizational inventory belongs to a different binding")]
    BindingMismatch,
    #[error("The organizational inventory state is missing or invalid")]
    InventoryState,
    #[error("Finish the organizational inventory before inspecting its contents")]
    InventoryIncomplete,
    #[error("A requested folder was not found in the organizational inventory")]
    InventoryFolderMissing,
    #[error("The requested folder is outside the selected folder")]
    InventoryFolderOutsideScope,
    #[error("The selected file was not found in the organizational inventory")]
    InventoryFileMissing,
    #[error("The selected file is outside the selected folder")]
    InventoryFileOutsideFolder,
    #[error("The organizational inventory lacks valid size, eTag or QuickXorHash for the selected file")]
    InventoryFileVersion,
    #[error("The organizational inventory checkpoint changed")]
    CheckpointChanged,
    #[error("The organizational inventory contains unresolved or invalid parent folders")]
    UnresolvedParents,
    #[error("The organizational change feed did not provide one continuation link")]
    InvalidContinuation,
    #[error("The organizational change feed page exceeded the response size limit")]
    ResponseTooLarge,
    #[error("The organizational change feed returned HTTP {0}")]
    Response(u16),
    #[error("Could not read the organizational change feed")]
    Unavailable,
}

impl From<oneup_graph::Error> for Blocked {
    fn from(error: oneup_graph::Error) -> Self {
        match error {
            oneup_graph::Error::ClaimsChallenge => return Self::ClaimsChallenge,
            oneup_graph::Error::ResponseTooLarge => return Self::ResponseTooLarge,
            _ => {}
        }
        match error.status() {
            Some(401) => Self::Reauthenticate,
            Some(403) => Self::AccessDenied,
            Some(404) => Self::VisibilityUnknown,
            Some(410) => Self::CursorExpired,
            Some(status) => Self::Response(status),
            // Keep Graph errors out of inventory diagnostics. Response bodies
            // and request URLs can carry claims challenges or cursor tokens.
            None if matches!(error, oneup_graph::Error::NotSignedIn | oneup_graph::Error::Auth(_)) => {
                Self::Reauthenticate
            }
            None => Self::Unavailable,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Blocked(#[from] Blocked),
    #[error(transparent)]
    Store(#[from] oneup_store::Error),
}

fn populated(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn verify(item: &DriveItem, root_id: &str) -> Result<(), Blocked> {
    // Graph can represent permission or scope loss with a deleted facet.
    // Even a tombstone with a name or a deletion state is held until the
    // meaning of organizational removals has been qualified.
    if item.is_deleted() {
        return Err(Blocked::UnverifiedRemoval);
    }
    if item.is_root() != (item.id == root_id) {
        return Err(Blocked::RootMismatch);
    }
    let has_location = item.is_root() || populated(item.parent_id());
    let has_kind =
        if item.is_root() { item.is_folder() } else { item.is_folder() || item.is_package() || item.file.is_some() };
    let has_file_version =
        item.file.is_none() || (item.size.is_some_and(|size| size >= 0) && populated(item.e_tag.as_deref()));
    if item.id.is_empty() || !populated(item.name.as_deref()) || !has_location || !has_kind || !has_file_version {
        return Err(Blocked::IncompleteItem);
    }
    Ok(())
}

fn verify_page(page: &Page, root_id: &str) -> Result<(), Blocked> {
    if root_id.is_empty() {
        return Err(Blocked::RootMismatch);
    }
    let valid_continuation = match (&page.next_link, &page.delta_link) {
        (Some(link), None) | (None, Some(link)) => !link.is_empty(),
        _ => false,
    };
    if !valid_continuation {
        return Err(Blocked::InvalidContinuation);
    }
    for item in &page.value {
        verify(item, root_id)?;
    }
    Ok(())
}

fn apply_live_item(
    ops: &Ops<'_>,
    rules: &ExcludeSet,
    item: &DriveItem,
    mode: Mode,
    tally: &mut Tally,
) -> oneup_store::Result<()> {
    // Keep the Personal deletion path unreachable from this entry point.
    ops.forget_orphan(&item.id)?;
    ingest::apply_live(ops, rules, mode, item, tally)
}

/// Checks an entire organizational drive-root delta page before writing its
/// live entries to the inventory, in their feed order. The bound `root_id`
/// comes from the caller's drive metadata. On failure the page writes no rows
/// and the caller must stop consuming that feed until it can reconcile it.
/// This does not write a cursor, including on a successful final page.
pub fn apply_delta_page(
    store: &mut Store,
    rules: &ExcludeSet,
    root_id: &str,
    response: oneup_graph::Result<&Page>,
) -> Result<Tally, Error> {
    let page = response.map_err(Blocked::from)?;
    verify_page(page, root_id)?;
    store.try_write(|ops| {
        if has_inventory_metadata(ops)? {
            return Err(Blocked::InventoryState.into());
        }
        if ops.remote_root()?.is_some_and(|root| root.id != root_id) {
            return Err(Blocked::RootMismatch.into());
        }
        let mut tally = Tally::default();
        for item in &page.value {
            apply_live_item(ops, rules, item, Mode::CatchUp, &mut tally)?;
        }
        Ok(tally)
    })
}

fn has_inventory_metadata(ops: &Ops<'_>) -> oneup_store::Result<bool> {
    Ok(ops.meta_has(BINDING_KEY)? || ops.meta_has(ROOT_KEY)? || ops.meta_has(CHECKPOINT_KEY)?)
}

fn validate_binding(binding: &str, root_id: &str) -> Result<(), Blocked> {
    if binding.is_empty() {
        return Err(Blocked::BindingMismatch);
    }
    if root_id.is_empty() {
        return Err(Blocked::RootMismatch);
    }
    Ok(())
}

fn root_present(ops: &Ops<'_>, root_id: &str) -> Result<bool, Error> {
    if ops.has_other_remote_root(root_id)? {
        return Err(Blocked::RootMismatch.into());
    }
    match ops.get_item(root_id)? {
        Some(root) if root.kind == Kind::Root && root.parent_id.is_none() && !root.name.is_empty() => Ok(true),
        Some(_) => Err(Blocked::RootMismatch.into()),
        None => Ok(false),
    }
}

struct InventoryCheckpoint {
    sealed: String,
    complete: bool,
}

fn get_checkpoint(ops: &Ops<'_>, binding: &str, root_id: &str) -> Result<Option<InventoryCheckpoint>, Error> {
    let Some(saved_binding) = ops.meta_get(BINDING_KEY)? else {
        if has_inventory_metadata(ops)?
            || ops.has_remote_entries()?
            || ops.has_remote_orphans()?
            || ops.has_sync_state()?
        {
            return Err(Blocked::InventoryState.into());
        }
        return Ok(None);
    };
    if saved_binding != binding {
        return Err(Blocked::BindingMismatch.into());
    }
    let saved_root = ops.meta_get(ROOT_KEY)?.ok_or(Blocked::InventoryState)?;
    if saved_root != root_id {
        return Err(Blocked::RootMismatch.into());
    }
    if ops.has_sync_state()? {
        return Err(Blocked::InventoryState.into());
    }
    let record = ops.meta_get(CHECKPOINT_KEY)?.ok_or(Blocked::InventoryState)?;
    let (state, sealed) = record.split_once('\n').ok_or(Blocked::InventoryState)?;
    let has_root = root_present(ops, root_id)?;
    let valid = match state {
        "pending" => !has_root && !ops.has_remote_entries()?,
        "rooted" => has_root,
        "complete" => has_root && !ops.has_remote_orphans()?,
        _ => false,
    };
    if !valid || !valid_sealed_checkpoint(sealed) {
        return Err(Blocked::InventoryState.into());
    }
    Ok(Some(InventoryCheckpoint { sealed: sealed.to_owned(), complete: state == "complete" }))
}

fn valid_sealed_checkpoint(sealed: &str) -> bool {
    !sealed.is_empty()
        && sealed.len() <= MAX_SEALED_CHECKPOINT_BYTES
        && !sealed.contains(['\r', '\n'])
        && !sealed.contains("://")
}

/// Read the sealed checkpoint for the supplied versioned identity and drive
/// root. `None` identifies a fresh store. The caller must authenticate and
/// decrypt a returned checkpoint before using its continuation link.
pub fn read_checkpoint(store: &mut Store, binding: &str, root_id: &str) -> Result<Option<String>, Error> {
    validate_binding(binding, root_id)?;
    store.snapshot(|ops| Ok(get_checkpoint(ops, binding, root_id).map(|value| value.map(|value| value.sealed))))?
}

/// The direct children available for paging in a completed inventory.
pub struct InventoryFolder {
    /// Authenticate this checkpoint against the binding before using the folder metadata.
    pub sealed_checkpoint: String,
    pub child_count: u64,
}

impl std::fmt::Debug for InventoryFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventoryFolder").field("child_count", &self.child_count).finish_non_exhaustive()
    }
}

/// Inspect the selected folder itself or a folder beneath it. The checkpoint,
/// ancestry and direct child count share a database snapshot.
pub fn inspect_folder(
    store: &mut Store,
    binding: &str,
    root_id: &str,
    scope_id: &str,
    folder_id: &str,
) -> Result<InventoryFolder, Error> {
    validate_binding(binding, root_id)?;
    store.snapshot(|ops| Ok(inspect_folder_in_snapshot(ops, binding, root_id, scope_id, folder_id)))?
}

fn inspect_folder_in_snapshot(
    ops: &Ops<'_>,
    binding: &str,
    root_id: &str,
    scope_id: &str,
    folder_id: &str,
) -> Result<InventoryFolder, Error> {
    let checkpoint = complete_checkpoint(ops, binding, root_id)?;
    require_inventory_folder(ops, root_id, scope_id)?;
    if folder_id != scope_id {
        require_inventory_folder(ops, root_id, folder_id)?;
    }
    if !folder_under_scope(ops, root_id, scope_id, folder_id)? {
        return Err(Blocked::InventoryFolderOutsideScope.into());
    }
    let child_count = ops.remote_child_count(folder_id)?;
    Ok(InventoryFolder { sealed_checkpoint: checkpoint.sealed, child_count })
}

/// Page the direct, included file and folder rows in remote ID order.
/// Keep the inventory stable under the profile lock from inspection through
/// the final page. Authenticate the checkpoint and validate each row's name
/// and metadata before projecting it.
pub fn folder_children(
    store: &Store,
    folder_id: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<RemoteRow>, Error> {
    Ok(store.read(|ops| ops.remote_children_page(folder_id, after, limit))?)
}

/// The stored version and location of one file in a completed inventory.
pub struct InventoryFile {
    pub size: u64,
    pub etag: String,
    pub quickxor: [u8; 20],
    pub parent_id: String,
    /// Authenticate this checkpoint against the binding before using the file metadata.
    pub sealed_checkpoint: String,
}

impl std::fmt::Debug for InventoryFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventoryFile").field("size", &self.size).finish_non_exhaustive()
    }
}

/// Read one file beneath the selected folder or drive root in a completed,
/// bound inventory. The version, ancestry and checkpoint share a snapshot.
pub fn inspect_file(
    store: &mut Store,
    binding: &str,
    root_id: &str,
    folder_id: &str,
    item_id: &str,
) -> Result<InventoryFile, Error> {
    validate_binding(binding, root_id)?;
    store.snapshot(|ops| Ok(inspect_file_in_snapshot(ops, binding, root_id, folder_id, item_id)))?
}

fn inspect_file_in_snapshot(
    ops: &Ops<'_>,
    binding: &str,
    root_id: &str,
    folder_id: &str,
    item_id: &str,
) -> Result<InventoryFile, Error> {
    let checkpoint = complete_checkpoint(ops, binding, root_id)?;
    require_inventory_folder(ops, root_id, folder_id)?;
    let row = ops
        .get_item(item_id)?
        .filter(|row| !row.id.is_empty() && row.kind == Kind::File)
        .ok_or(Blocked::InventoryFileMissing)?;
    let parent_id = row.parent_id.filter(|id| !id.is_empty()).ok_or(Blocked::UnresolvedParents)?;
    if !folder_under_scope(ops, root_id, folder_id, &parent_id)? {
        return Err(Blocked::InventoryFileOutsideFolder.into());
    }
    let size = u64::try_from(row.size).map_err(|_| Blocked::InventoryFileVersion)?;
    let etag = row.etag.filter(|tag| !tag.is_empty()).ok_or(Blocked::InventoryFileVersion)?;
    let quickxor = row.qxh.ok_or(Blocked::InventoryFileVersion)?;
    Ok(InventoryFile { size, etag, quickxor, parent_id, sealed_checkpoint: checkpoint.sealed })
}

fn complete_checkpoint(ops: &Ops<'_>, binding: &str, root_id: &str) -> Result<InventoryCheckpoint, Error> {
    Ok(get_checkpoint(ops, binding, root_id)?
        .filter(|checkpoint| checkpoint.complete)
        .ok_or(Blocked::InventoryIncomplete)?)
}

fn require_inventory_folder(ops: &Ops<'_>, root_id: &str, folder_id: &str) -> Result<(), Error> {
    if folder_id != root_id
        && (folder_id.is_empty() || !ops.get_item(folder_id)?.is_some_and(|row| row.kind == Kind::Folder))
    {
        return Err(Blocked::InventoryFolderMissing.into());
    }
    Ok(())
}

fn folder_under_scope(ops: &Ops<'_>, root_id: &str, scope_id: &str, folder_id: &str) -> Result<bool, Error> {
    let mut current = folder_id.to_owned();
    let mut anchor = current.clone();
    let mut distance = 0usize;
    let mut window = 1usize;
    let mut inside = scope_id == root_id;
    while current != root_id {
        inside |= current == scope_id;
        if ops.item_state(&current)? != ItemState::Included {
            return Err(Blocked::UnresolvedParents.into());
        }
        current = ops
            .get_item(&current)?
            .filter(|row| row.kind == Kind::Folder && !row.name.is_empty())
            .and_then(|row| row.parent_id)
            .filter(|parent| !parent.is_empty())
            .ok_or(Blocked::UnresolvedParents)?;

        // Brent's cycle detection keeps one anchor while checking each edge
        // on the way to the root, including those above the selected folder.
        distance += 1;
        if current == anchor {
            return Err(Blocked::UnresolvedParents.into());
        }
        if distance == window {
            anchor.clone_from(&current);
            window = window.saturating_mul(2);
            distance = 0;
        }
    }
    Ok(inside)
}

/// Apply a guarded page and replace its checkpoint in one durable transaction.
/// The supplied ciphertext must seal this page's continuation for the bound
/// identity. Pass the previously read ciphertext as `expected`, or `None`
/// for the first page of a fresh inventory. A rejected page commits nothing.
pub fn apply_checkpointed_page(
    store: &mut Store,
    rules: &ExcludeSet,
    binding: &str,
    root_id: &str,
    expected: Option<&str>,
    sealed: &str,
    response: oneup_graph::Result<&Page>,
) -> Result<Tally, Error> {
    let page = response.map_err(Blocked::from)?;
    validate_binding(binding, root_id)?;
    verify_page(page, root_id)?;
    if !valid_sealed_checkpoint(sealed)
        || expected == Some(sealed)
        || page.next_link.as_deref().or(page.delta_link.as_deref()) == Some(sealed)
    {
        return Err(Blocked::InventoryState.into());
    }

    store.try_write_durable(|ops| {
        if get_checkpoint(ops, binding, root_id)?.as_ref().map(|checkpoint| checkpoint.sealed.as_str()) != expected {
            return Err(Blocked::CheckpointChanged.into());
        }
        let mut tally = Tally::default();
        apply_checkpointed_rows(ops, rules, page, root_id, &mut tally)?;
        reconcile_page_orphans(ops, rules, page, root_id, &mut tally)?;
        let has_root = root_present(ops, root_id)?;
        let state = if page.delta_link.is_some() {
            if !has_root {
                return Err(Blocked::RootMismatch.into());
            }
            if ops.has_remote_orphans()? {
                return Err(Blocked::UnresolvedParents.into());
            }
            tally.orphaned = 0;
            "complete"
        } else if has_root {
            "rooted"
        } else {
            "pending"
        };
        if expected.is_none() {
            ops.meta_set(BINDING_KEY, binding)?;
            ops.meta_set(ROOT_KEY, root_id)?;
        }
        ops.meta_set_ahead(CHECKPOINT_KEY, &format!("{state}\n{sealed}"))?;
        Ok(tally)
    })
}

fn apply_checkpointed_rows(
    ops: &Ops<'_>,
    rules: &ExcludeSet,
    page: &Page,
    root_id: &str,
    tally: &mut Tally,
) -> Result<(), Error> {
    let mut moved_folders = HashSet::new();
    for item in &page.value {
        let row = ingest::to_row(item).ok_or(Blocked::IncompleteItem)?;
        if verify_edge(ops, &row)? {
            moved_folders.insert(item.id.as_str());
        }
        apply_live_item(ops, rules, item, Mode::Enumerate, tally)?;
    }
    // A page can move a folder and then move the descendant that had still
    // pointed back up to it. Check the final edges before visiting buffered rows.
    for folder in moved_folders {
        if let Some(parent) = ops.remote_parent_id(folder)? {
            verify_moved_folder(ops, folder, parent, root_id)?;
        }
    }
    Ok(())
}

/// Validate the immediate parent and identify folder moves. Only a move can
/// disconnect an already placed subtree, since new items need a known parent.
fn verify_edge(ops: &Ops<'_>, row: &RemoteRow) -> Result<bool, Error> {
    let previous = ops.get_item(&row.id)?;
    if previous.as_ref().is_some_and(|previous| previous.kind != row.kind) {
        return Err(Blocked::IncompleteItem.into());
    }
    let Some(parent) = row.parent_id.as_deref() else { return Ok(false) };
    if parent == row.id || ops.get_item(parent)?.is_some_and(|row| !matches!(row.kind, Kind::Folder | Kind::Root)) {
        return Err(Blocked::UnresolvedParents.into());
    }
    Ok(row.kind == Kind::Folder && ops.remote_parent_id(&row.id)?.is_some_and(|previous| previous != parent))
}

fn verify_moved_folder(ops: &Ops<'_>, folder: &str, mut parent: String, root_id: &str) -> Result<(), Error> {
    let mut ahead = Some(parent.clone());
    while parent != root_id {
        if parent == folder {
            return Err(Blocked::UnresolvedParents.into());
        }
        parent = ops.remote_parent_id(&parent)?.ok_or(Blocked::UnresolvedParents)?;
        if let Some(ancestor) = ahead {
            ahead = match ops.remote_parent_id(&ancestor)? {
                Some(parent) => ops.remote_parent_id(&parent)?,
                None => None,
            };
        }
        if ahead.as_deref() == Some(&parent) {
            return Err(Blocked::UnresolvedParents.into());
        }
    }
    Ok(())
}

/// Parents first seen on this page are the only ones that can unlock earlier
/// orphans. Follow those subtrees through the indexes and climb via each folder's
/// stored parent, keeping one buffered child in memory, even in a wide subtree.
fn reconcile_page_orphans(
    ops: &Ops<'_>,
    rules: &ExcludeSet,
    page: &Page,
    root_id: &str,
    tally: &mut Tally,
) -> Result<(), Error> {
    for item in page.value.iter().filter(|item| item.is_folder()) {
        if ops.item_state(&item.id)? == ItemState::Absent {
            continue;
        }
        let mut parent = item.id.clone();
        loop {
            if let Some(child) = ops.first_remote_orphan_child(&parent)? {
                let child_id = child.id.clone();
                let folder = child.kind == Kind::Folder;
                if verify_edge(ops, &child)? {
                    verify_moved_folder(ops, &child_id, parent.clone(), root_id)?;
                }
                ops.forget_orphan(&child_id)?;
                // The qualification inventory does no subtree enumeration.
                // Keep only numeric counts from earlier pages' deferred rows.
                let mut resolved = Tally::default();
                ingest::apply_row(ops, rules, Mode::Enumerate, child, None, &mut resolved)?;
                resolved.needs_enumeration.clear();
                tally.add(&resolved);
                if folder {
                    parent = child_id;
                }
            } else if parent == item.id {
                break;
            } else {
                parent = ops.remote_parent_id(&parent)?.ok_or(Blocked::UnresolvedParents)?;
            }
        }
    }
    Ok(())
}
