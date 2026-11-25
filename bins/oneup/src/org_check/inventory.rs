//! Restartable, read-only metadata collection for a bound lab profile.

use std::io::Write;

use anyhow::{Context, Result, bail};
use oneup_app::org_profile::OrgProfileStore;
use oneup_graph::Graph;
use oneup_remote::organization::{apply_checkpointed_page, read_checkpoint};
use oneup_rules::ExcludeSet;
use oneup_store::Store;
use serde_json::json;
use zeroize::Zeroizing;

const MAX_BOOKMARK_BYTES: usize = 64 * 1024;
const MAX_SEALED_BYTES: usize = MAX_BOOKMARK_BYTES + 4096;

pub(super) async fn run(
    graph: &Graph,
    profile: &OrgProfileStore,
    drive_id: &str,
    pages: u8,
    output: &mut impl Write,
) -> Result<()> {
    let root_id = super::inventory_root(graph, drive_id).await?;
    let binding = profile.inventory_binding(drive_id, &root_id)?;
    let mut inventory = profile.open_inventory()?;
    advance(graph, &mut inventory, drive_id, &root_id, &binding, pages, output).await
}

async fn advance(
    graph: &Graph,
    inventory: &mut Store,
    drive_id: &str,
    root_id: &str,
    binding: &str,
    pages: u8,
    output: &mut impl Write,
) -> Result<()> {
    let rules = ExcludeSet::none();
    let mut checkpoint = read_checkpoint(inventory, binding, root_id)?;
    let mut link = checkpoint.as_deref().map(|sealed| open_bookmark(binding, sealed)).transpose()?;
    let resumed = link.is_some();
    for _ in 0..pages {
        let page = graph.drive_root_delta_page(drive_id, link.as_deref()).await.map_err(super::delta_error)?;
        if page.next_link.is_some() && page.next_link == link {
            bail!("the change feed repeated its continuation");
        }
        let next_link = match (&page.next_link, &page.delta_link) {
            (Some(link), None) | (None, Some(link)) => link,
            _ => bail!("the change feed did not return one bookmark"),
        };
        let sealed = seal_bookmark(binding, next_link)?;
        let tally =
            apply_checkpointed_page(inventory, &rules, binding, root_id, checkpoint.as_deref(), &sealed, Ok(&page))?;
        writeln!(
            output,
            "{}",
            json!({
                "entries": page.value.len(),
                "stored": tally.stored,
                "deferred": tally.orphaned,
                "resumed": resumed,
                "more": page.next_link.is_some(),
                "checkpoint_saved": true,
            })
        )?;
        if page.next_link.is_none() {
            break;
        }
        checkpoint = Some(sealed);
        link = page.next_link;
    }
    Ok(())
}

pub(super) fn seal_bookmark(binding: &str, link: &str) -> Result<String> {
    let size = binding.len().saturating_add(link.len()).saturating_add(1);
    if binding.contains('\n') || link.is_empty() || size > MAX_BOOKMARK_BYTES {
        bail!("invalid inventory bookmark");
    }
    let mut plain = Zeroizing::new(Vec::with_capacity(size));
    plain.extend_from_slice(binding.as_bytes());
    plain.push(b'\n');
    plain.extend_from_slice(link.as_bytes());
    let sealed = oneup_sys::dpapi::protect(&plain).context("encrypting the inventory bookmark")?;
    if sealed.len() > MAX_SEALED_BYTES {
        bail!("the encrypted inventory bookmark exceeds the size limit");
    }
    Ok(serde_json::to_string(&sealed)?)
}

pub(super) fn open_bookmark(binding: &str, sealed: &str) -> Result<String> {
    let invalid = || anyhow::anyhow!("invalid stored inventory bookmark");
    if sealed.len() > MAX_SEALED_BYTES * 4 + 2 {
        return Err(invalid());
    }
    let sealed: Vec<u8> = serde_json::from_str(sealed).map_err(|_| invalid())?;
    if sealed.len() > MAX_SEALED_BYTES {
        return Err(invalid());
    }
    let plain = oneup_sys::dpapi::unprotect(&sealed).map_err(|_| invalid())?;
    if plain.len() > MAX_BOOKMARK_BYTES {
        return Err(invalid());
    }
    let link = plain.strip_prefix(binding.as_bytes()).and_then(|rest| rest.strip_prefix(b"\n")).ok_or_else(invalid)?;
    let link = std::str::from_utf8(link).map_err(|_| invalid())?;
    if link.is_empty() {
        return Err(invalid());
    }
    Ok(link.to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn a_bookmark_is_sealed_to_the_account_and_drive() {
        let link = "https://graph.microsoft.com/v1.0/drives/d/root/delta?token=fixture-secret";
        let sealed = seal_bookmark("a-d", link).unwrap();
        assert!(!sealed.contains("fixture-secret"));
        assert_eq!(open_bookmark("a-d", &sealed).unwrap(), link);
        assert!(open_bookmark("other-d", &sealed).is_err());
        assert!(open_bookmark("a-d", r#"[1,2,3]"#).is_err());
    }

    #[tokio::test]
    async fn inventory_reopens_at_a_saved_page_then_preserves_a_rejected_round() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let fixture = tempfile::tempdir().unwrap();
            let namespace = fixture.path().join("lab-namespace");
            let tenant = "11112222-3333-4444-aaaa-abcdef123456".parse().unwrap();
            let open_profile =
                || OrgProfileStore::open(&namespace, "lab", &tenant, "user", "app", "scope", true).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/v1.0", listener.local_addr().unwrap());
            let delta = format!("{base}/drives/d/root/delta");
            let second = format!("{delta}?offset=fixture-page");
            let settled = format!("{delta}?cursor=fixture-bookmark");
            let server = tokio::spawn(async move {
                for (query, status, body) in [
                    (
                        "$top=",
                        "200 OK",
                        json!({
                            "value": [{"id":"r","name":"root","folder":{},"root":{}}],
                            "@odata.nextLink": second,
                        }),
                    ),
                    ("offset=fixture-page", "200 OK", json!({"value": [], "@odata.nextLink": second})),
                    (
                        "offset=fixture-page",
                        "200 OK",
                        json!({
                            "value": [{"id":"f","name":"folder","folder":{},"parentReference":{"id":"r"}}],
                            "@odata.deltaLink": settled,
                        }),
                    ),
                    ("cursor=fixture-bookmark", "410 Gone", json!({"error": "fixture-private-details"})),
                ] {
                    for (route, status, body) in [
                        ("/drives/d?$select=", "200 OK", json!({"id": "d", "driveType": "documentLibrary"})),
                        ("/drives/d/root?$select=", "200 OK", json!({"id": "r", "folder": {}, "root": {}})),
                        (&format!("/drives/d/root/delta?{query}"), status, body),
                    ] {
                        let (stream, _) = listener.accept().await.unwrap();
                        let mut stream = BufReader::new(stream);
                        let mut line = String::new();
                        stream.read_line(&mut line).await.unwrap();
                        assert!(line.starts_with(&format!("GET /v1.0{route}")));
                        loop {
                            line.clear();
                            if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                                break;
                            }
                        }
                        let body = body.to_string();
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        stream.get_mut().write_all(response.as_bytes()).await.unwrap();
                    }
                }
            });
            let graph = Graph::for_tests(&base, 1).await;
            let mut output = Vec::new();
            {
                let profile = open_profile();
                run(&graph, &profile, "d", 1, &mut output).await.unwrap();
                let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(report["more"], true);
                assert_eq!(report["resumed"], false);
            }
            let profile = open_profile();
            let binding = profile.inventory_binding("d", "r").unwrap();
            output.clear();
            let error = run(&graph, &profile, "d", 1, &mut output).await.unwrap_err();
            assert!(error.to_string().contains("repeated its continuation"));
            assert!(output.is_empty());
            run(&graph, &profile, "d", 1, &mut output).await.unwrap();
            let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(report["more"], false);
            assert_eq!(report["resumed"], true);
            let mut store = profile.open_inventory().unwrap();
            let committed = read_checkpoint(&mut store, &binding, "r").unwrap().unwrap();
            assert!(!committed.contains("fixture-bookmark"));
            assert!(store.read(|ops| ops.get_item("f")).unwrap().is_some());
            drop(store);
            output.clear();
            let error = run(&graph, &profile, "d", 1, &mut output).await.unwrap_err();
            assert!(error.to_string().contains("expired"));
            assert!(!error.to_string().contains("fixture-private-details"));
            assert!(output.is_empty());
            let mut store = profile.open_inventory().unwrap();
            assert_eq!(read_checkpoint(&mut store, &binding, "r").unwrap(), Some(committed));
            assert!(store.read(|ops| ops.get_item("f")).unwrap().is_some());
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
}
