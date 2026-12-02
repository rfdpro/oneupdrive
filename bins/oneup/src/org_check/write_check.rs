//! Runs the Personal engine's cloud contract checks on a dedicated organizational target.

use std::sync::Arc;

use anyhow::{Result, ensure};
use oneup_app::org_read::{inventory_root, safe_error};
use oneup_graph::{DriveKind, Graph};
use serde_json::json;

use crate::cloud_check::{Scenario, run_in};

#[derive(clap::Args)]
pub(super) struct Args {
    /// ID of the dedicated test drive or library
    #[arg(long)]
    drive_id: Option<String>,
    /// List test document libraries at this SharePoint site URL
    #[arg(long, conflicts_with = "drive_id")]
    site_url: Option<String>,
    /// Find the SharePoint test site by name
    #[arg(long, conflicts_with_all = ["drive_id", "site_url"])]
    site_query: Option<String>,
    /// Put the synthetic fixture in this dedicated test folder
    #[arg(long, requires = "run")]
    folder_id: Option<String>,
    /// Create and remove synthetic fixtures on the named test drive
    #[arg(long, requires = "drive_id")]
    pub(super) run: bool,
    /// Test a competing edit just before the final fragment of a replacement upload
    #[arg(long, requires = "run")]
    replacement_race: bool,
    /// Qualify change tracking on the drive and on a synthetic folder
    #[arg(long, requires = "run", conflicts_with = "replacement_race")]
    delta_contract: bool,
}

pub(super) async fn run(graph: Graph, args: &Args) -> Result<()> {
    if let Some(drive) = &args.drive_id {
        let root = inventory_root(&graph, drive).await?;
        let folder = match &args.folder_id {
            Some(folder) if folder != &root => {
                graph.organizational_folder(drive, folder).await.map_err(safe_error)?;
                folder
            }
            _ => &root,
        };
        if args.run {
            let scenario = if args.replacement_race {
                Scenario::ReplacementRace
            } else if args.delta_contract {
                Scenario::DeltaContract(drive.clone())
            } else {
                Scenario::Standard
            };
            // A dedicated user's own drive can have default folders. Scope
            // that case to a generated, create-only child of its verified root.
            if args.folder_id.is_none() {
                let own = graph.drive().await.map_err(safe_error)?;
                if own.kind() == DriveKind::Business && own.id == *drive {
                    return run_in(Arc::new(graph.scoped(Some(drive), folder)), folder, scenario).await;
                }
            }
            let target = graph.drive_children_page(drive, folder, None).await.map_err(safe_error)?;
            ensure!(target.value.is_empty() && target.next_link.is_none(), "Choose an empty lab folder or drive.");
            let graph = Arc::new(graph.scoped(Some(drive), folder));
            let check = run_in(Arc::clone(&graph), folder, scenario).await;
            let ending = graph.drive_children_page(drive, folder, None).await.map_err(safe_error);
            let empty = ending.as_ref().is_ok_and(|page| page.value.is_empty() && page.next_link.is_none());
            if !empty {
                anyhow::bail!(
                    "The lab folder could not be verified empty after cleanup. Write check finished with {check:?}"
                );
            }
            println!("Lab folder verified empty.");
            return check;
        }
        println!("Test drive verified.");
        return Ok(());
    }

    if let Some(query) = &args.site_query {
        let page = graph.search_sites_page(query, None).await.map_err(safe_error)?;
        let items: Vec<_> =
            page.value.iter().map(|site| json!({"name": site.display_name, "url": site.web_url})).collect();
        println!("{}", json!({"items": items, "more": page.next_link.is_some()}));
        return Ok(());
    }

    let (page, primary) = match &args.site_url {
        Some(url) => {
            let site = graph.site_by_url(url).await.map_err(safe_error)?;
            (graph.site_drives_page(&site.id, None).await.map_err(safe_error)?, None)
        }
        None => {
            let drive = graph.drive().await.map_err(safe_error)?;
            ensure!(
                drive.kind() == DriveKind::Business && !drive.id.is_empty(),
                "The lab user's OneDrive is unavailable."
            );
            (graph.organizational_drives_page(None).await.map_err(safe_error)?, Some(drive.id))
        }
    };
    let items: Vec<_> = page
        .value
        .iter()
        .filter(|drive| matches!(drive.kind(), DriveKind::Business | DriveKind::DocumentLibrary))
        .map(|drive| json!({"id": drive.id, "name": drive.name, "type": drive.drive_type}))
        .collect();
    println!("{}", json!({"items": items, "primary": primary, "more": page.next_link.is_some()}));
    Ok(())
}
