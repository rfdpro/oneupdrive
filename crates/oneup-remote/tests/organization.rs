//! Synthetic Graph responses and an in-memory inventory. No service calls.

#![allow(clippy::unwrap_used)]

use oneup_graph::{DriveItem, Page};
use oneup_remote::ingest::{Tally, resolve_local_orphans};
use oneup_remote::organization::{Blocked, Error, apply_delta_page};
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
