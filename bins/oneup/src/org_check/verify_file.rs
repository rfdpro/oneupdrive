//! Verify a selected organizational file without releasing any bytes to a caller.

use std::collections::HashSet;
use std::io::Write;

use anyhow::{Context, Result, anyhow, bail};
use oneup_app::org_profile::OrgProfileStore;
use oneup_graph::{Error, Graph};
use oneup_hash::QuickXorHash;
use oneup_remote::organization::{InventoryFile, inspect_file};
use serde_json::json;

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FOLDER_DEPTH: usize = 256;

pub(super) async fn run(
    graph: &Graph,
    profile: &OrgProfileStore,
    drive_id: &str,
    item_id: &str,
    folder_id: Option<&str>,
    output: &mut impl Write,
) -> Result<()> {
    let root_id = super::inventory_root(graph, drive_id).await?;
    let folder_id = folder_id.unwrap_or(&root_id);
    let binding = profile.inventory_binding(drive_id, &root_id)?;
    let mut inventory = profile.open_existing_inventory()?;
    let file = inspect_file(&mut inventory, &binding, &root_id, folder_id, item_id)?;
    // Authenticate the saved bookmark even though verification does not follow it.
    super::inventory::open_bookmark(&binding, &file.sealed_checkpoint)?;
    if file.size > MAX_FILE_BYTES {
        bail!("Choose a test file no larger than 64 MiB.");
    }

    verify_current(graph, drive_id, &root_id, folder_id, item_id, &file).await?;
    let mut hash = QuickXorHash::new();
    let bytes = graph.organizational_content(drive_id, item_id, file.size, &mut hash).await.map_err(content_error)?;
    if bytes != file.size || hash.len() != file.size || hash.finalize() != file.quickxor {
        bail!("The download did not match the saved file version.");
    }
    verify_current(graph, drive_id, &root_id, folder_id, item_id, &file).await?;
    writeln!(output, "{}", json!({"verified": true, "bytes": bytes}))?;
    Ok(())
}

async fn verify_current(
    graph: &Graph,
    drive_id: &str,
    root_id: &str,
    folder_id: &str,
    item_id: &str,
    expected: &InventoryFile,
) -> Result<()> {
    let item = graph.organizational_file(drive_id, item_id).await.map_err(super::safe_error)?;
    if item.parent_id() != Some(&expected.parent_id)
        || item.e_tag.as_deref() != Some(&expected.etag)
        || item.size.and_then(|size| u64::try_from(size).ok()) != Some(expected.size)
        || item.quick_xor_hash() != Some(expected.quickxor)
    {
        bail!("The file changed. Refresh the inventory and try again.");
    }

    // Moving an ancestor can change scope without changing the file's own eTag or parent ID.
    let mut parent = expected.parent_id.clone();
    let mut in_scope = false;
    let mut visited = HashSet::new();
    for _ in 0..MAX_FOLDER_DEPTH {
        in_scope |= parent == folder_id;
        if parent == root_id && in_scope {
            return Ok(());
        }
        if parent == root_id || !visited.insert(parent.clone()) {
            break;
        }
        let folder = graph.organizational_folder(drive_id, &parent).await.map_err(super::safe_error)?;
        parent = folder
            .parent_id()
            .filter(|id| !id.is_empty())
            .context("Graph did not identify the containing folder.")?
            .to_owned();
    }
    bail!("The file is outside the selected folder or its location could not be verified.");
}

fn content_error(error: Error) -> anyhow::Error {
    match error {
        Error::ResponseTooLarge => anyhow!("The file download exceeded the saved size."),
        Error::Status { status: 403, .. } => anyhow!("Access to the organizational file was denied."),
        other => super::safe_error(other),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use oneup_graph::Page;
    use oneup_remote::organization::{apply_checkpointed_page, read_checkpoint};
    use oneup_rules::ExcludeSet;
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const BODY: &str = "test file";

    #[derive(PartialEq, Eq)]
    enum Case {
        Stable,
        MovedBefore,
        MovedDuring,
        ChangedVersion,
        WrongBytes,
        Denied,
    }

    fn folder(id: &str, parent: &str) -> Value {
        json!({"id": id, "name": id, "folder": {}, "parentReference": {"id": parent, "driveId": "d"}})
    }

    async fn run_case(case: Case, drive_type: &str) -> Result<Vec<u8>> {
        let fixture = tempfile::tempdir().unwrap();
        let namespace = fixture.path().join("lab-namespace");
        let tenant = "11112222-3333-4444-aaaa-abcdef123456".parse().unwrap();
        let profile = OrgProfileStore::open(&namespace, "lab", &tenant, "user", "app", "scope", true).unwrap();
        let binding = profile.inventory_binding("d", "r").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1.0", listener.local_addr().unwrap());
        let link = format!("{base}/drives/d/root/delta?token=fixture-cursor");
        let sealed = super::super::inventory::seal_bookmark(&binding, &link).unwrap();
        let file = json!({
            "id": "f", "name": "file.txt", "eTag": "v1", "size": BODY.len(),
            "parentReference": {"id": "nested", "driveId": "d"},
            "file": {"hashes": {"quickXorHash": oneup_hash::quick_xor_hash_base64(BODY.as_bytes())}},
        });
        let root = json!({"id": "r", "name": "root", "folder": {}, "root": {}});
        let page: Page = serde_json::from_value(json!({
            "value": [root, folder("selected", "r"), folder("outside", "r"), folder("nested", "selected"), file],
            "@odata.deltaLink": link,
        }))
        .unwrap();
        {
            let mut inventory = profile.open_inventory().unwrap();
            apply_checkpointed_page(&mut inventory, &ExcludeSet::none(), &binding, "r", None, &sealed, Ok(&page))
                .unwrap();
        }

        let metadata = |route, value: Value| (route, "200 OK", String::new(), value.to_string());
        let mut replies = vec![
            metadata("/drives/d?", json!({"id": "d", "driveType": drive_type})),
            metadata("/drives/d/root?", root),
        ];
        let mut current = file.clone();
        if case == Case::ChangedVersion {
            current["eTag"] = json!("v2");
        }
        replies.push(metadata("/drives/d/items/f?", current));
        if case != Case::ChangedVersion {
            if case == Case::MovedBefore {
                replies.push(metadata("/drives/d/items/nested?", folder("nested", "outside")));
                replies.push(metadata("/drives/d/items/outside?", folder("outside", "r")));
            } else {
                replies.push(metadata("/drives/d/items/nested?", folder("nested", "selected")));
                replies.push(metadata("/drives/d/items/selected?", folder("selected", "r")));
                if case == Case::Denied {
                    replies.push((
                        "/drives/d/items/f/content",
                        "403 Forbidden",
                        String::new(),
                        "fixture-policy-details".into(),
                    ));
                } else {
                    replies.push((
                        "/drives/d/items/f/content",
                        "302 Found",
                        format!("Location: {base}/fixture-download?ticket=private-fixture\r\n"),
                        String::new(),
                    ));
                    let bytes = if case == Case::WrongBytes { "bad bytes" } else { BODY };
                    replies.push(("/fixture-download?", "200 OK", String::new(), bytes.into()));
                }
            }
        }
        if matches!(case, Case::Stable | Case::MovedDuring) {
            replies.push(metadata("/drives/d/items/f?", file));
            if case == Case::MovedDuring {
                replies.push(metadata("/drives/d/items/nested?", folder("nested", "outside")));
                replies.push(metadata("/drives/d/items/outside?", folder("outside", "r")));
            } else {
                replies.push(metadata("/drives/d/items/nested?", folder("nested", "selected")));
                replies.push(metadata("/drives/d/items/selected?", folder("selected", "r")));
            }
        }
        let server = tokio::spawn(async move {
            for (route, status, headers, body) in replies {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with(&format!("GET /v1.0{route}")), "unexpected fixture request");
                let mut has_auth = false;
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    has_auth |= line.to_ascii_lowercase().starts_with("authorization:");
                }
                assert_eq!(has_auth, route != "/fixture-download?");
                let response = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });
        let graph = Graph::for_tests(&base, 1).await;
        let mut output = Vec::new();
        let result = run(&graph, &profile, "d", "f", Some("selected"), &mut output).await;
        server.await.unwrap();
        let mut inventory = profile.open_existing_inventory().unwrap();
        assert_eq!(read_checkpoint(&mut inventory, &binding, "r").unwrap(), Some(sealed));
        if result.is_err() {
            assert!(output.is_empty());
        }
        result.map(|()| output)
    }

    async fn checked_case(case: Case, drive_type: &str) -> Result<Vec<u8>> {
        tokio::time::timeout(std::time::Duration::from_secs(12), run_case(case, drive_type)).await.unwrap()
    }

    #[tokio::test]
    async fn accepts_the_saved_file_in_business_and_sharepoint() {
        for drive_type in ["business", "documentLibrary"] {
            let output = checked_case(Case::Stable, drive_type).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&output).unwrap(),
                json!({"verified": true, "bytes": BODY.len()})
            );
        }
    }

    #[tokio::test]
    async fn ancestor_moves_hold_the_result_even_when_file_metadata_stays_the_same() {
        for case in [Case::MovedBefore, Case::MovedDuring] {
            let error = checked_case(case, "documentLibrary").await.unwrap_err();
            assert!(error.to_string().contains("outside the selected folder"));
        }
    }

    #[tokio::test]
    async fn refuses_a_stale_version_wrong_bytes_or_policy_denial() {
        for (case, reason) in
            [(Case::ChangedVersion, "file changed"), (Case::WrongBytes, "did not match"), (Case::Denied, "denied")]
        {
            let error = checked_case(case, "business").await.unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            assert!(!error.contains("fixture-policy-details"));
        }
    }
}
