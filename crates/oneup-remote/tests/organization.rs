//! Synthetic Graph responses and temporary inventories. No service calls.

#![allow(clippy::unwrap_used)]

use oneup_graph::{DriveItem, Page};
use oneup_remote::ingest::{Tally, resolve_local_orphans};
use oneup_remote::organization::{
    Blocked, Error, apply_checkpointed_page, apply_delta_page, folder_children, inspect_file, inspect_folder,
    read_checkpoint,
};
use oneup_rules::ExcludeSet;
use oneup_store::{Cursor, CursorState, Store};
use oneup_sync::{Base, LocalId, NodeKind, ROOT, RemoteId};

const ROOT_ENTRY: &str = r#"{"id":"root","name":"Documents","folder":{},"root":{}}"#;
const FOLDER: &str = r#"{"id":"folder","name":"Reports","folder":{},"parentReference":{"id":"root"}}"#;
const FILE: &str =
    r#"{"id":"file","name":"Report.txt","size":42,"eTag":"v1","file":{},"parentReference":{"id":"folder"}}"#;
const RENAME: &str =
    r#"{"id":"file","name":"Quarterly.txt","size":42,"eTag":"v2","file":{},"parentReference":{"id":"folder"}}"#;

fn page(entries: &[&str]) -> Page {
    let value = entries.iter().map(|json| serde_json::from_str::<DriveItem>(json).unwrap()).collect();
    Page { value, next_link: None, delta_link: Some("another-position".into()) }
}

fn checkpoint() -> Cursor {
    Cursor { delta_link: "previous-position".into(), taken_at_ms: 1, state: CursorState::Current }
}

fn inventory() -> Store {
    let mut store = Store::open_in_memory().unwrap();
    apply_delta_page(&mut store, &ExcludeSet::none(), "root", Ok(&page(&[ROOT_ENTRY, FOLDER, FILE]))).unwrap();
    // Supply synced records so an accidental call to the Personal deletion
    // path could manufacture evidence for the folder and its descendant.
    store
        .write(|ops| {
            for (sid, parent, name, remote, kind, size) in [
                (ROOT, None, "", "root", NodeKind::Folder, 0),
                (1, Some(ROOT), "Reports", "folder", NodeKind::Folder, 0),
                (2, Some(1), "Report.txt", "file", NodeKind::File, 42),
            ] {
                ops.synced_put(&Base {
                    sid,
                    parent,
                    name: name.into(),
                    kind,
                    size,
                    hash: None,
                    local: Some(LocalId(u128::from(sid) + 100)),
                    local_mtime: 1,
                    remote: Some(RemoteId(remote.into())),
                    remote_etag: "v1".into(),
                })?;
            }
            ops.set_cursor(&checkpoint())
        })
        .unwrap();
    store
}

fn assert_retained(store: &Store) {
    store
        .read(|ops| {
            assert_eq!(ops.get_item("folder")?.unwrap().name, "Reports");
            let file = ops.get_item("file")?.unwrap();
            assert_eq!(file.name, "Report.txt");
            assert_eq!(file.parent_id.as_deref(), Some("folder"));
            assert_eq!(file.etag.as_deref(), Some("v1"));
            assert_eq!(ops.cursor()?, Some(checkpoint()));
            assert_eq!(ops.synced_stats()?.remote_tombstones, 0);
            assert!(ops.remote_gone_reported(&[1, 2])?.is_empty());
            assert!(ops.deleted_from(&RemoteId("folder".into()))?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn deletion_like_entries_hold_the_whole_page_without_recording_evidence() {
    let mut store = inventory();
    for removal in [
        r#"{"id":"folder","deleted":{},"@microsoft.graph.sharedChanged":"True"}"#,
        r#"{"id":"folder","name":"Reports","deleted":{"state":"deleted"},"parentReference":{"id":"root"}}"#,
    ] {
        let changes = page(&[RENAME, removal]);
        let result = apply_delta_page(&mut store, &ExcludeSet::none(), "root", Ok(&changes));
        assert!(matches!(result, Err(Error::Blocked(Blocked::UnverifiedRemoval))));
        assert_retained(&store);
    }
}

#[test]
fn a_ctag_omission_is_accepted_and_the_last_duplicate_wins() {
    let mut store = inventory();
    let changes = page(&[FILE, RENAME]);
    assert!(changes.value.iter().all(|item| item.c_tag.is_none()));
    let tally = apply_delta_page(&mut store, &ExcludeSet::none(), "root", Ok(&changes)).unwrap();
    assert_eq!((tally.stored, tally.deleted), (2, 0));
    store
        .read(|ops| {
            let row = ops.get_item("file")?.unwrap();
            assert_eq!(row.name, "Quarterly.txt");
            assert_eq!(row.etag.as_deref(), Some("v2"));
            assert_eq!(ops.cursor()?, Some(checkpoint()));
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_newer_duplicate_supersedes_an_orphan_from_an_earlier_page() {
    let mut store = Store::open_in_memory().unwrap();
    let rules = ExcludeSet::none();
    let mut first = page(&[ROOT_ENTRY, FILE]);
    first.delta_link = None;
    first.next_link = Some("next-page".into());
    apply_delta_page(&mut store, &rules, "root", Ok(&first)).unwrap();

    let moved = r#"{"id":"file","name":"Latest.txt","size":42,"eTag":"v2","file":{},"parentReference":{"id":"root"}}"#;
    let mut tally = apply_delta_page(&mut store, &rules, "root", Ok(&page(&[moved, FOLDER]))).unwrap();
    store
        .write(|ops| {
            resolve_local_orphans(ops, &rules, &mut tally)?;
            assert_eq!(ops.stats()?.orphans, 0);
            let row = ops.get_item("file")?.unwrap();
            assert_eq!(row.name, "Latest.txt");
            assert_eq!(row.parent_id.as_deref(), Some("root"));
            assert_eq!(row.etag.as_deref(), Some("v2"));
            Ok(())
        })
        .unwrap();
}

#[test]
fn sparse_entries_and_malformed_links_hold_the_whole_page() {
    let mut store = inventory();
    let rules = ExcludeSet::none();
    for sparse in [
        r#"{"id":"file","size":42,"eTag":"v2","file":{},"parentReference":{"id":"folder"}}"#,
        r#"{"id":"file","name":"Report.txt","size":42,"eTag":"v2","parentReference":{"id":"folder"}}"#,
        r#"{"id":"file","name":"Report.txt","file":{},"parentReference":{"id":"folder"}}"#,
        r#"{"id":"root","name":"Documents","file":{},"size":0,"eTag":"v2","root":{}}"#,
    ] {
        let changes = page(&[RENAME, sparse]);
        let result = apply_delta_page(&mut store, &rules, "root", Ok(&changes));
        assert!(matches!(result, Err(Error::Blocked(Blocked::IncompleteItem))));
        assert_retained(&store);
    }
    let mut changes = page(&[RENAME]);
    changes.next_link = Some("another-page".into());
    let result = apply_delta_page(&mut store, &rules, "root", Ok(&changes));
    assert!(matches!(result, Err(Error::Blocked(Blocked::InvalidContinuation))));
    assert_retained(&store);
}

#[test]
fn access_failures_and_cursor_expiry_preserve_the_inventory_and_checkpoint() {
    let mut store = inventory();
    let rules = ExcludeSet::none();
    for (status, expected) in [
        (401, Blocked::Reauthenticate),
        (403, Blocked::AccessDenied),
        (404, Blocked::VisibilityUnknown),
        (410, Blocked::CursorExpired),
        (429, Blocked::Response(429)),
    ] {
        let error = oneup_graph::Error::Status { status, what: "cursor-token".into(), body: "claims".into() };
        let error = apply_delta_page(&mut store, &rules, "root", Err(error)).unwrap_err();
        let message = error.to_string();
        assert!(!message.contains("cursor-token"));
        assert!(!message.contains("claims"));
        assert!(matches!(error, Error::Blocked(blocked) if blocked == expected));
        assert_retained(&store);
    }
    let error = apply_delta_page(&mut store, &rules, "root", Err(oneup_graph::Error::NotSignedIn));
    assert!(matches!(error, Err(Error::Blocked(Blocked::Reauthenticate))));
    assert_retained(&store);
}

#[test]
fn absence_and_moves_to_an_unknown_parent_supply_no_deletion_evidence() {
    let mut store = inventory();
    let rules = ExcludeSet::none();
    apply_delta_page(&mut store, &rules, "root", Ok(&page(&[]))).unwrap();
    let moved =
        r#"{"id":"file","name":"Report.txt","size":42,"eTag":"v2","file":{},"parentReference":{"id":"unknown"}}"#;
    let tally = apply_delta_page(&mut store, &rules, "root", Ok(&page(&[moved]))).unwrap();
    assert_eq!((tally.orphaned, tally.deleted), (1, 0));
    assert_eq!(store.read(|ops| ops.orphan_missing_parents()).unwrap(), ["unknown"]);
    assert_retained(&store);
}

#[test]
fn parents_can_arrive_after_children_on_later_pages() {
    let mut store = Store::open_in_memory().unwrap();
    let rules = ExcludeSet::none();
    let mut children = page(&[FILE, FOLDER]);
    children.next_link = Some("another-page".into());
    children.delta_link = None;
    let tally = apply_delta_page(&mut store, &rules, "root", Ok(&children)).unwrap();
    assert_eq!((tally.orphaned, tally.deleted), (2, 0));
    let parents = page(&[ROOT_ENTRY]);
    apply_delta_page(&mut store, &rules, "root", Ok(&parents)).unwrap();
    store
        .write(|ops| {
            let mut tally = Tally::default();
            resolve_local_orphans(ops, &rules, &mut tally)?;
            assert_eq!((tally.stored, tally.deleted), (2, 0));
            assert_eq!(ops.get_item("file")?.unwrap().parent_id.as_deref(), Some("folder"));
            assert!(ops.orphan_missing_parents()?.is_empty());
            assert!(ops.cursor()?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn rejects_the_wrong_stored_or_reported_drive_root() {
    let mut store = inventory();
    let rules = ExcludeSet::none();
    let wrong_feed = r#"{"id":"unexpected","name":"Documents","folder":{},"root":{}}"#;
    for (root_id, changes) in [("root", page(&[wrong_feed])), ("unexpected", page(&[RENAME])), ("", page(&[]))] {
        let result = apply_delta_page(&mut store, &rules, root_id, Ok(&changes));
        assert!(matches!(result, Err(Error::Blocked(Blocked::RootMismatch))));
        assert_retained(&store);
    }
}

const BINDING: &str = "v1:tenant:user:app:scope:profile:drive:root";
const NEXT_SEAL: &str = "[153,112,92,227]";
const FINAL_SEAL: &str = "[252,179,230,140]";

const NESTED_FOLDER: &str = r#"{"id":"nested","name":"Monthly","folder":{},"parentReference":{"id":"folder"}}"#;
const NESTED_FILE: &str = r#"{
    "id":"file","name":"Report.txt","size":42,"eTag":"v1","parentReference":{"id":"nested"},
    "file":{"hashes":{"quickXorHash":"AQEBAQEBAQEBAQEBAQEBAQEBAQE="}}
}"#;

fn inspection_inventory(binding: &str, first: &Page, sealed: &str) -> Store {
    let mut store = Store::open_in_memory().unwrap();
    apply_checkpointed_page(&mut store, &ExcludeSet::none(), binding, "root", None, sealed, Ok(first)).unwrap();
    store
}

#[test]
fn folder_inspection_is_bound_to_a_completed_inventory_and_scope() {
    let sibling = r#"{"id":"sibling","name":"Other","folder":{},"parentReference":{"id":"root"}}"#;
    let entries = [ROOT_ENTRY, FOLDER, NESTED_FOLDER, NESTED_FILE, sibling];
    let mut pending = inspection_inventory(BINDING, &partial_page(&[]), NEXT_SEAL);
    assert!(matches!(
        inspect_folder(&mut pending, BINDING, "root", "root", "root"),
        Err(Error::Blocked(Blocked::InventoryIncomplete))
    ));
    let mut store = inspection_inventory(BINDING, &partial_page(&entries), NEXT_SEAL);
    assert!(matches!(
        inspect_folder(&mut store, BINDING, "root", "folder", "folder"),
        Err(Error::Blocked(Blocked::InventoryIncomplete))
    ));
    apply_checkpointed_page(
        &mut store,
        &ExcludeSet::none(),
        BINDING,
        "root",
        Some(NEXT_SEAL),
        FINAL_SEAL,
        Ok(&page(&[])),
    )
    .unwrap();

    for (scope, folder, count) in [("root", "root", 2), ("folder", "folder", 1), ("folder", "nested", 1)] {
        let info = inspect_folder(&mut store, BINDING, "root", scope, folder).unwrap();
        assert_eq!(info.sealed_checkpoint, FINAL_SEAL);
        assert_eq!(info.child_count, count);
    }
    for (scope, folder, blocked) in [
        ("folder", "sibling", Blocked::InventoryFolderOutsideScope),
        ("folder", "root", Blocked::InventoryFolderOutsideScope),
        ("nested", "folder", Blocked::InventoryFolderOutsideScope),
        ("folder", "file", Blocked::InventoryFolderMissing),
        ("folder", "", Blocked::InventoryFolderMissing),
        ("missing", "nested", Blocked::InventoryFolderMissing),
    ] {
        assert!(matches!(
            inspect_folder(&mut store, BINDING, "root", scope, folder),
            Err(Error::Blocked(reason)) if reason == blocked
        ));
    }
    assert_eq!(store.read(|ops| ops.durable_commits()).unwrap(), 2);

    let other_binding = "another-account-and-drive";
    let mut other = inspection_inventory(other_binding, &page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER]), NEXT_SEAL);
    assert!(matches!(
        inspect_folder(&mut other, BINDING, "root", "folder", "nested"),
        Err(Error::Blocked(Blocked::BindingMismatch))
    ));
    assert!(matches!(
        inspect_folder(&mut other, other_binding, "wrong-root", "folder", "nested"),
        Err(Error::Blocked(Blocked::RootMismatch))
    ));
    let empty = inspect_folder(&mut other, other_binding, "root", "folder", "nested").unwrap();
    assert_eq!(empty.sealed_checkpoint, NEXT_SEAL);
    assert_eq!(empty.child_count, 0);
    assert!(folder_children(&other, "nested", None, 10).unwrap().is_empty());
}

#[test]
fn folder_children_page_a_wide_folder_by_id_and_return_raw_metadata() {
    const WIDTH: usize = 2_048;
    const LIMIT: usize = 37;
    let package = r#"{"id":"package","name":"Notebook","package":{},"parentReference":{"id":"folder"}}"#;
    let mut wide = page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, package, NESTED_FILE]);
    // Insert out of ID order, with names ordered oppositely and no file hash.
    for n in (0..WIDTH).rev() {
        wide.value.push(
            serde_json::from_value(serde_json::json!({
                "id": format!("item{n:04}"),
                "name": format!("{}:Report.txt", WIDTH - n),
                "size": 42,
                "eTag": "v1",
                "file": {},
                "parentReference": {"id": "folder"}
            }))
            .unwrap(),
        );
    }
    let mut store = inspection_inventory(BINDING, &wide, FINAL_SEAL);
    let count = inspect_folder(&mut store, BINDING, "root", "folder", "folder").unwrap().child_count;
    assert_eq!(count, (WIDTH + 1) as u64);
    assert!(folder_children(&store, "folder", None, 0).unwrap().is_empty());
    let first = folder_children(&store, "folder", None, 1).unwrap();
    assert_eq!(first[0].name, format!("{WIDTH}:Report.txt"));
    assert!(first[0].qxh.is_none());

    let mut after = None;
    let mut seen = 0;
    loop {
        let rows = folder_children(&store, "folder", after.as_deref(), LIMIT).unwrap();
        assert!(rows.len() <= LIMIT);
        let Some(last) = rows.last() else { break };
        for row in &rows {
            let id = if seen < WIDTH { format!("item{seen:04}") } else { "nested".to_owned() };
            assert_eq!(row.id, id);
            assert_eq!(row.parent_id.as_deref(), Some("folder"));
            seen += 1;
        }
        after = Some(last.id.clone());
    }
    assert_eq!(seen as u64, count);
    assert_eq!(store.read(|ops| ops.durable_commits()).unwrap(), 1);
}

#[test]
fn inspection_returns_only_the_bound_nested_file_version_and_checkpoint() {
    let mut first = inspection_inventory(BINDING, &page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, NESTED_FILE]), FINAL_SEAL);
    let other_binding = "another-account-and-drive";
    let other_file = NESTED_FILE.replace("42", "93").replace("v1", "v2");
    let mut other =
        inspection_inventory(other_binding, &page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, &other_file]), NEXT_SEAL);

    for (store, binding, size, etag, sealed) in
        [(&mut first, BINDING, 42, "v1", FINAL_SEAL), (&mut other, other_binding, 93, "v2", NEXT_SEAL)]
    {
        let file = inspect_file(store, binding, "root", "folder", "file").unwrap();
        assert_eq!(file.size, size);
        assert_eq!(file.etag, etag);
        assert_eq!(file.quickxor, [1; 20]);
        assert_eq!(file.parent_id, "nested");
        assert_eq!(file.sealed_checkpoint, sealed);
        let from_root = inspect_file(store, binding, "root", "root", "file").unwrap();
        assert_eq!(from_root.etag, etag);
        assert_eq!(store.read(|ops| ops.durable_commits()).unwrap(), 1);
    }
    assert!(matches!(
        inspect_file(&mut other, BINDING, "root", "folder", "file"),
        Err(Error::Blocked(Blocked::BindingMismatch))
    ));
    assert!(matches!(
        inspect_file(&mut first, BINDING, "wrong-root", "folder", "file"),
        Err(Error::Blocked(Blocked::RootMismatch))
    ));
}

#[test]
fn inspection_distinguishes_a_partial_inventory_from_missing_or_out_of_scope_items() {
    let sibling = r#"{"id":"sibling","name":"Other","folder":{},"parentReference":{"id":"root"}}"#;
    let mut store = inspection_inventory(
        BINDING,
        &partial_page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, NESTED_FILE, sibling]),
        NEXT_SEAL,
    );
    assert!(matches!(
        inspect_file(&mut store, BINDING, "root", "folder", "file"),
        Err(Error::Blocked(Blocked::InventoryIncomplete))
    ));
    apply_checkpointed_page(
        &mut store,
        &ExcludeSet::none(),
        BINDING,
        "root",
        Some(NEXT_SEAL),
        FINAL_SEAL,
        Ok(&page(&[])),
    )
    .unwrap();
    for (folder, file, expected) in [
        ("absent", "file", Blocked::InventoryFolderMissing),
        ("folder", "absent", Blocked::InventoryFileMissing),
        ("folder", "nested", Blocked::InventoryFileMissing),
        ("sibling", "file", Blocked::InventoryFileOutsideFolder),
    ] {
        assert!(
            matches!(inspect_file(&mut store, BINDING, "root", folder, file), Err(Error::Blocked(e)) if e == expected)
        );
    }
}

#[test]
fn inspection_rejects_damaged_parent_chains_even_above_the_selected_folder() {
    let mut store = inspection_inventory(BINDING, &page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, NESTED_FILE]), FINAL_SEAL);
    for (folder, parent) in [("folder", "nested"), ("folder", "missing"), ("folder", "file"), ("nested", "nested")] {
        let original = store.read(|ops| ops.get_item(folder)).unwrap().unwrap();
        let mut damaged = original.clone();
        damaged.parent_id = Some(parent.into());
        store.write(|ops| ops.upsert_item(&damaged, false)).unwrap();
        assert!(matches!(
            inspect_file(&mut store, BINDING, "root", "folder", "file"),
            Err(Error::Blocked(Blocked::UnresolvedParents))
        ));
        assert!(matches!(
            inspect_folder(&mut store, BINDING, "root", "folder", "nested"),
            Err(Error::Blocked(Blocked::UnresolvedParents))
        ));
        store.write(|ops| ops.upsert_item(&original, false)).unwrap();
    }
    let folder = store.read(|ops| ops.get_item("folder")).unwrap().unwrap();
    store.write(|ops| ops.upsert_item(&folder, true)).unwrap();
    assert!(matches!(
        inspect_file(&mut store, BINDING, "root", "nested", "file"),
        Err(Error::Blocked(Blocked::UnresolvedParents))
    ));
    assert!(matches!(
        inspect_folder(&mut store, BINDING, "root", "folder", "folder"),
        Err(Error::Blocked(Blocked::UnresolvedParents))
    ));
}

#[test]
fn inspection_requires_a_valid_size_etag_and_quickxorhash() {
    let mut store = inspection_inventory(BINDING, &page(&[ROOT_ENTRY, FOLDER, NESTED_FOLDER, NESTED_FILE]), FINAL_SEAL);
    let original = store.read(|ops| ops.get_item("file")).unwrap().unwrap();
    let mut no_hash = original.clone();
    no_hash.qxh = None;
    let mut no_etag = original.clone();
    no_etag.etag = Some(String::new());
    let mut bad_size = original;
    bad_size.size = -1;
    for damaged in [no_hash, no_etag, bad_size] {
        store.write(|ops| ops.upsert_item(&damaged, false)).unwrap();
        assert!(matches!(
            inspect_file(&mut store, BINDING, "root", "folder", "file"),
            Err(Error::Blocked(Blocked::InventoryFileVersion))
        ));
    }
}

struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("oneup-org-inventory-{tag}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Store {
        Store::open(&self.0.join("inventory.db"), 1024).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for name in ["inventory.db-wal", "inventory.db-shm", "inventory.db"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn partial_page(entries: &[&str]) -> Page {
    Page {
        next_link: Some("https://graph.microsoft.com/v1.0/drives/drive/root/delta?$skiptoken=private-next".into()),
        delta_link: None,
        ..page(entries)
    }
}

#[test]
fn reopens_with_partial_rows_and_checkpoint_then_atomically_finishes() {
    let db = TempDb::new("reopen");
    let rules = ExcludeSet::none();
    {
        let mut store = db.open();
        assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap(), None);
        let first = partial_page(&[FILE, FOLDER]);
        let tally = apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, NEXT_SEAL, Ok(&first)).unwrap();
        assert_eq!(tally.orphaned, 2);
        store
            .read(|ops| {
                assert_eq!(ops.durable_commits()?, 1);
                assert!(ops.has_remote_orphans()?);
                assert!(ops.cursor()?.is_none());
                assert!(ops.meta_under("org_inventory")?.iter().all(|(_, value)| !value.contains("private-next")));
                Ok(())
            })
            .unwrap();
    }

    {
        let mut store = db.open();
        let actual = read_checkpoint(&mut store, BINDING, "root").unwrap();
        assert_eq!(actual.as_deref(), Some(NEXT_SEAL));
        let missing = r#"{"id":"missing","name":"Unknown parent","folder":{},"parentReference":{"id":"unknown"}}"#;
        let incomplete = page(&[ROOT_ENTRY, missing]);
        let result = apply_checkpointed_page(
            &mut store,
            &rules,
            BINDING,
            "root",
            actual.as_deref(),
            FINAL_SEAL,
            Ok(&incomplete),
        );
        assert!(matches!(result, Err(Error::Blocked(Blocked::UnresolvedParents))));
    }

    let mut store = db.open();
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some(NEXT_SEAL));
    store
        .read(|ops| {
            assert_eq!(ops.durable_commits()?, 1);
            assert_eq!(ops.stats()?.orphans, 2);
            assert!(ops.get_item("root")?.is_none());
            assert!(ops.get_item("folder")?.is_none());
            assert!(ops.get_item("file")?.is_none());
            Ok(())
        })
        .unwrap();
    let tally = apply_checkpointed_page(
        &mut store,
        &rules,
        BINDING,
        "root",
        Some(NEXT_SEAL),
        FINAL_SEAL,
        Ok(&page(&[ROOT_ENTRY])),
    )
    .unwrap();
    assert_eq!((tally.stored, tally.orphaned, tally.deleted), (3, 0, 0));
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some(FINAL_SEAL));
    store
        .read(|ops| {
            assert_eq!(ops.durable_commits()?, 2);
            assert_eq!(ops.get_item("file")?.unwrap().parent_id.as_deref(), Some("folder"));
            assert!(!ops.has_remote_orphans()?);
            assert!(ops.cursor()?.is_none());
            Ok(())
        })
        .unwrap();
    apply_checkpointed_page(&mut store, &rules, BINDING, "root", Some(FINAL_SEAL), "[231,0]", Ok(&page(&[]))).unwrap();
}

#[test]
fn terminal_page_requires_root_and_plaintext_checkpoints_are_refused() {
    let rules = ExcludeSet::none();
    let mut store = Store::open_in_memory().unwrap();
    let result = apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, FINAL_SEAL, Ok(&page(&[FOLDER])));
    assert!(matches!(result, Err(Error::Blocked(Blocked::RootMismatch))));
    let changes = partial_page(&[ROOT_ENTRY]);
    for invalid in ["", "line\nbreak", "https://graph.microsoft.com/unsealed", changes.next_link.as_deref().unwrap()] {
        let result = apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, invalid, Ok(&changes));
        assert!(matches!(result, Err(Error::Blocked(Blocked::InventoryState))));
    }
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap(), None);
    assert_eq!(store.read(|ops| ops.durable_commits()).unwrap(), 0);
}

#[test]
fn checkpoint_comparison_rejects_a_concurrent_stale_page() {
    let rules = ExcludeSet::none();
    let db = TempDb::new("stale");
    let mut first = db.open();
    apply_checkpointed_page(
        &mut first,
        &rules,
        BINDING,
        "root",
        None,
        NEXT_SEAL,
        Ok(&partial_page(&[ROOT_ENTRY, FOLDER, FILE])),
    )
    .unwrap();
    let mut other = db.open();
    let stale = read_checkpoint(&mut other, BINDING, "root").unwrap();
    apply_checkpointed_page(&mut first, &rules, BINDING, "root", Some(NEXT_SEAL), FINAL_SEAL, Ok(&page(&[RENAME])))
        .unwrap();
    let result =
        apply_checkpointed_page(&mut other, &rules, BINDING, "root", stale.as_deref(), "[3,4]", Ok(&page(&[FILE])));
    assert!(matches!(result, Err(Error::Blocked(Blocked::CheckpointChanged))));
    assert_eq!(read_checkpoint(&mut other, BINDING, "root").unwrap().as_deref(), Some(FINAL_SEAL));
    other
        .read(|ops| {
            assert_eq!(ops.durable_commits()?, 2);
            assert_eq!(ops.get_item("file")?.unwrap().etag.as_deref(), Some("v2"));
            Ok(())
        })
        .unwrap();
}

#[test]
fn bound_inventory_refuses_removals_and_access_failures_without_advancing() {
    let rules = ExcludeSet::none();
    let mut store = Store::open_in_memory().unwrap();
    apply_checkpointed_page(
        &mut store,
        &rules,
        BINDING,
        "root",
        None,
        NEXT_SEAL,
        Ok(&partial_page(&[ROOT_ENTRY, FOLDER, FILE])),
    )
    .unwrap();
    let removal = r#"{"id":"folder","deleted":{}}"#;
    let result = apply_checkpointed_page(
        &mut store,
        &rules,
        BINDING,
        "root",
        Some(NEXT_SEAL),
        FINAL_SEAL,
        Ok(&page(&[RENAME, removal])),
    );
    assert!(matches!(result, Err(Error::Blocked(Blocked::UnverifiedRemoval))));
    let expired = oneup_graph::Error::Status { status: 410, what: "cursor-token".into(), body: "claims".into() };
    let result =
        apply_checkpointed_page(&mut store, &rules, BINDING, "root", Some(NEXT_SEAL), FINAL_SEAL, Err(expired));
    assert!(matches!(result, Err(Error::Blocked(Blocked::CursorExpired))));
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some(NEXT_SEAL));
    store
        .read(|ops| {
            assert_eq!(ops.durable_commits()?, 1);
            assert_eq!(ops.get_item("file")?.unwrap().etag.as_deref(), Some("v1"));
            assert_eq!(ops.synced_stats()?.remote_tombstones, 0);
            assert!(ops.cursor()?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn checks_binding_before_releasing_sealed_state_and_refuses_damaged_metadata() {
    let rules = ExcludeSet::none();
    let mut store = Store::open_in_memory().unwrap();
    apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, FINAL_SEAL, Ok(&page(&[ROOT_ENTRY]))).unwrap();
    let result = apply_delta_page(&mut store, &rules, "root", Ok(&page(&[FOLDER])));
    assert!(matches!(result, Err(Error::Blocked(Blocked::InventoryState))));
    assert!(matches!(read_checkpoint(&mut store, BINDING, "wrong"), Err(Error::Blocked(Blocked::RootMismatch))));

    let checkpoint_key = "org_inventory.checkpoint";
    store.write(|ops| ops.meta_set(checkpoint_key, "corrupt")).unwrap();
    assert!(matches!(read_checkpoint(&mut store, "different", "root"), Err(Error::Blocked(Blocked::BindingMismatch))));
    assert!(matches!(read_checkpoint(&mut store, BINDING, "root"), Err(Error::Blocked(Blocked::InventoryState))));
    store.write(|ops| ops.meta_delete(checkpoint_key)).unwrap();
    assert!(matches!(read_checkpoint(&mut store, BINDING, "root"), Err(Error::Blocked(Blocked::InventoryState))));

    store.write(|ops| ops.meta_set(checkpoint_key, &format!("complete\n{FINAL_SEAL}"))).unwrap();
    store
        .write(|ops| {
            let mut duplicate_root = ops.get_item("root")?.unwrap();
            duplicate_root.id = "foreign-root".into();
            ops.upsert_item(&duplicate_root, false)
        })
        .unwrap();
    assert!(matches!(read_checkpoint(&mut store, BINDING, "root"), Err(Error::Blocked(Blocked::RootMismatch))));
    store.write(|ops| ops.clear_remote()).unwrap();
    assert!(matches!(read_checkpoint(&mut store, BINDING, "root"), Err(Error::Blocked(Blocked::InventoryState))));
    assert!(matches!(read_checkpoint(&mut inventory(), BINDING, "root"), Err(Error::Blocked(Blocked::InventoryState))));
}

#[test]
fn cyclic_folder_moves_and_file_parents_hold_the_page() {
    let rules = ExcludeSet::none();
    let mut store = Store::open_in_memory().unwrap();
    let child = r#"{"id":"child","name":"Monthly","folder":{},"parentReference":{"id":"folder"}}"#;
    let first = page(&[ROOT_ENTRY, FOLDER, FILE, child]);
    apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, NEXT_SEAL, Ok(&first)).unwrap();

    let cycle = r#"{"id":"folder","name":"Reports","folder":{},"parentReference":{"id":"child"}}"#;
    let below_file = r#"{"id":"folder","name":"Reports","folder":{},"parentReference":{"id":"file"}}"#;
    for invalid in [cycle, below_file] {
        let changes = partial_page(&[RENAME, invalid]);
        let result =
            apply_checkpointed_page(&mut store, &rules, BINDING, "root", Some(NEXT_SEAL), FINAL_SEAL, Ok(&changes));
        assert!(matches!(result, Err(Error::Blocked(Blocked::UnresolvedParents))));
        assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some(NEXT_SEAL));
        store
            .read(|ops| {
                assert_eq!(ops.get_item("file")?.unwrap().etag.as_deref(), Some("v1"));
                assert_eq!(ops.get_item("folder")?.unwrap().parent_id.as_deref(), Some("root"));
                assert_eq!(ops.durable_commits()?, 1);
                Ok(())
            })
            .unwrap();
    }

    // The second move breaks the temporary loop before the page is committed.
    let moved_child = r#"{"id":"child","name":"Monthly","folder":{},"parentReference":{"id":"root"}}"#;
    let valid = page(&[cycle, moved_child]);
    apply_checkpointed_page(&mut store, &rules, BINDING, "root", Some(NEXT_SEAL), FINAL_SEAL, Ok(&valid)).unwrap();
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some(FINAL_SEAL));
}

#[test]
fn resolving_an_earlier_orphan_cannot_commit_a_new_cycle() {
    let rules = ExcludeSet::none();
    let mut store = Store::open_in_memory().unwrap();
    let first = page(&[ROOT_ENTRY, FOLDER]);
    apply_checkpointed_page(&mut store, &rules, BINDING, "root", None, NEXT_SEAL, Ok(&first)).unwrap();
    let deferred = r#"{"id":"folder","name":"Reports","folder":{},"parentReference":{"id":"later"}}"#;
    apply_checkpointed_page(
        &mut store,
        &rules,
        BINDING,
        "root",
        Some(NEXT_SEAL),
        "[98,62]",
        Ok(&partial_page(&[deferred])),
    )
    .unwrap();
    let later = r#"{"id":"later","name":"Monthly","folder":{},"parentReference":{"id":"folder"}}"#;
    let result =
        apply_checkpointed_page(&mut store, &rules, BINDING, "root", Some("[98,62]"), FINAL_SEAL, Ok(&page(&[later])));
    assert!(matches!(result, Err(Error::Blocked(Blocked::UnresolvedParents))));
    assert_eq!(read_checkpoint(&mut store, BINDING, "root").unwrap().as_deref(), Some("[98,62]"));
    store
        .read(|ops| {
            assert!(ops.get_item("later")?.is_none());
            assert_eq!(ops.get_item("folder")?.unwrap().parent_id.as_deref(), Some("root"));
            assert_eq!(ops.orphan_missing_parents()?, ["later"]);
            assert_eq!(ops.durable_commits()?, 2);
            Ok(())
        })
        .unwrap();
}
