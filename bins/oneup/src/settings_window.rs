//! `oneup-settings`: OneUpDrive's settings window, opened from the
//! tray icon's menu. A page (`settings_ui.html`, built into the program) in
//! a WebView2 window (`oneup_sys::webview`); the page asks, this program
//! answers: settings through `oneup_app::settingsapi` (the same checks as
//! the command line), the agent through its control pipe, vaults through
//! `oneup_app::vaultpair`, and the first-run setup by running `oneup` (the
//! same command a person would type). It follows the agent with the pipe's
//! `watch` call, so it never polls. One window per data folder; it uses
//! memory only while open.
pub(crate) use win::run;

#[path = "settings_peer.rs"]
mod settings_peer;

mod win {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use anyhow::{Context, Result, bail};
    use clap::Parser;
    use oneup_app::{settingsapi, vaultpair};
    use oneup_ipc::{Answer, Call, Direction};
    use oneup_sys::webview::{self, Poster};
    use serde_json::{Value, json};

    const PAGE: &str = include_str!("settings_ui.html");
    /// The page's `--shell` colour in each theme: the window shows it while
    /// WebView2 starts, so the page appears on its own background.
    const SHELL_LIGHT: [u8; 3] = [0xe9, 0xed, 0xf5];
    const SHELL_DARK: [u8; 3] = [0x0f, 0x12, 0x1a];

    #[derive(Parser)]
    #[command(name = "oneup-settings", version, about = "OneUpDrive settings")]
    struct Args {
        /// The data folder whose settings to show
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Open on this page (files, find, apps, activity, unsynced,
        /// excluded, stops, shared, general, accounts, office, safety,
        /// network, about)
        #[arg(long, default_value = "")]
        page: String,
        /// For the "item" page: the file or folder to show
        #[arg(long)]
        item: Option<PathBuf>,
    }

    pub fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<()> {
        oneup_app::setup::tls();
        let args = Args::parse_from(args);
        let dir = match args.data_dir {
            Some(d) => d,
            None => oneup_app::test_account::default_dir()?,
        };
        let name = oneup_app::tray::instance_name(&dir).replace("-tray-", "-settings-");
        let start: String = args.page.chars().filter(char::is_ascii_lowercase).collect();
        let item = args.item.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(_instance) = oneup_sys::tray::single_instance(&name)? else {
            webview::focus_existing(&start, &item);
            return Ok(());
        };
        let _ = oneup_app::search::drives::wake(&dir);
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().context("runtime")?,
        );
        let dark = oneup_sys::user_registry::get_dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        )
        .ok()
        .flatten()
        .is_some_and(|v| v == 0);
        let webdata = dir.join("settings-window");
        let page = PAGE
            .replace("{{START_PAGE}}", &start)
            // A JSON string inside the page's script; `<` escaped so it can't end it.
            .replace("\"{{START_ITEM}}\"", &Value::from(item).to_string().replace('<', "\\u003c"))
            // The language's translations and the regional format (`oneup_app::l10n`).
            .replace("\"{{L10N}}\"", &oneup_app::l10n::current().page_json());
        let opts = webview::Options {
            title: "OneUpDrive",
            width: 1140,
            height: 760,
            data_dir: &webdata,
            html: &page,
            dark,
            background: if dark { SHELL_DARK } else { SHELL_LIGHT },
        };
        let mut watching = false;
        let d = dir.clone();
        let peer = Arc::new(super::settings_peer::Peer::new(&dir));
        webview::run(&opts, move |text, poster| {
            if !watching {
                watching = true;
                rt.spawn(watch(d.clone(), poster.clone()));
            }
            let Ok(msg) = serde_json::from_str::<Value>(&text) else { return };
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let op = msg.get("op").and_then(Value::as_str).unwrap_or_default().to_string();
            let args = msg.get("args").cloned().unwrap_or(Value::Null);
            let (d, poster) = (d.clone(), poster.clone());
            let peer = peer.clone();
            rt.spawn(async move {
                if op.starts_with("peer_") {
                    let reply = match peer.handle(&op, &args, &poster).await {
                        Ok(value) => json!({"id": id, "ok": value}),
                        Err(error) => json!({"id": id, "error": error.to_string()}),
                    };
                    poster.post(reply.to_string());
                    return;
                }
                // A request about one root of the Files page (a folder pair
                // or vault) works on that root's own data folder: `handle`
                // gets it as `dir`, and must not look `root` up again (a
                // pair's data folder has no pairs of its own).
                let target = match args.get("root").and_then(Value::as_str) {
                    Some(root) => root_dir(&d, root),
                    None => Ok(d.clone()),
                };
                let result = match target {
                    Ok(t) => handle(&t, &op, &args, &poster).await,
                    Err(e) => Err(e),
                };
                let reply = match result {
                    Ok(v) => json!({ "id": id, "ok": v }),
                    Err(e) => json!({ "id": id, "error": format!("{e:#}") }),
                };
                poster.post(reply.to_string());
            });
        })?;
        Ok(())
    }

    /// Follows the agent and tells the page whenever its status changes
    /// (`null` while it isn't running).
    async fn watch(dir: PathBuf, poster: Poster) {
        let mut since = 0;
        loop {
            match oneup_ipc::connect(&dir).await {
                Ok(mut c) => {
                    while let Ok(s) = c.call(&Call::Watch { since }).await {
                        since = s.rev;
                        poster.post(json!({ "event": "status", "status": s }).to_string());
                    }
                }
                Err(_) => {
                    let stopped = oneup_app::problem::load_stopped(&dir);
                    poster.post(json!({ "event": "status", "status": null, "stopped": stopped }).to_string());
                }
            }
            since = 0;
            // Only while the window is open and the agent isn't running: a
            // cheap check whether it has started.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    }

    async fn agent(dir: &Path, call: Call) -> Result<Value> {
        let mut c = oneup_ipc::connect(dir).await.context("OneUpDrive isn't running")?;
        Ok(serde_json::to_value(c.call(&call).await?)?)
    }

    fn open(path: &Path) -> Result<()> {
        std::process::Command::new("explorer.exe").arg(path).spawn().context("opening Explorer")?;
        Ok(())
    }

    fn pair(dir: &Path, args: &Value) -> Result<oneup_app::pairs::Entry> {
        oneup_app::pairs::find(dir, args.get("name").and_then(Value::as_str).unwrap_or_default())
    }

    /// Stops the agent of `dir` and waits (bounded) until it's gone.
    /// Returns whether it was running.
    async fn stop_and_wait(dir: &Path) -> bool {
        let was = agent(dir, Call::Stop).await.is_ok();
        for _ in 0..120 {
            if oneup_ipc::connect(dir).await.is_err() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        was
    }

    /// Adds a pair (on a thread of its own: it holds databases across
    /// waits) and starts its agent.
    async fn add_pair(dir: &Path, req: oneup_app::pairs::Request) -> Result<Value> {
        let http = oneup_app::setup::http()?;
        let auth = oneup_app::setup::auth(dir, None, &http)?;
        if !auth.is_signed_in()? {
            bail!("sign in first");
        }
        let (d, rt) = (dir.to_path_buf(), tokio::runtime::Handle::current());
        let e = tokio::task::spawn_blocking(move || rt.block_on(oneup_app::pairs::add(&d, http, auth, &req))).await??;
        drop(oneup_app::launch::start_agent(&e.dir)?);
        Ok(json!({ "name": e.name }))
    }

    fn flag(args: &Value, k: &str) -> bool {
        args.get(k).and_then(Value::as_bool) == Some(true)
    }

    fn graph(dir: &Path) -> Result<Arc<oneup_graph::Graph>> {
        let http = oneup_app::setup::http()?;
        let auth = oneup_app::setup::auth(dir, None, &http)?;
        Ok(Arc::new(oneup_graph::Graph::new(http, auth, oneup_graph::Aimd::new(2, 4))))
    }

    /// A vault's keys: through Windows Hello or from the password in `args`.
    async fn vault_keys(dir: &Path, e: &vaultpair::Entry, args: &Value) -> Result<oneup_vault::key::Masterkey> {
        let pw = args.get("password").and_then(Value::as_str).unwrap_or_default();
        if !pw.is_empty() {
            return vaultpair::keys(dir, &graph(dir)?, e, pw).await;
        }
        if e.dir.join(vaultpair::HELLO_FILE).exists() {
            let d = e.dir.clone();
            if let Some(k) = tokio::task::spawn_blocking(move || vaultpair::load_key_hello(&d)).await?? {
                return Ok(k);
            }
        }
        bail!("type the vault's password")
    }

    fn vault(dir: &Path, args: &Value) -> Result<vaultpair::Entry> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
        vaultpair::list(dir)
            .into_iter()
            .find(|e| oneup_sync::same_name(&e.name, name))
            .with_context(|| format!("no vault called {name}"))
    }

    /// Runs `oneup` without a window and returns what it printed; an error
    /// carries the output too.
    async fn oneup(args: Vec<std::ffi::OsString>) -> Result<String> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = oneup_app::launch::sibling("oneup.exe")?;
        let out = tokio::task::spawn_blocking(move || {
            std::process::Command::new(exe)
                .args(args)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .output()
        })
        .await?
        .context("running oneup")?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if !out.status.success() {
            bail!("{}", text.trim());
        }
        Ok(text)
    }

    /// The data folder of a Files-page root: `main`, `pair:<name>` or
    /// `vault:<name>`.
    fn root_dir(main: &Path, root: &str) -> Result<PathBuf> {
        if root == "main" {
            return Ok(main.to_path_buf());
        }
        if let Some(name) = root.strip_prefix("pair:") {
            return Ok(oneup_app::pairs::find(main, name)?.dir);
        }
        if let Some(name) = root.strip_prefix("vault:") {
            return oneup_app::vaultpair::list(main)
                .into_iter()
                .find(|e| e.name == name)
                .map(|e| e.dir)
                .with_context(|| format!("no vault called {name}"));
        }
        bail!("unknown folder {root}")
    }

    /// A count the page asks for, `default` if it doesn't, at most 20,000
    /// (more rows than that is too many for a page).
    fn count(args: &Value, k: &str, default: usize) -> usize {
        args.get(k).and_then(Value::as_u64).map_or(default, |n| n as usize).clamp(1, 20_000)
    }

    fn recovery_number(args: &Value, key: &str) -> Result<i64> {
        args.get(key).and_then(Value::as_i64).with_context(|| format!("missing or invalid {key}"))
    }

    /// How many more items the Shared page can hold (it says; at most its
    /// own cap).
    fn room(args: &Value) -> usize {
        args.get("room").and_then(Value::as_u64).map_or(0, |n| n as usize).min(500)
    }

    fn text(args: &Value, k: &str) -> String {
        args.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
    }

    fn search_mode(args: &Value) -> oneup_app::search::MatchMode {
        use oneup_app::search::MatchMode;
        match args["mode"].as_str() {
            Some("words") => MatchMode::Words,
            Some("regex") => MatchMode::Regex,
            _ => MatchMode::Text,
        }
    }

    async fn handle(dir: &Path, op: &str, args: &Value, poster: &Poster) -> Result<Value> {
        match op {
            "roots" => {
                let mut out = Vec::new();
                if let Ok(store) = oneup_app::setup::open_store(dir, 1024)
                    && let Ok((local, remote, on_demand)) = oneup_app::filetree::pair_info(&store)
                {
                    out.push(json!({ "id": "main", "kind": "main", "name": "Main folder",
                        "local": local.to_string_lossy().trim_start_matches(r"\\?\"), "remote": remote,
                        "on_demand": on_demand, "running": oneup_ipc::connect(dir).await.is_ok(),
                        "backup": oneup_app::flow::get(&store)? == oneup_app::flow::Flow::Backup }));
                }
                for mut p in settingsapi::pairs_json(dir)?.as_array().cloned().unwrap_or_default() {
                    let name = text(&p, "name");
                    let running = match oneup_app::pairs::find(dir, &name) {
                        Ok(e) => oneup_ipc::connect(&e.dir).await.is_ok(),
                        Err(_) => false,
                    };
                    p["running"] = Value::from(running);
                    p["id"] = Value::from(format!("pair:{name}"));
                    out.push(p);
                }
                for v in settingsapi::vaults_json(dir).as_array().cloned().unwrap_or_default() {
                    let mut v = v;
                    let name = text(&v, "name");
                    let running = match root_dir(dir, &format!("vault:{name}")) {
                        Ok(d) => oneup_ipc::connect(&d).await.is_ok(),
                        Err(_) => false,
                    };
                    v["running"] = Value::from(running);
                    v["kind"] = Value::from("vault");
                    v["id"] = Value::from(format!("vault:{name}"));
                    out.push(v);
                }
                Ok(Value::from(out))
            }
            "tree" => {
                let (d, rel) = (dir.to_path_buf(), text(args, "rel"));
                let steps = oneup_app::filetree::steps_from(&args["steps"])?;
                tokio::task::spawn_blocking(move || oneup_app::filetree::list(&d, &rel, &steps)).await?
            }
            "remove_preview" => {
                // What stopping a folder's sync would take away from this PC.
                let store = oneup_app::setup::open_store(dir, 1024)?;
                let (local, _, on_demand) = oneup_app::filetree::pair_info(&store)?;
                let (files, bytes) = if on_demand { store.read(|o| o.local_online_only())? } else { (0, 0) };
                let free = oneup_sys::disk::free_bytes(&local).unwrap_or(0);
                Ok(json!({ "on_demand": on_demand, "online_files": files, "online_bytes": bytes, "free_bytes": free }))
            }
            "main_unpair" => {
                stop_and_wait(dir).await;
                let d = dir.to_path_buf();
                let local = tokio::task::spawn_blocking(move || oneup_app::pairs::unpair(&d)).await??;
                Ok(Value::from(local.to_string_lossy().into_owned()))
            }
            "memory_view" => {
                let d = dir.to_path_buf();
                let folder = args["folder"].as_str().map(str::to_owned);
                let on_disk = args["on_disk"].as_bool().context("Choose a Memory view scope.")?;
                tokio::task::spawn_blocking(move || oneup_app::memory_view::read(&d, on_disk, folder.as_deref()))
                    .await?
            }
            "tree_sizes" => {
                let (d, rel) = (dir.to_path_buf(), text(args, "rel"));
                let steps = oneup_app::filetree::steps_from(&args["steps"])?;
                tokio::task::spawn_blocking(move || oneup_app::filetree::sizes(&d, &rel, &steps)).await?
            }
            "search" => {
                let (d, q, p) = (dir.to_path_buf(), text(args, "q"), poster.clone());
                let mode = search_mode(args);
                let folder = args["folder"].as_bool();
                let limit =
                    count(args, "limit", oneup_app::search::DEFAULT_LIMIT).min(oneup_app::search::browse::MAX_RESULTS);
                let request = args["request"].clone();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    use oneup_app::search;
                    let query = search::name_query(&q, mode, true)?;
                    let store = if matches!(mode, search::MatchMode::Regex) {
                        oneup_app::setup::open_store(&d, 1024)?
                    } else {
                        search::open(&d, |n| {
                            p.post(json!({ "event": "search_build", "items": n, "request": request }).to_string());
                        })?
                    };
                    Ok(search::to_json(&search::find_matching(&d, &store, &query, folder, limit)?))
                })
                .await?
            }
            "search_onedrive" => {
                // Nothing goes to Microsoft unless the setting says so.
                if !oneup_app::config::load_search(dir)?.onedrive {
                    bail!("turn on Search inside files first");
                }
                let q = text(args, "q");
                let limit = count(args, "limit", oneup_app::search::DEFAULT_LIMIT);
                let g = oneup_app::search::graph(dir, None)?;
                let found = oneup_app::search::find_in_onedrive(dir, &g, &q, limit).await?;
                Ok(oneup_app::search::to_json(&found))
            }
            "search_browse" => {
                let dir = dir.to_path_buf();
                let mode = search_mode(args);
                let request = serde_json::from_value(args.clone())?;
                tokio::task::spawn_blocking(move || oneup_app::search::browse::find(&dir, request, mode)).await?
            }
            "search_drives" | "search_shares" => {
                let shares = op == "search_shares";
                let dir = dir.to_path_buf();
                let q = text(args, "q");
                let words = args["mode"].as_str() == Some("words");
                let folder = args["folder"].as_bool();
                let limit = count(args, "limit", oneup_app::search::DEFAULT_LIMIT);
                tokio::task::spawn_blocking(move || {
                    if shares {
                        oneup_app::search::shares::find(&dir, &q, words, folder, limit)
                    } else {
                        oneup_app::search::drives::find(&dir, &q, words, folder, limit)
                    }
                })
                .await?
            }
            "search_everywhere" => {
                let (dir, q, poster) = (dir.to_path_buf(), text(args, "q"), poster.clone());
                let request = args["request"].clone();
                let words = args["mode"].as_str() == Some("words");
                let folder = args["folder"].as_bool();
                let limit = count(args, "limit", oneup_app::search::DEFAULT_LIMIT);
                tokio::task::spawn_blocking(move || {
                    oneup_app::search::drives::everywhere(&dir, &q, words, folder, limit, |n| {
                        poster.post(json!({ "event": "search_build", "items": n, "request": request }).to_string());
                    })
                })
                .await?
            }
            "drive_index_status" => {
                let dir = dir.to_path_buf();
                tokio::task::spawn_blocking(move || oneup_app::search::drives::status(&dir)).await?
            }
            "drive_index_compact" => {
                let dir = dir.to_path_buf();
                tokio::task::spawn_blocking(move || oneup_app::search::drives::compact(&dir)).await?
            }
            "search_saved" => {
                let dir = dir.to_path_buf();
                tokio::task::spawn_blocking(move || Ok(serde_json::to_value(oneup_app::search::saved::list(&dir)?)?))
                    .await?
            }
            "search_save" => {
                let dir = dir.to_path_buf();
                let name = text(args, "name");
                let form = args.get("form").cloned();
                tokio::task::spawn_blocking(move || {
                    Ok(serde_json::to_value(oneup_app::search::saved::change(&dir, &name, form)?)?)
                })
                .await?
            }
            "open_in_onedrive" => {
                let g = oneup_app::search::graph(dir, None)?;
                oneup_app::search::open_in_onedrive(&g, &text(args, "id")).await?;
                Ok(Value::Null)
            }
            "tree_find" => {
                let (d, q) = (dir.to_path_buf(), text(args, "q"));
                let mode = search_mode(args);
                let folder = args["folder"].as_bool();
                let limit = count(args, "limit", 100).min(oneup_app::search::browse::MAX_RESULTS);
                tokio::task::spawn_blocking(move || {
                    let query = oneup_app::search::name_query(&q, mode, false)?;
                    let mut result = oneup_app::filetree::find_matching(&d, &query, folder, limit + 1)?;
                    let more = result.len() > limit;
                    result.truncate(limit);
                    Ok(json!({ "items": result, "more": more }))
                })
                .await?
            }
            "update_check" => {
                let Some(um) = oneup_app::updates::manager(dir)? else {
                    return Ok(json!({ "title": "Updates unavailable",
                        "detail": "This copy wasn't installed with the installer." }));
                };
                let ready = tokio::task::spawn_blocking(move || oneup_app::updates::check(um)).await??;
                // The tray installs it (it stops and restarts syncing around it).
                let told = ready.is_some()
                    && oneup_sys::signal::raise(&oneup_app::updates::check_signal(dir)).unwrap_or(false);
                let auto = oneup_app::config::load_updates(dir).is_ok_and(|u| u.auto);
                Ok(match ready {
                    Some(r) => json!({ "title": format!("Version {} is ready", r.version),
                        "detail": if !told {
                            oneup_app::t!("Open OneUpDrive from the Start menu, then select Check now again.")
                        } else if auto {
                            "Installs when sync is idle.".to_string()
                        } else {
                            "Install it from the OneUpDrive icon's menu.".to_string()
                        } }),
                    None => {
                        json!({ "title": "Up to date", "detail": format!("Version {}", env!("CARGO_PKG_VERSION")) })
                    }
                })
            }
            "rule_files" => {
                let d = dir.to_path_buf();
                Ok(Value::from(tokio::task::spawn_blocking(move || oneup_app::filetree::rule_files(&d)).await??))
            }
            "tree_sync" => {
                let msg = settingsapi::tree_sync(dir, args)?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::from(msg))
            }
            "tree_preview" => {
                // What unticking an item would take out of sync, before it's done.
                let (d, rel, folder) = (dir.to_path_buf(), text(args, "rel"), flag(args, "folder"));
                let local = args.get("local_id").and_then(Value::as_str).map(str::parse::<u128>).transpose()?;
                let remote = args.get("remote_id").and_then(Value::as_str).map(str::to_string);
                tokio::task::spawn_blocking(move || oneup_app::filetree::preview(&d, &rel, folder, local, remote))
                    .await?
            }
            "pin_preview" => {
                // What pin rules would download, before they're saved.
                let d = dir.to_path_buf();
                let lines: Vec<String> = args["pin"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let store = oneup_app::setup::open_store(&d, 4 * 1024)?;
                    let (files, bytes, all) =
                        oneup_app::pinrules::preview(&store, &lines, std::time::Duration::from_secs(10))?;
                    let local = oneup_app::sync::pairing(&store)?.local;
                    let free = oneup_app::pinrules::free_space(&local);
                    let ask = oneup_app::pinrules::must_ask(files, all);
                    Ok(json!({ "files": files, "bytes": bytes, "all": all, "free": free, "ask": ask }))
                })
                .await?
            }
            "pin_save" => {
                // Pin rules the person saw the downloads of, with that yes.
                let lines: Vec<String> = args["pin"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
                let bytes = args.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                settingsapi::save_pins(dir, &lines, bytes)?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "pin_allow" => {
                let mut store = oneup_app::setup::open_store(dir, 1024)?;
                oneup_app::pinrules::allow(&mut store, 0)?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "rule_suggestions" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let store = oneup_app::setup::open_store(&d, 4 * 1024)?;
                    let now = oneup_app::control::now_ms();
                    Ok(oneup_app::suggest::to_json(&oneup_app::suggest::suggest(&d, &store, 5, now)?))
                })
                .await?
            }
            "tree_pause" => {
                let msg = oneup_app::filetree::set_paused(dir, &text(args, "rel"), flag(args, "on"))?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::from(msg))
            }
            "tree_order" => {
                let (rel, folder) = (text(args, "rel"), flag(args, "folder"));
                if let Some(which) = args.get("which").and_then(Value::as_str) {
                    oneup_app::filetree::set_order(dir, &rel, folder, which)?;
                    let _ = agent(dir, Call::SyncNow).await;
                }
                Ok(Value::from(oneup_app::filetree::order(dir, &rel, folder)?))
            }
            "open_path" => {
                let path = args.get("path").and_then(Value::as_str).context("no path")?;
                oneup_sys::assoc::open(path)?;
                Ok(Value::Null)
            }
            "pick_folder" => {
                let p = poster.clone();
                let picked = tokio::task::spawn_blocking(move || p.pick_folder("Choose the folder to sync")).await??;
                Ok(picked.map_or(Value::Null, |p| Value::from(p.to_string_lossy().into_owned())))
            }
            "vault_default_folder" => {
                let (main, remote) = (dir.to_path_buf(), text(args, "remote"));
                let path =
                    tokio::task::spawn_blocking(move || oneup_app::settings_vault::default_folder(&main, &remote))
                        .await??;
                Ok(Value::from(path.to_string_lossy().into_owned()))
            }
            "cloud_folders" => {
                // Browse the whole drive, including vaults outside the main
                // pair. Listing never creates a target folder.
                let graph = graph(dir)?;
                let id = match args.get("parent").and_then(Value::as_str).filter(|id| !id.is_empty()) {
                    Some(id) => id.to_string(),
                    None => graph.root().await?.id,
                };
                let next = args.get("next").and_then(Value::as_str);
                if next.is_some_and(|n| !n.starts_with("https://graph.microsoft.com/v1.0/")) {
                    bail!("invalid OneDrive folder page");
                }
                let page = graph.children_page(&id, next).await?;
                let folders: Vec<_> = page
                    .value
                    .into_iter()
                    .filter(|item| item.is_folder())
                    .map(|item| json!({"id": item.id, "name": item.name}))
                    .collect();
                Ok(json!({"parent": id, "folders": folders, "next": page.next_link}))
            }
            "pick_file" => {
                let p = poster.clone();
                let picked = tokio::task::spawn_blocking(move || p.pick_file("Choose a file or folder")).await??;
                Ok(picked.map_or(Value::Null, |p| Value::from(p.to_string_lossy().into_owned())))
            }
            "apps" => {
                let days = args.get("days").and_then(Value::as_u64).unwrap_or(7);
                oneup_app::apps::summary(dir, u32::try_from(days).unwrap_or(7))
            }
            "app_files" => {
                let exe = args.get("exe").and_then(Value::as_str);
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50);
                oneup_app::apps::recent_files(dir, exe, usize::try_from(limit).unwrap_or(50).min(500))
            }
            "largest" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::largest_json(&d, 10)).await?
            }
            // The Duplicates view (`oneup_app::duplicates`).
            "duplicates" => {
                let (d, after, limit) = (dir.to_path_buf(), text(args, "after"), count(args, "limit", 30));
                tokio::task::spawn_blocking(move || settingsapi::duplicates(&d, Some(&after), limit.min(200))).await?
            }
            "duplicates_preview" => {
                let (d, copies) = (dir.to_path_buf(), args["copies"].as_array().cloned().unwrap_or_default());
                tokio::task::spawn_blocking(move || settingsapi::duplicates_preview(&d, &copies)).await?
            }
            // Queued as previewed; the agent then stops for approval.
            "duplicates_remove" => {
                let (d, copies) = (dir.to_path_buf(), args["copies"].as_array().cloned().unwrap_or_default());
                let expect = text(args, "expect");
                let out =
                    tokio::task::spawn_blocking(move || settingsapi::duplicates_remove(&d, &copies, &expect)).await??;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(out)
            }
            "duplicates_cancel" => {
                let out = settingsapi::duplicates_cancel(dir)?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(out)
            }
            // At background priority, in its own process; bounded per run.
            "duplicates_hash" => {
                let a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), dir.into(), "duplicates".into(), "--hash-local".into()];
                Ok(Value::from(oneup(a).await?))
            }
            "reveal" => {
                let path = args.get("path").and_then(Value::as_str).context("no path")?;
                std::process::Command::new("explorer.exe")
                    .arg(format!("/select,{path}"))
                    .spawn()
                    .context("opening Explorer")?;
                Ok(Value::Null)
            }
            "placement" => {
                let path = args.get("path").and_then(Value::as_str).context("no path")?;
                let verb = if args.get("keep").and_then(Value::as_bool) == Some(true) { "pin" } else { "free" };
                let a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into(), verb.into(), path.into()];
                Ok(Value::from(oneup(a).await?))
            }
            "explain" => {
                let path = args.get("path").and_then(Value::as_str).context("no path")?;
                let a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into(), "explain".into(), path.into()];
                Ok(Value::from(oneup(a).await?))
            }
            "on_demand" => {
                // Turning it on or off needs the data folder to itself.
                let on = args.get("on").and_then(Value::as_bool).context("on or off")?;
                let was_running = agent(dir, Call::Stop).await.is_ok();
                for _ in 0..60 {
                    if oneup_ipc::connect(dir).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                let a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), dir.into(), "on-demand".into(), if on { "on" } else { "off" }.into()];
                let out = oneup(a).await;
                if was_running {
                    oneup_app::launch::start_agent(dir)?;
                }
                Ok(Value::from(out?))
            }
            "vault_add" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
                let (remote, local) = (s("remote"), s("local"));
                // As typed: spaces at either end are part of a password.
                let password = zeroize::Zeroizing::new(
                    args.get("password").and_then(Value::as_str).unwrap_or_default().to_string(),
                );
                if remote.is_empty() || local.is_empty() || password.is_empty() {
                    bail!("fill in the vault's OneDrive folder, a folder on this PC and the password");
                }
                let full = args.get("full").and_then(Value::as_bool) == Some(true);
                let http = oneup_app::setup::http()?;
                let auth = oneup_app::setup::auth(dir, None, &http)?;
                let graph = Arc::new(oneup_graph::Graph::new(http, auth, oneup_graph::Aimd::new(2, 4)));
                // It holds the database across waits, so it runs on a thread of its own.
                let (d, rt) = (dir.to_path_buf(), tokio::runtime::Handle::current());
                let added = tokio::task::spawn_blocking(move || {
                    rt.block_on(vaultpair::add(&d, graph, &remote, Path::new(&local), !full, &password))
                })
                .await??;
                // Pairing is committed even if starting its agent fails.
                let start_error =
                    oneup_app::launch::start_vault_agent(&added.entry.dir, &added.key).err().map(|e| format!("{e:#}"));
                Ok(json!({ "name": added.entry.name, "start_error": start_error }))
            }
            "vault_create" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
                let (remote, local) = (s("remote"), s("local"));
                let password = zeroize::Zeroizing::new(
                    args.get("password").and_then(Value::as_str).unwrap_or_default().to_string(),
                );
                if remote.is_empty() || local.is_empty() {
                    bail!("fill in the new vault's OneDrive folder and a folder on this PC");
                }
                let full = flag(args, "full");
                let g = graph(dir)?;
                let (d, rt) = (dir.to_path_buf(), tokio::runtime::Handle::current());
                let added = tokio::task::spawn_blocking(move || {
                    rt.block_on(vaultpair::create(&d, g, &remote, Path::new(&local), !full, &password))
                })
                .await??;
                let start_error =
                    oneup_app::launch::start_vault_agent(&added.entry.dir, &added.key).err().map(|e| format!("{e:#}"));
                let recovery = oneup_vault::recovery::recovery_key(&added.key);
                Ok(json!({ "name": added.entry.name, "recovery": recovery.as_str(), "start_error": start_error }))
            }
            "vault_recovery" => {
                let e = vault(dir, args)?;
                let key = vault_keys(dir, &e, args).await?;
                Ok(Value::from(oneup_vault::recovery::recovery_key(&key).as_str()))
            }
            "vault_password" => {
                let e = vault(dir, args)?;
                let new =
                    zeroize::Zeroizing::new(args.get("new").and_then(Value::as_str).unwrap_or_default().to_string());
                let key = match args.get("recovery").and_then(Value::as_str).filter(|r| !r.trim().is_empty()) {
                    Some(r) => vaultpair::keys_from_recovery(dir, &graph(dir)?, &e, r).await?,
                    None => vault_keys(dir, &e, args).await?,
                };
                vaultpair::set_password(dir, graph(dir)?, &e, &key, &new).await?;
                Ok(Value::Null)
            }
            "vault_settings" => {
                let e = vault(dir, args)?;
                settingsapi::set_vault_settings(&e.dir, args)?;
                // A running agent reads them at its next wake-up: now.
                let _ = agent(&e.dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "vault_hello" => {
                let e = vault(dir, args)?;
                if flag(args, "on") {
                    let key = vault_keys(dir, &e, args).await?;
                    let d = e.dir.clone();
                    tokio::task::spawn_blocking(move || vaultpair::save_key_hello(&d, &key)).await??;
                } else {
                    vaultpair::forget_hello(&e.dir)?;
                }
                Ok(Value::Null)
            }
            "vault_remove" => {
                let e = vault(dir, args)?;
                let a: Vec<std::ffi::OsString> = vec![
                    "--data-dir".into(),
                    dir.into(),
                    "vault".into(),
                    "remove".into(),
                    e.name.into(),
                    "--yes".into(),
                ];
                Ok(Value::from(oneup(a).await?))
            }
            "sign_in" => {
                // `oneup login` (with its checks for a test account), hidden;
                // it opens the browser, where signing in is the person's, and
                // ends once they're done (or it failed).
                let mut a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into(), "login".into()];
                if oneup_app::test_account::load(dir)?.is_some() {
                    a.push("--test-account".into());
                }
                // Also reading what others share (Folders shared with you).
                if flag(args, "shared") {
                    a.push("--shared-folders".into());
                }
                let out = Value::from(oneup(a).await?);
                // Agents waiting to try again try now: this sign-in is theirs too.
                for d in std::iter::once(dir.to_path_buf()).chain(oneup_app::launch::children(dir)) {
                    if let Ok(mut c) = oneup_ipc::connect(&d).await {
                        let _ = c.call(&oneup_ipc::Call::SyncNow).await;
                    }
                }
                Ok(out)
            }
            "activity" => {
                let (d, rel) = (dir.to_path_buf(), text(args, "rel"));
                tokio::task::spawn_blocking(move || settingsapi::activity(&d, &rel, 40)).await?
            }
            // The Activity page's lists.
            "item_history" => {
                let (d, rel) = (dir.to_path_buf(), text(args, "rel"));
                let before = args.get("before").and_then(Value::as_i64);
                tokio::task::spawn_blocking(move || settingsapi::activity_page(&d, &rel, before, 100)).await?
            }
            "activity_log" => {
                let (d, limit) = (dir.to_path_buf(), count(args, "limit", 200));
                tokio::task::spawn_blocking(move || settingsapi::activity(&d, "", limit)).await?
            }
            "unsynced" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::unsynced(&d)).await?
            }
            "unsynced_preview" => {
                let (d, choice) = (dir.to_path_buf(), text(args, "choice"));
                let path = args.get("path").and_then(Value::as_str).map(str::to_string);
                let name = args.get("name").and_then(Value::as_str).map(str::to_string);
                let subject = args.get("subject").and_then(Value::as_str).map(str::to_string);
                tokio::task::spawn_blocking(move || {
                    settingsapi::unsynced_preview(&d, path.as_deref(), subject.as_deref(), &choice, name.as_deref())
                })
                .await?
            }
            "unsynced_inside" => {
                let (d, path) = (dir.to_path_buf(), text(args, "path"));
                tokio::task::spawn_blocking(move || settingsapi::unsynced_inside(&d, &path)).await?
            }
            // A sync failure's button: `oneup unsynced resolve`, with the same
            // checks as typed. The page asked before a deletion, so it goes
            // ahead (`--yes`); a choice for every item of a kind says how many
            // the page showed, refused if the list changed since.
            "unsynced_resolve" => {
                let choice = text(args, "choice");
                if oneup_app::resolve::Choice::from_code(&choice).is_none() {
                    bail!("unknown choice: {choice}");
                }
                let mut a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), dir.into(), "unsynced".into(), "resolve".into()];
                if flag(args, "all") {
                    a.push("--all".into());
                } else {
                    a.push(text(args, "path").into());
                }
                if let Some(code) = args.get("expect").and_then(Value::as_str) {
                    a.extend(["--expect".into(), code.into()]);
                }
                a.push(
                    if choice == "rename" { format!("--rename={}", text(args, "name")) } else { format!("--{choice}") }
                        .into(),
                );
                a.push("--yes".into());
                Ok(Value::from(oneup(a).await?))
            }
            "stops" => {
                let (d, filter, limit) = (dir.to_path_buf(), text(args, "filter"), count(args, "limit", 500));
                tokio::task::spawn_blocking(move || settingsapi::stops(&d, &filter, limit)).await?
            }
            "cloud_copies" => {
                let http = oneup_app::setup::http()?;
                let auth = oneup_app::setup::auth(dir, None, &http)?;
                if !auth.is_signed_in()? {
                    bail!("sign in first");
                }
                let graph = oneup_graph::Graph::new(http, auth, oneup_graph::Aimd::new(2, 4));
                settingsapi::cloud_copies(dir, &graph).await
            }
            "kept" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::kept(&d)).await?
            }
            // The Recovery page: rewinding a folder (`oneup rewind`, with the
            // same checks), conflicts and items deleted from OneDrive.
            "rewind_state" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::rewind_state(&d)).await?
            }
            "rewind_preview" | "rewind_start" => {
                let mut a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into(), "rewind".into()];
                match args.get("before_stop").and_then(Value::as_str) {
                    Some(code) => a.extend(["--before-stop".into(), code.into()]),
                    None => {
                        a.push(text(args, "folder").into());
                        a.extend(["--to".into(), recovery_number(args, "at_ms")?.to_string().into()]);
                    }
                }
                if op == "rewind_start" {
                    // Only the list the person saw: a changed one comes back
                    // to be shown, and nothing starts.
                    let code = text(args, "expect");
                    if code.len() != 16 || !code.chars().all(|c| c.is_ascii_hexdigit()) {
                        bail!("not a code");
                    }
                    a.extend(["--start".into(), "--expect".into(), code.into()]);
                }
                a.push("--json".into());
                let out = oneup(a).await?;
                let line = out.lines().rev().find(|l| l.starts_with('{')).context("no answer from oneup")?;
                Ok(serde_json::from_str(line)?)
            }
            "rewind_cancel" => {
                let a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), dir.into(), "rewind".into(), "--cancel".into()];
                Ok(Value::from(oneup(a).await?))
            }
            // The page showed the rewind's list and its code; the person
            // approves exactly that (`oneup rewind --approve CODE`): a list
            // that changed meanwhile comes back to be shown instead.
            "rewind_approve" => {
                let code = text(args, "code");
                if code.len() != 16 || !code.chars().all(|c| c.is_ascii_hexdigit()) {
                    bail!("not a code");
                }
                let a: Vec<std::ffi::OsString> = vec![
                    "--data-dir".into(),
                    dir.into(),
                    "rewind".into(),
                    "--approve".into(),
                    code.into(),
                    "--json".into(),
                ];
                let out = oneup(a).await?;
                let line = out.lines().rev().find(|l| l.starts_with('{')).context("no answer from oneup")?;
                Ok(serde_json::from_str(line)?)
            }
            "conflicts" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::conflicts(&d)).await?
            }
            "conflict_retry" => {
                let (d, path, local) = (dir.to_path_buf(), text(args, "path"), text(args, "local"));
                tokio::task::spawn_blocking(move || {
                    let mut store = oneup_app::setup::open_store(&d, 1024)?;
                    oneup_app::conflicts::retry(&mut store, &path, &local)
                })
                .await??;
                agent(dir, Call::SyncNow).await
            }
            "conflict_keep" => {
                let (d, keep) = (dir.to_path_buf(), text(args, "keep"));
                let listed = args.get("conflict").cloned().unwrap_or(Value::Null);
                tokio::task::spawn_blocking(move || settingsapi::conflict_keep(&d, &listed, &keep)).await??;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "conflict_keep_batch" => {
                let (d, keep, listed) = (dir.to_path_buf(), text(args, "keep"), args["conflicts"].clone());
                tokio::task::spawn_blocking(move || settingsapi::conflict_keep_batch(&d, &listed, &keep)).await??;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "cloud_bin" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || settingsapi::cloud_bin(&d)).await?
            }
            "cloud_bin_restore" => {
                let seq = recovery_number(args, "seq")?;
                let d = dir.to_path_buf();
                let at = tokio::task::spawn_blocking(move || settingsapi::cloud_bin_restore(&d, seq)).await??;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::from(at))
            }
            "kept_restore" => {
                // Asked of the agent, whose next round puts it back.
                let (d, id) = (dir.to_path_buf(), text(args, "id"));
                let at = tokio::task::spawn_blocking(move || settingsapi::kept_restore(&d, &id)).await??;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::from(at))
            }
            "shortcuts" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let s = oneup_app::shortcuts::find(&d, None)?;
                    Ok(oneup_app::shortcuts::scan_json(&d, &s))
                })
                .await?
            }
            "shortcuts_fix" => {
                let d = dir.to_path_buf();
                let links: Vec<String> = args
                    .get("links")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let s = oneup_app::shortcuts::find(&d, None)?;
                    let chosen: Vec<_> =
                        s.found.into_iter().filter(|f| links.iter().any(|l| Path::new(l) == f.link)).collect();
                    let o = oneup_app::shortcuts::fix(&d, &chosen)?;
                    Ok(json!({ "changed": o.changed, "skipped": o.skipped.len() }))
                })
                .await?
            }
            "shortcuts_undo" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let o = oneup_app::shortcuts::undo(&d)?;
                    Ok(json!({ "changed": o.changed, "skipped": o.skipped.len() }))
                })
                .await?
            }
            // Event hooks (config.toml [[hook]]): the list, each checked
            // as the agent checks it, and turning them on and off.
            "hooks" => {
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || oneup_app::hooks::json(&d)).await?
            }
            "hook_enable" | "hooks_pause" => {
                let on = args.get("on").and_then(Value::as_bool).context("on: expected true or false")?;
                if op == "hook_enable" {
                    oneup_app::config::set_hook_enabled(dir, &text(args, "name"), on)?;
                } else {
                    oneup_app::config::set_hooks_paused(dir, on)?;
                }
                // The agent reads config.toml again when nudged.
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "sync_first" => agent(dir, Call::SyncFirst { path: text(args, "rel") }).await,
            "sign_out" => {
                // Syncing stops with it; files stay where they are.
                stop_and_wait(dir).await;
                oneup(vec!["--data-dir".into(), dir.into(), "logout".into()]).await?;
                Ok(Value::Null)
            }
            // Moving over from the OneDrive app (`oneup_app::moveover`): the
            // app's folder now, then the read-only steps of the check, each
            // its own `oneup` run so the window can say which is under way.
            "move_state" => Ok(oneup_app::moveover::app().map_or(Value::Null, |a| a.to_json())),
            "move_scan" | "move_list" => {
                let app = oneup_app::moveover::app().context("no OneDrive app folder on this PC")?;
                let preset = text(args, "preset");
                if oneup_app::setup::preset_rules(&preset).is_none() {
                    bail!("unknown list of things to exclude: {preset}");
                }
                let mut a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into()];
                if op == "move_scan" {
                    a.extend(["scan".into(), app.folder.into()]);
                } else {
                    a.push("mirror".into());
                }
                a.extend(["--exclude".into(), preset.into()]);
                oneup(a).await?;
                Ok(Value::Null)
            }
            // A stalled unlinking: one step of `oneup migrate finish-unlink`
            // (restart, reset or release), its result the last line printed.
            "move_fix" => {
                let step = text(args, "step");
                if !["restart", "reset", "release"].contains(&step.as_str()) {
                    bail!("unknown step: {step}");
                }
                let a: Vec<std::ffi::OsString> = vec![
                    "--data-dir".into(),
                    dir.into(),
                    "migrate".into(),
                    "finish-unlink".into(),
                    "--step".into(),
                    step.into(),
                    "--yes".into(),
                    "--json".into(),
                ];
                let out = oneup(a).await?;
                out.lines()
                    .rev()
                    .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok().filter(Value::is_object))
                    .context("finishing the unlinking said nothing")
            }
            "move_check" => {
                let a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), dir.into(), "migrate".into(), "check".into(), "--json".into()];
                Ok(serde_json::from_str(oneup(a).await?.trim())?)
            }
            "setup_preview" => {
                let s = settingsapi::Setup::from_json(args)?;
                if s.preset != "imported" && oneup_app::config::path(dir).try_exists()? {
                    let store = oneup_app::setup::open_store(dir, 1024)?;
                    let mut rules = oneup_app::config::load_rules(dir, &store)?;
                    rules.presets = if s.preset == "dev" { vec!["dev".into()] } else { Vec::new() };
                    oneup_app::config::save_rules(dir, &rules)?;
                }
                let dir = dir.to_path_buf();
                tokio::task::spawn_blocking(move || -> Result<Value> {
                    let token = format!(
                        "{:x}-{:x}",
                        std::process::id(),
                        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos()
                    );
                    let path = oneup_app::setup_preview::path(&dir, &token)?;
                    let staging = path.with_extension("tmp");
                    let result = (|| -> Result<Value> {
                        let output = std::fs::OpenOptions::new().write(true).create_new(true).open(&staging)?;
                        let status = std::process::Command::new(oneup_app::launch::sibling("oneup.exe")?)
                            .args(s.preview(&dir))
                            .creation_flags(0x0800_0000)
                            .stdin(std::process::Stdio::null())
                            .stdout(output.try_clone()?)
                            .stderr(output.try_clone()?)
                            .status()?;
                        output.sync_all()?;
                        drop(output);
                        std::fs::rename(&staging, &path)?;
                        let page = oneup_app::setup_preview::page(&dir, &token, 0)?;
                        if !status.success() {
                            bail!("{}", page["text"].as_str().unwrap_or("Comparison failed"));
                        }
                        Ok(page)
                    })();
                    if result.is_err() {
                        let _ = std::fs::remove_file(staging);
                        let _ = std::fs::remove_file(path);
                    }
                    result
                })
                .await?
            }
            "setup_preview_page" => oneup_app::setup_preview::page(
                dir,
                args["token"].as_str().context("preview token required")?,
                args["offset"].as_u64().context("preview position required")?,
            ),
            "setup_items" => oneup_app::initial::page(
                dir,
                args["side"].as_str().unwrap_or("l"),
                args["after"].as_str().unwrap_or(""),
            ),
            "move_missing" => {
                if flag(args, "refresh") {
                    oneup_app::initial::collect_missing(dir)?;
                }
                oneup_app::initial::page(dir, "m", args["after"].as_str().unwrap_or(""))
            }
            "setup_select" => {
                oneup_app::initial::select(
                    dir,
                    args["key"].as_str().context("item required")?,
                    args["selected"].as_bool().context("choice required")?,
                )?;
                Ok(Value::Null)
            }
            "shared_settings_preview" => oneup_app::shared_settings::preview(dir, &*graph(dir)?).await,
            "shared_settings_state" => Ok(oneup_app::shared_settings::state(dir)),
            "shared_settings_import" => {
                oneup_app::shared_settings::import(
                    dir,
                    &*graph(dir)?,
                    args["code"].as_str().context("review settings first")?,
                    flag(args, "automatic"),
                )
                .await?;
                let _ = agent(dir, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "shared_settings_publish" => {
                oneup_app::shared_settings::publish(
                    dir,
                    &*graph(dir)?,
                    args["code"].as_str().context("review settings first")?,
                    flag(args, "automatic"),
                )
                .await?;
                Ok(Value::Null)
            }
            "shared_settings_disable" => {
                oneup_app::shared_settings::disable(dir)?;
                Ok(Value::Null)
            }
            "setup_start" => {
                oneup_app::initial::ready(dir)?;
                let s = settingsapi::Setup::from_json(args)?;
                let shared = oneup_app::shared_settings::state(dir);
                if let Some(scope) = shared["scope"].as_str()
                    && scope != s.remote
                {
                    bail!("imported settings concern another OneDrive folder; review again");
                }
                let text = oneup(s.pair(dir)).await?;
                if flag(args, "autostart") {
                    let launcher = oneup_app::launch::sibling("oneupd-start.exe")?;
                    oneup_app::launch::set_autostart(oneup_app::launch::RUN_KEY, dir, Some(&launcher))?;
                }
                oneup_app::launch::start_agent(dir)?;
                oneup_app::launch::start_tray_if_wanted(dir);
                if args["local_drives"].is_boolean() || args["network_shares"].is_boolean() {
                    settingsapi::save(
                        dir,
                        "search",
                        &json!({
                            "local_drives": args["local_drives"],
                            "network_shares": args["network_shares"]
                        }),
                    )?;
                }
                Ok(Value::from(text))
            }
            "snapshot" => settingsapi::snapshot(dir),
            "status" => Ok(agent(dir, Call::Status).await.unwrap_or(Value::Null)),
            // Why the agent stopped, if an error stopped it.
            "stopped" => Ok(json!(oneup_app::problem::load_stopped(dir))),
            // Everything that needs the user, as `oneup problems` lists it.
            "problems" => {
                let all: Vec<Value> = oneup_app::problems::list(dir, oneup_app::l10n::current())
                    .await
                    .iter()
                    .map(|item| {
                        let mut value = item.to_json();
                        let root = match &item.pair {
                            None => "main".to_owned(),
                            Some(name) if oneup_app::vaultpair::is_vault_dir(&item.data_dir) => format!("vault:{name}"),
                            Some(name) => format!("pair:{name}"),
                        };
                        value["root"] = json!(root);
                        value
                    })
                    .collect();
                Ok(json!({ "problems": all }))
            }
            "dismiss_problem" => {
                let requested = PathBuf::from(text(args, "data_dir"));
                let facts = oneup_app::problems::gather(dir).await;
                let configured =
                    facts.iter().find(|f| f.dir == requested).ok_or_else(|| anyhow::anyhow!("Unknown data folder"))?;
                oneup_app::problems::dismiss_edit(&configured.dir, &text(args, "code"))?;
                Ok(Value::Null)
            }
            "save" => {
                let section = args.get("section").and_then(Value::as_str).unwrap_or_default();
                settingsapi::save(dir, section, args.get("value").unwrap_or(&Value::Null))?;
                // The agent re-reads its settings when nudged.
                if section != "search" {
                    let _ = agent(dir, Call::SyncNow).await;
                }
                Ok(Value::Null)
            }
            "control" => {
                let call = match args.get("call").and_then(Value::as_str) {
                    Some("sync_now") => Call::SyncNow,
                    Some("pause") => Call::Pause { direction: Direction::Both, minutes: None },
                    Some("resume") => Call::Resume { direction: Direction::Both },
                    Some("stop") => Call::Stop,
                    // More on the network's used-up data budget.
                    Some("allow_data") => Call::AllowData { mb: oneup_app::netusage::ALLOW_MB },
                    Some("offline") => Call::Offline { on: args.get("on").and_then(Value::as_bool).unwrap_or(false) },
                    // Accepts the agent's offer to bring excluded items here
                    // and remove them from OneDrive (by its code).
                    Some("prune") => Call::Answer { code: text(args, "code"), answer: Answer::Prune },
                    // Settles the offer: the items stay in OneDrive.
                    Some("keep_in_cloud") => Call::Answer { code: text(args, "code"), answer: Answer::KeepInCloud },
                    // Approves removing the duplicates the user chose, by its
                    // stop's code: only such a stop (the others are
                    // reviewed from the icon's menu, with their list).
                    Some("approve_removal") => {
                        let code = text(args, "code");
                        let status = agent(dir, Call::Status).await?;
                        let ours = status["safety_stops"]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|s| s["kind"] == "removal" && s["code"] == code.as_str()));
                        if !ours {
                            bail!("that removal isn't waiting any more; look again");
                        }
                        Call::Answer { code, answer: Answer::Approve }
                    }
                    _ => bail!("unknown control call"),
                };
                agent(dir, call).await
            }
            "start" => {
                oneup_app::launch::start_agent(dir)?;
                Ok(Value::Null)
            }
            "open" => {
                match args.get("what").and_then(Value::as_str) {
                    Some("folder") => {
                        let s = settingsapi::snapshot(dir)?;
                        let local = s.pointer("/pair/local").and_then(Value::as_str).context("no synced folder yet")?;
                        open(Path::new(local))?;
                    }
                    Some("data") => open(dir)?,
                    Some("log") => open(&dir.join(oneup_app::launch::LOG_FILE))?,
                    Some("kept") => {
                        let s = settingsapi::snapshot(dir)?;
                        let kept = s.get("kept_folder").and_then(Value::as_str).context("no synced folder yet")?;
                        open(Path::new(kept))?;
                    }
                    Some("vault") => {
                        let (local, _) = vaultpair::describe(&vault(dir, args)?)?;
                        open(&local)?;
                    }
                    Some("pair") => {
                        let l = oneup_app::pairs::describe(&pair(dir, args)?)?.local.to_string_lossy().into_owned();
                        open(Path::new(l.strip_prefix(r"\\?\").unwrap_or(&l)))?;
                    }
                    _ => bail!("nothing to open"),
                }
                Ok(Value::Null)
            }
            "office_open" => {
                let path = args.get("path").and_then(Value::as_str).context("no file")?;
                let uri = oneup_app::item::office_uri(Path::new(path)).await?;
                oneup_app::item::launch(&uri)?;
                Ok(Value::Null)
            }
            "office_opener" => {
                if flag(args, "on") {
                    let exe = oneup_app::launch::sibling("oneup-open.exe")?;
                    let types = oneup_app::officeopen::register(&exe)?;
                    oneup_app::officeopen::choose_in_settings()?;
                    Ok(Value::from(types))
                } else {
                    Ok(Value::from(oneup_app::officeopen::unregister()?))
                }
            }
            "office_defaults" => {
                oneup_app::officeopen::choose_in_settings()?;
                Ok(Value::Null)
            }
            "office_integration" => {
                if flag(args, "on") {
                    Ok(Value::from(oneup_app::officeint::turn_on(dir).await?))
                } else {
                    oneup_app::officeint::turn_off(dir)?;
                    Ok(Value::Null)
                }
            }
            "item_versions" => {
                let path = args.get("path").and_then(Value::as_str).context("no file")?;
                oneup_app::item::versions_json(Path::new(path)).await
            }
            "item_open" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                let to = oneup_app::item::open_version(Path::new(&s("path")), &s("id"), &s("label")).await?;
                std::process::Command::new("explorer.exe").arg(&to).spawn().context("opening it")?;
                Ok(Value::from(to.to_string_lossy().into_owned()))
            }
            "item_restore" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
                let d = oneup_app::item::restore_version(Path::new(&s("path")), &s("id"))?;
                let _ = agent(&d, Call::SyncNow).await;
                Ok(Value::Null)
            }
            "item_share" => {
                let path = args.get("path").and_then(Value::as_str).context("no file")?;
                let link = oneup_app::item::share(Path::new(path), flag(args, "edit")).await?;
                oneup_sys::clipboard::set_text(&link)?;
                Ok(Value::from(link))
            }
            "pairs" => {
                let list = settingsapi::pairs_json(dir)?;
                let mut out = Vec::new();
                for mut p in list.as_array().cloned().unwrap_or_default() {
                    let name = p.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                    let running = match oneup_app::pairs::find(dir, &name) {
                        Ok(e) => oneup_ipc::connect(&e.dir).await.is_ok(),
                        Err(_) => false,
                    };
                    p["running"] = Value::from(running);
                    out.push(p);
                }
                Ok(Value::from(out))
            }
            "known" => settingsapi::known_json(dir),
            "pair_add" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
                let (remote, local) = (s("remote"), s("local"));
                if remote.is_empty() || local.is_empty() {
                    bail!("fill in the OneDrive folder and the folder on this PC");
                }
                let backup = flag(args, "backup");
                let req = oneup_app::pairs::Request {
                    cloud: oneup_app::pairs::Cloud::Path(remote),
                    local: PathBuf::from(local),
                    flow: if backup { oneup_app::flow::Flow::Backup } else { oneup_app::flow::Flow::TwoWay },
                    on_demand: flag(args, "on_demand") && !backup,
                    known: None,
                };
                add_pair(dir, req).await
            }
            "pair_add_known" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
                let k = oneup_sys::known::Known::parse(name).context("not one of Windows' folders")?;
                let flow =
                    if flag(args, "two_way") { oneup_app::flow::Flow::TwoWay } else { oneup_app::flow::Flow::Backup };
                add_pair(dir, oneup_app::pairs::known_request(k, flow)?).await
            }
            "shared_list" => {
                let http = oneup_app::setup::http()?;
                let auth = oneup_app::setup::auth(dir, None, &http)?;
                let graph = oneup_graph::Graph::new(http, auth, oneup_graph::Aimd::new(2, 4));
                let found = graph.shared_folders().await.map_err(|e| match e.status() {
                    Some(401 | 403) => anyhow::anyhow!(
                        "OneDrive didn't allow listing what's shared with you. That needs a broader permission: \
                         sign in again and allow reading files others share."
                    ),
                    _ => e.into(),
                })?;
                Ok(Value::from(
                    found
                        .into_iter()
                        .map(|f| json!({ "name": f.name, "owner": f.owner, "drive_id": f.drive_id, "id": f.id }))
                        .collect::<Vec<_>>(),
                ))
            }
            // The Shared page (`oneup_app::sharing`): what this account
            // shares and who can open it, and what others share with it.
            // One bounded page; `after` is the previous page's `next`.
            // Both tabs go through `sharing::window_tab`, which settles what
            // an earlier change left unsettled when a tab opens.
            "sharing_account" => {
                let account = oneup_app::accounts::signed_in_as(dir)
                    .filter(|_| oneup_graph::usable_sign_in(&dir.join("token.dpapi")));
                Ok(json!(account.map(|a| a.drive)))
            }
            "sharing_list" => {
                let after = args.get("after").and_then(Value::as_str);
                oneup_app::sharing::window_tab_for(dir, oneup_app::sharing::Tab::ByYou, after, room(args)).await
            }
            "sharing_with_me" => {
                oneup_app::sharing::window_tab_for(dir, oneup_app::sharing::Tab::WithMe, None, room(args)).await
            }
            // Stop sharing / Set expiry: `oneup shared stop|expire`, with the
            // same checks as typed, for the permission as the page listed it
            // (its code). The page asked first, so it goes ahead (`--yes`).
            "sharing_change" => {
                let what = text(args, "what");
                let mut a: Vec<std::ffi::OsString> = vec!["--data-dir".into(), dir.into(), "shared".into()];
                match what.as_str() {
                    "stop" => a.push("stop".into()),
                    "expire" => a.push("expire".into()),
                    _ => bail!("unknown change: {what}"),
                }
                if what == "expire" {
                    a.extend(["--on".into(), text(args, "on").into()]);
                }
                a.extend(["--expect".into(), text(args, "code").into(), "--yes".into()]);
                // The item and permission last, after `--`: never read as options.
                a.extend(["--".into(), text(args, "item").into(), text(args, "permission").into()]);
                Ok(Value::from(oneup(a).await?.trim().to_string()))
            }
            "pair_add_shared" => {
                let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
                let local = s("local");
                if local.is_empty() {
                    bail!("choose a folder on this PC");
                }
                let shared = oneup_graph::SharedFolder {
                    name: s("name"),
                    drive_id: s("drive_id"),
                    id: s("id"),
                    owner: Some(s("owner")).filter(|o| !o.is_empty()),
                };
                let backup = flag(args, "backup");
                let req = oneup_app::pairs::Request {
                    cloud: oneup_app::pairs::Cloud::Shared(shared),
                    local: PathBuf::from(local),
                    flow: if backup { oneup_app::flow::Flow::Backup } else { oneup_app::flow::Flow::TwoWay },
                    on_demand: flag(args, "on_demand") && !backup,
                    known: None,
                };
                add_pair(dir, req).await
            }
            "pair_start" => {
                drop(oneup_app::launch::start_agent(&pair(dir, args)?.dir)?);
                Ok(Value::Null)
            }
            "pair_stop" => {
                agent(&pair(dir, args)?.dir, Call::Stop).await?;
                Ok(Value::Null)
            }
            "pair_remove" => {
                let e = pair(dir, args)?;
                stop_and_wait(&e.dir).await;
                let d = tokio::task::spawn_blocking(move || oneup_app::pairs::remove(&e)).await??;
                Ok(Value::from(d.local.to_string_lossy().into_owned()))
            }
            "flow" => {
                // For the main pair (no name) or an extra one; the change
                // needs the data folder to itself.
                let target = match args.get("name").and_then(Value::as_str) {
                    Some(_) => pair(dir, args)?.dir,
                    None => dir.to_path_buf(),
                };
                let to = if flag(args, "backup") { "backup" } else { "both" };
                let was_running = stop_and_wait(&target).await;
                let a: Vec<std::ffi::OsString> =
                    vec!["--data-dir".into(), target.clone().into(), "flow".into(), to.into()];
                let out = oneup(a).await;
                if was_running {
                    oneup_app::launch::start_agent(&target)?;
                }
                Ok(Value::from(out?))
            }
            "accounts" => Ok(settingsapi::accounts_json(dir)),
            "account_add" => {
                let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
                let new = oneup_app::accounts::add(name)?;
                oneup_app::launch::start_settings(&new)?;
                Ok(Value::Null)
            }
            "account_open" => {
                let want = args.get("dir").and_then(Value::as_str).context("which account")?;
                let a = oneup_app::accounts::list()
                    .into_iter()
                    .find(|a| oneup_app::test_account::same_dir(&a.dir, Path::new(want)))
                    .context("no such account")?;
                oneup_app::launch::start_settings(&a.dir)?;
                Ok(Value::Null)
            }
            "vault_state" => {
                let e = vault(dir, args)?;
                let running = oneup_ipc::connect(&e.dir).await.is_ok();
                Ok(json!({ "running": running }))
            }
            "vault_lock" => {
                let e = vault(dir, args)?;
                agent(&e.dir, Call::Stop).await?;
                // Its decrypted files are cleared as it stops: the answer
                // waits for that, and says what was kept.
                let started = std::time::Instant::now();
                while oneup_ipc::connect(&e.dir).await.is_ok() {
                    if started.elapsed() > std::time::Duration::from_secs(300) {
                        bail!("the vault is still locking; its files are being cleared");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Ok(match oneup_app::vaultlock::last(&e.dir) {
                    Some((c, _)) => json!({ "freed": c.freed, "kept_count": c.kept_count, "kept": c.kept }),
                    None => Value::Null,
                })
            }
            "vault_unlock" => {
                let e = vault(dir, args)?;
                let key = match args.get("password").and_then(Value::as_str) {
                    Some(pw) if !pw.is_empty() => Some(vaultpair::keys(dir, &graph(dir)?, &e, pw).await?),
                    _ if flag(args, "hello") => {
                        let d = e.dir.clone();
                        tokio::task::spawn_blocking(move || vaultpair::load_key_hello(&d)).await??
                    }
                    _ => None,
                };
                match key {
                    Some(k) => drop(oneup_app::launch::start_vault_agent(&e.dir, &k)?),
                    None => bail!("type the vault's password"),
                }
                Ok(Value::Null)
            }
            other => bail!("unknown request {other}"),
        }
    }

    #[cfg(test)]
    mod tests {
        #![allow(clippy::unwrap_used)]
        use super::*;

        /// The window's colour while WebView2 starts is the page's own, or
        /// the page would appear with a change of colour.
        #[test]
        fn the_window_starts_in_the_pages_shell_colour() {
            let css = |[r, g, b]: [u8; 3]| format!("--shell: #{r:02x}{g:02x}{b:02x};");
            let dark = PAGE.find("@media (prefers-color-scheme: dark)").unwrap();
            assert!(PAGE[..dark].contains(&css(SHELL_LIGHT)), "light --shell changed");
            assert!(PAGE[dark..].contains(&css(SHELL_DARK)), "dark --shell changed");
        }

        #[test]
        fn recovery_preserves_dates_and_history_ids() {
            let args = serde_json::json!({"at_ms": 1793401200000_i64, "seq": 123456});
            assert_eq!(recovery_number(&args, "at_ms").unwrap(), 1793401200000);
            assert_eq!(recovery_number(&args, "seq").unwrap(), 123456);
            for invalid in [Value::Null, json!({"at_ms": "today"}), json!({"at_ms": 1.5})] {
                assert!(recovery_number(&invalid, "at_ms").is_err());
            }
        }

        /// `handle` gets a root's own data folder: looking the root up again
        /// from there fails (it broke Recent activity, Kept on this PC and
        /// Sync this first for folder pairs and vaults).
        #[test]
        fn a_root_resolves_once() {
            let main = std::env::temp_dir().join(format!("oneup-settings-root-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&main);
            let pair = main.join(oneup_app::pairs::PAIRS).join("docs");
            std::fs::create_dir_all(&pair).unwrap();
            std::fs::write(pair.join(oneup_app::pairs::MARKER), "/Docs").unwrap();
            assert_eq!(root_dir(&main, "main").unwrap(), main);
            let dir = root_dir(&main, "pair:docs").unwrap();
            assert_eq!(dir, pair);
            assert!(root_dir(&dir, "pair:docs").is_err());
            std::fs::remove_dir_all(&main).unwrap();
        }
    }
}
