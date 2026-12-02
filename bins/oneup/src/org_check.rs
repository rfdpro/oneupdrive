//! Read-only qualification of organizational Graph access for a lab account.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use oneup_app::org_profile::OrgProfileStore;
use oneup_app::org_read::{inventory_root, require_drive, safe_error, shared_token_store};
use oneup_graph::auth::{AuthAuthority, EphemeralTokenStore, OrganizationalUserId, TenantId};
use oneup_graph::client::OrganizationalOfficeItem;
use oneup_graph::model::{CollectionPage, DriveKind};
use oneup_graph::{Aimd, Auth, Graph, TokenStore};
use serde_json::{Value, json};

mod inventory;
mod verify_file;
mod write_check;

#[derive(clap::Args)]
pub struct Args {
    /// Directory (tenant) ID of the test organization
    #[arg(long)]
    tenant: TenantId,
    /// Object ID of the dedicated test user in this tenant
    #[arg(long)]
    user: Option<OrganizationalUserId>,
    /// Isolated lab credential profile to resume
    #[arg(long, requires = "user", value_parser = profile_name)]
    profile: Option<String>,
    /// Sign in to create or renew this lab profile
    #[arg(long, requires = "profile", conflicts_with = "forget")]
    sign_in: bool,
    /// Clear this lab profile's credentials for the selected check
    #[arg(long, requires = "profile")]
    forget: bool,
    /// Maximum pages to read for this check
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=10))]
    pages: u8,
    #[command(subcommand)]
    check: Check,
}

#[derive(clap::Subcommand)]
enum Check {
    /// Identify the signed-in user's work or school OneDrive
    Drive,
    /// Search SharePoint sites
    Sites { query: String },
    /// List document libraries for a SharePoint site
    Libraries {
        #[arg(long, required_unless_present = "site_id", conflicts_with = "site_id")]
        site_url: Option<String>,
        #[arg(long)]
        site_id: Option<String>,
    },
    /// List folder entries by drive and folder ID
    Folder {
        drive_id: String,
        #[arg(long)]
        folder_id: Option<String>,
    },
    /// Check an initial drive-root inventory in memory
    Delta { drive_id: String },
    /// Save and resume a read-only drive inventory in a named lab profile
    Inventory { drive_id: String },
    /// Verify a file from a completed lab inventory without saving its contents
    VerifyFile {
        drive_id: String,
        item_id: String,
        /// Limit verification to this folder and its descendants
        #[arg(long)]
        folder_id: Option<String>,
    },
    /// Check or open an Office file in the cloud
    Office {
        drive_id: String,
        item_id: String,
        /// Open the verified document in Office or the browser
        #[arg(long, value_enum)]
        open_in: Option<OfficeLaunch>,
    },
    /// Test the sync engine's writes on synthetic content in a dedicated lab
    #[command(name = "write-check")]
    Writes(write_check::Args),
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum OfficeLaunch {
    Desktop,
    Browser,
}

impl OfficeLaunch {
    fn address(self, item: &OrganizationalOfficeItem, handler: &str) -> Result<String> {
        match self {
            Self::Desktop => {
                let url = item.web_dav_url().context("No verified desktop Office address is available.")?;
                Ok(format!("{handler}:ofe|u|{url}"))
            }
            Self::Browser => Ok(item.web_url().context("No verified browser address is available.")?.to_string()),
        }
    }
}

impl Check {
    fn scope(&self) -> &'static str {
        match self {
            Self::Writes(_) => "Files.ReadWrite.All Sites.ReadWrite.All offline_access",
            Self::Drive => oneup_graph::auth::READ_ONLY_SCOPE,
            Self::Sites { .. } | Self::Libraries { .. } => "Sites.Read.All offline_access",
            Self::Folder { .. }
            | Self::Delta { .. }
            | Self::Inventory { .. }
            | Self::VerifyFile { .. }
            | Self::Office { .. } => "Files.Read.All offline_access",
        }
    }
}

pub async fn run(client_id: Option<&str>, args: &Args) -> Result<()> {
    if matches!(args.check, Check::Office { open_in: Some(_), .. }) && (args.user.is_none() || args.forget) {
        bail!("Opening an Office file requires --user and cannot be combined with --forget.");
    }
    if matches!(&args.check, Check::Writes(check) if check.run && (args.sign_in || args.forget)) {
        bail!("Sign in to the lab profile in a separate command before running write checks.");
    }
    if args.profile.is_none() {
        match args.check {
            Check::Inventory { .. } => bail!("inventory requires --profile and --user"),
            Check::VerifyFile { .. } => bail!("verify-file requires --profile and --user"),
            Check::Writes(_) => bail!("write-check requires --profile and --user"),
            _ => {}
        }
    }
    let client_id = client_id
        .filter(|id| !id.trim().is_empty())
        .context("set ONEUP_CLIENT_ID or pass --client-id for the test app registration")?
        .to_ascii_lowercase();
    let mut scope = args.check.scope().to_owned();
    if args.user.is_some() {
        scope.push_str(" User.Read");
    }
    let profile = match &args.profile {
        Some(profile) => {
            let user = args.user.as_ref().context("pass --user for this lab profile")?;
            let namespace = oneup_sys::known::local_app_data()?.join("OneUpDriveOrgQualification");
            Some(Arc::new(OrgProfileStore::open(
                &namespace,
                profile,
                &args.tenant,
                &user.to_string(),
                &client_id,
                &scope,
                args.sign_in,
            )?))
        }
        None => None,
    };
    let store: Box<dyn TokenStore> = match &profile {
        Some(profile) => shared_token_store(profile),
        None => Box::new(EphemeralTokenStore::default()),
    };
    if args.forget {
        store.clear().context("Clearing the lab profile")?;
        println!("Profile credentials cleared.");
        return Ok(());
    }
    let http = oneup_app::setup::http()?;
    let pilot_account =
        args.profile.as_ref().zip(args.user.as_ref()).map(|(profile, user)| oneup_app::org_pilot::Account {
            client: client_id.clone(),
            tenant: args.tenant.to_string(),
            user: user.to_string(),
            profile: profile.clone(),
        });
    let auth = match &args.user {
        Some(user) => Auth::new_for_organizational_user(client_id, &scope, store, args.tenant.clone(), user.clone()),
        None => Auth::new_with_authority(client_id, &scope, store, AuthAuthority::Tenant(args.tenant.clone())),
    }?;
    if args.profile.is_none() || args.sign_in {
        sign_in(&auth).await?;
    }
    let graph = Graph::new(http, Arc::new(auth), Aimd::new(1, 1));
    if let Check::Writes(check) = &args.check {
        return write_check::run(graph, check, pilot_account).await;
    }
    let mut output = std::io::stdout().lock();
    match &args.check {
        Check::Inventory { drive_id } => {
            let profile = profile.as_deref().context("pass --profile for this inventory")?;
            inventory::run(&graph, profile, drive_id, args.pages, &mut output).await
        }
        Check::VerifyFile { drive_id, item_id, folder_id } => {
            let profile = profile.as_deref().context("pass --profile for file verification")?;
            verify_file::run(&graph, profile, drive_id, item_id, folder_id.as_deref(), &mut output).await
        }
        other => check(&graph, other, args.pages, &mut output).await,
    }
}

fn profile_name(value: &str) -> Result<String, &'static str> {
    if value.is_empty() || value.len() > 40 || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("use 1 to 40 letters, digits, or hyphens for the lab profile name");
    }
    Ok(value.to_ascii_lowercase())
}

async fn sign_in(auth: &Auth) -> Result<()> {
    eprintln!("In the browser, sign in with the dedicated work or school test account.");
    let (failed_to_open, failed) = tokio::sync::oneshot::channel();
    let launch = |url: &str| {
        if let Err(e) = std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", url]).spawn() {
            let _ = failed_to_open.send(e);
        }
    };
    tokio::select! {
        signed_in = auth.sign_in_with_browser(true, launch) => signed_in.map_err(safe_error)?,
        Ok(e) = failed => return Err(e).context("opening the browser"),
    }
    Ok(())
}

async fn check(graph: &Graph, check: &Check, pages: u8, output: &mut impl std::io::Write) -> Result<()> {
    match check {
        Check::Drive => {
            let found = write_pages(
                pages,
                output,
                async |next| {
                    let mut page = graph.organizational_drives_page(next).await?;
                    page.value.retain(|drive| drive.kind() == DriveKind::Business);
                    Ok(page)
                },
                |drive| json!({"id": drive.id, "name": drive.name, "type": "business"}),
            )
            .await?;
            if found == 0 {
                bail!("no work or school OneDrive was listed in the pages checked");
            }
        }
        Check::Sites { query } => {
            write_pages(
                pages,
                output,
                async |next| graph.search_sites_page(query, next).await,
                |site| json!({"id": site.id, "name": site.display_name.or(site.name)}),
            )
            .await?;
        }
        Check::Libraries { site_url, site_id } => {
            let id = match (site_url, site_id) {
                (Some(url), None) => graph.site_by_url(url).await.map_err(safe_error)?.id,
                (None, Some(id)) => id.clone(),
                _ => bail!("choose a site URL or site ID"),
            };
            write_pages(
                pages,
                output,
                async |next| graph.site_drives_page(&id, next).await,
                |drive| json!({"id": drive.id, "name": drive.name, "type": drive.drive_type}),
            )
            .await?;
        }
        Check::Folder { drive_id, folder_id } => {
            require_drive(graph, drive_id).await?;
            let folder_id = match folder_id {
                Some(id) => id.clone(),
                None => graph.drive_root(drive_id).await.map_err(safe_error)?.id,
            };
            write_pages(
                pages,
                output,
                async |next| graph.drive_children_page(drive_id, &folder_id, next).await,
                |item| json!({"id": item.id, "name": item.name, "folder": item.folder.is_some()}),
            )
            .await?;
        }
        Check::Delta { drive_id } => {
            let root_id = inventory_root(graph, drive_id).await?;
            let mut inventory = oneup_store::Store::open_in_memory()?;
            let rules = oneup_rules::ExcludeSet::none();
            let mut next = None;
            for _ in 0..pages {
                let page = graph.drive_root_delta_page(drive_id, next.as_deref()).await.map_err(delta_error)?;
                let mut tally =
                    oneup_remote::organization::apply_delta_page(&mut inventory, &rules, &root_id, Ok(&page))?;
                if page.next_link.is_none() {
                    let (root_present, orphans) = inventory.write(|ops| {
                        oneup_remote::ingest::resolve_local_orphans(ops, &rules, &mut tally)?;
                        Ok((ops.remote_root()?.is_some(), ops.stats()?.orphans))
                    })?;
                    if !root_present || orphans != 0 {
                        bail!("the completed inventory is missing its root or parent folders");
                    }
                }
                writeln!(
                    output,
                    "{}",
                    json!({
                        "entries": page.value.len(),
                        "stored": tally.stored,
                        "deferred": tally.orphaned,
                        "more": page.next_link.is_some(),
                        "has_bookmark": page.delta_link.is_some(),
                    })
                )?;
                next = page.next_link;
                if next.is_none() {
                    break;
                }
            }
        }
        Check::Inventory { .. } | Check::VerifyFile { .. } | Check::Writes(_) => {
            bail!("this check requires a named lab profile")
        }
        Check::Office { drive_id, item_id, open_in } => {
            let item = graph.organizational_office_item(drive_id, item_id).await.map_err(safe_error)?;
            let handler =
                oneup_app::item::office_scheme(item.name()).context("choose a Word, Excel or PowerPoint file")?;
            if let Some(destination) = open_in {
                let address = destination.address(&item, handler)?;
                oneup_sys::assoc::open(&address).context("Opening the Office file")?;
            }
            writeln!(
                output,
                "{}",
                json!({
                    "handler": handler,
                    "has_webdav_address": item.web_dav_url().is_some(),
                    "has_browser_address": item.web_url().is_some(),
                })
            )?;
        }
    }
    Ok(())
}

fn delta_error(error: oneup_graph::Error) -> anyhow::Error {
    match error {
        oneup_graph::Error::Invalid(_) => safe_error(error),
        other => oneup_remote::organization::Blocked::from(other).into(),
    }
}

async fn write_pages<T>(
    pages: u8,
    output: &mut impl std::io::Write,
    mut get: impl AsyncFnMut(Option<&str>) -> oneup_graph::Result<CollectionPage<T>>,
    row: impl Fn(T) -> Value,
) -> Result<usize> {
    let mut next = None;
    let mut found = 0;
    for _ in 0..pages {
        let page = get(next.as_deref()).await.map_err(safe_error)?;
        next = page.next_link;
        let items: Vec<_> = page.value.into_iter().map(&row).collect();
        found += items.len();
        writeln!(output, "{}", json!({"items": items, "more": next.is_some()}))?;
        if next.is_none() {
            break;
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn profile_arguments_require_an_expected_user_and_a_single_name() {
        let parse = |extra: &[&str]| {
            crate::Cli::try_parse_from(
                ["oneup", "org-check", "--tenant", "11112222-3333-4444-aaaa-abcdef123456"]
                    .into_iter()
                    .chain(extra.iter().copied())
                    .chain(["drive"]),
            )
        };
        let user = "aabbccdd-1234-5678-9abc-123456789abc";
        let cli = parse(&["--user", user, "--profile", "Test-Work", "--sign-in"]).unwrap();
        let crate::Cmd::OrgCheck(args) = cli.cmd else { panic!("expected org-check") };
        assert_eq!(args.profile.as_deref(), Some("test-work"));
        assert!(args.sign_in);
        assert!(parse(&["--user", user, "--profile", "test-work", "--forget"]).is_ok());
        assert!(parse(&["--user", user, "--profile", "test-work"]).is_ok());
        assert!(parse(&["--profile", "test-work"]).is_err());
        assert!(parse(&["--user", user, "--profile", "../OneUpDrive"]).is_err());
        assert!(parse(&["--sign-in"]).is_err());
        assert!(parse(&["--user", user, "--profile", "test-work", "--sign-in", "--forget"]).is_err());
    }

    async fn delta_case(items: Vec<Value>) -> (Result<()>, Vec<u8>) {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1.0", server.local_addr().unwrap());
        let bookmark = format!("{base}/drives/d/root/delta?token=bookmark-kept-out-of-output");
        let handle = tokio::spawn(async move {
            for (prefix, body) in [
                ("GET /v1.0/drives/d?", json!({"id": "d", "driveType": "business"})),
                ("GET /v1.0/drives/d/root?", json!({"id": "r", "name": "root", "folder": {}, "root": {}})),
                (
                    "GET /v1.0/drives/d/root/delta?",
                    json!({
                        "value": items,
                        "@odata.deltaLink": bookmark,
                    }),
                ),
            ] {
                let (socket, _) = server.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with(prefix), "{line}");
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let body = body.to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                stream.get_mut().write_all(head.as_bytes()).await.unwrap();
                stream.get_mut().write_all(body.as_bytes()).await.unwrap();
            }
        });
        let graph = Graph::for_tests(&base, 1).await;
        let mut output = Vec::new();
        let result = check(&graph, &Check::Delta { drive_id: "d".into() }, 1, &mut output).await;
        handle.await.unwrap();
        (result, output)
    }

    #[tokio::test]
    async fn delta_probe_reports_inventory_without_exposing_the_bookmark() {
        let item = json!({"id": "r", "name": "root", "folder": {}, "root": {}});
        let (result, output) =
            tokio::time::timeout(std::time::Duration::from_secs(5), delta_case(vec![item])).await.unwrap();
        result.unwrap();
        let report: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(report, json!({"entries": 1, "stored": 1, "deferred": 0, "more": false, "has_bookmark": true}));
    }

    #[tokio::test]
    async fn delta_probe_holds_a_removal_without_reporting_success() {
        let item = json!({"id": "old", "deleted": {}});
        let (result, output) =
            tokio::time::timeout(std::time::Duration::from_secs(5), delta_case(vec![item])).await.unwrap();
        assert!(result.unwrap_err().to_string().contains("could not be verified"));
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn delta_probe_reconciles_out_of_order_parents_and_refuses_missing_parents() {
        let root = json!({"id": "r", "name": "root", "folder": {}, "root": {}});
        let folder =
            |parent| json!({"id": "child", "name": "Test folder", "folder": {}, "parentReference": {"id": parent}});
        let (result, output) =
            tokio::time::timeout(std::time::Duration::from_secs(5), delta_case(vec![folder("r"), root.clone()]))
                .await
                .unwrap();
        result.unwrap();
        let report: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(report["stored"], 2);
        assert_eq!(report["deferred"], 0);

        let (result, output) =
            tokio::time::timeout(std::time::Duration::from_secs(5), delta_case(vec![folder("absent"), root]))
                .await
                .unwrap();
        assert!(result.unwrap_err().to_string().contains("missing its root or parent folders"));
        assert!(output.is_empty());
    }
}
