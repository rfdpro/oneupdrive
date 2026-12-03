//! `oneup rules` (show and change the rules in `config.toml`) and
//! `oneup explain` (why a file or folder does or doesn't sync).
//! See `docs/architecture/rules.md` and `docs/user-guide/excluding-files.md`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use oneup_app::config::{self, Rules};
use oneup_app::rulefiles;
use oneup_plan::names;
use oneup_rules::{ENGINE_DIR, PRESETS, Source, Verdict, preset};
use oneup_store::{LocalKind, LocalRow, RetryItem, Skip, Store};

/// The changes asked for on the command line.
#[derive(Debug, Default)]
pub struct Changes {
    /// `keep`, `prune` or `pull` (`[rules] cloud_copies`).
    pub cloud: Option<String>,
    pub on: Vec<String>,
    pub off: Vec<String>,
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub pin: Vec<String>,
    pub unpin: Vec<String>,
    /// Go ahead with pin rules that download files.
    pub yes: bool,
    /// The go-ahead for the downloads the agent waits at.
    pub allow_downloads: bool,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.cloud.is_none()
            && self.on.is_empty()
            && self.off.is_empty()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.pin.is_empty()
            && self.unpin.is_empty()
            && !self.allow_downloads
    }
}

/// `oneup rules [--on P] [--off P] [--add R] [--remove R]`.
pub async fn run(data_dir: &Path, store: &Store, changes: &Changes) -> Result<()> {
    let mut rules = config::load_rules(data_dir, store)?;
    if !changes.is_empty() {
        let before = rules.clone();
        apply(&mut rules, changes)?;
        if changes.allow_downloads {
            let mut s = oneup_app::setup::open_store(data_dir, 1024)?;
            oneup_app::pinrules::allow(&mut s, 0)?;
            println!("Pin rules download what they wait for now.");
        }
        // Any change of pin rules that would download files is shown and
        // needs a yes (`--yes`), as is one whose count couldn't finish.
        let approved = if rules.pin == before.pin {
            None
        } else {
            match pin_go_ahead(store, &rules.pin, changes.yes)? {
                Some(bytes) => Some(bytes),
                None => return Ok(()),
            }
        };
        if rules == before {
            if !changes.allow_downloads {
                println!("Nothing to change.");
            }
        } else {
            config::save_rules(data_dir, &rules)?;
            if let Some(bytes) = approved {
                let mut s = oneup_app::setup::open_store(data_dir, 1024)?;
                oneup_app::pinrules::approve(&mut s, &rules.pin_set().fingerprint(), bytes)?;
            }
            println!("Saved in {}.", config::path(data_dir).display());
            if crate::agent::nudge(data_dir).await {
                println!("The background agent applies them now.");
            }
        }
    }
    show(data_dir, &rules)
}

fn apply(rules: &mut Rules, c: &Changes) -> Result<()> {
    if let Some(m) = &c.cloud {
        rules.cloud = config::CloudCopies::from_name(m)
            .with_context(|| format!("`{m}`: OneDrive's copies of excluded items can be keep, prune or pull"))?;
    }
    // Preset names are OneUpDrive's own ASCII words, not file names.
    for name in &c.on {
        let p = preset(name).with_context(|| format!("no preset called `{name}` (see `oneup rules`)"))?;
        if !rules.presets.iter().any(|x| x.eq_ignore_ascii_case(p.name)) {
            rules.presets.push(p.name.to_string());
        }
    }
    for name in &c.off {
        rules.presets.retain(|x| !x.eq_ignore_ascii_case(name));
    }
    for r in &c.add {
        config::check_rule(r)?;
        if !rules.exclude.contains(r) {
            rules.exclude.push(r.clone());
        }
    }
    for r in &c.remove {
        let n = rules.exclude.len();
        rules.exclude.retain(|x| x != r);
        if rules.exclude.len() == n {
            bail!("`{r}` isn't one of your rules (`oneup rules` lists them)");
        }
    }
    for r in &c.pin {
        config::check_rule(r)?;
        if !rules.pin.contains(r) {
            rules.pin.push(r.clone());
        }
    }
    for r in &c.unpin {
        let n = rules.pin.len();
        rules.pin.retain(|x| x != r);
        if rules.pin.len() == n {
            bail!("`{r}` isn't one of your pin rules (`oneup rules` lists them)");
        }
    }
    Ok(())
}

fn show(data_dir: &Path, rules: &Rules) -> Result<()> {
    println!("Presets (none is on unless you turn it on: oneup rules --on NAME / --off NAME):");
    for p in PRESETS {
        let on = rules.presets.iter().any(|x| x.eq_ignore_ascii_case(p.name));
        println!("  {} {:<8} {}", if on { "[on] " } else { "[off]" }, p.name, p.summary);
        println!("        {}", p.lines.join("  "));
    }
    println!("Your rules (config.toml; oneup rules --add RULE / --remove RULE):");
    if rules.exclude.is_empty() {
        println!("  none");
    }
    for r in &rules.exclude {
        println!("  {r}");
    }
    println!("Rule files: a .oneupignore in any synced folder adds rules for that folder and below.");
    println!("Always kept on this PC with Files On-Demand (oneup rules --pin RULE / --unpin RULE):");
    if rules.pin.is_empty() {
        println!("  none");
    }
    for r in &rules.pin {
        println!("  {r}");
    }
    if let Ok(s) = oneup_app::setup::open_store(data_dir, 1024)
        && let Some(bytes) = oneup_app::pinrules::waiting(&s)?
    {
        println!(
            "  Waiting for your go-ahead to download more ({} next): oneup rules --allow-downloads",
            oneup_app::versions::size(bytes)
        );
    }
    println!(
        "OneDrive's copies of excluded items: {} (oneup rules --cloud keep|prune|pull)",
        match rules.cloud {
            config::CloudCopies::Keep =>
                "keep: left alone, not brought here either; re-including an item syncs it again from where it was",
            config::CloudCopies::Prune =>
                "prune: brought here, then removed from OneDrive (to its recycle bin) automatically; copies here stay",
            config::CloudCopies::Pull =>
                "pull (the default): brought here from OneDrive, never sent; a change here first becomes a conflict",
        }
    );

    let pruned = rules.rule_set()?.pruning().patterns();
    if !pruned.is_empty() {
        println!("Folders not even looked inside (what makes them cheap): {}", pruned.join(", "));
    }
    Ok(())
}

/// `oneup rules --suggest`: folders worth excluding, the largest and the
/// busiest lately (`oneup_app::suggest`). Suggestions only.
pub fn suggest(data_dir: &Path, store: &Store) -> Result<()> {
    let s = oneup_app::suggest::suggest(data_dir, store, 5, oneup_app::control::now_ms())?;
    println!("Largest folders in OneDrive:");
    if s.largest.is_empty() {
        println!("  none found");
    }
    for x in &s.largest {
        println!("  {:>10}  /{}", oneup_app::versions::size(x.weight), x.rel);
    }
    println!("Busiest folders (changes synced in the last {} days):", oneup_app::suggest::DAYS);
    if s.busiest.is_empty() {
        println!("  none found");
    }
    for x in &s.busiest {
        println!("  {:>10}  /{}", x.weight, x.rel);
    }
    if !s.largest.is_empty() || !s.busiest.is_empty() {
        println!("To exclude one: oneup rules --exclude-path PATH (shows what stops syncing first)");
    }
    Ok(())
}

/// Whether pin rules `lines` may be saved, and the bytes approved with
/// them: what they'd download is shown, and anything to download (or a
/// count that couldn't finish) needs `--yes`. `None`: not saved.
fn pin_go_ahead(store: &Store, lines: &[String], yes: bool) -> Result<Option<u64>> {
    let (files, bytes, all) = oneup_app::pinrules::preview(store, lines, std::time::Duration::from_secs(10))?;
    if !oneup_app::pinrules::must_ask(files, all) {
        return Ok(Some(0));
    }
    let pair = oneup_app::sync::pairing(store)?;
    let free = oneup_app::pinrules::free_space(&pair.local);
    println!(
        "Kept on this PC from now on: {}{files} online-only file(s), {}, to download{}.",
        if all { "" } else { "at least " },
        oneup_app::versions::size(bytes),
        free.map(|f| format!(" ({} free)", oneup_app::versions::size(f))).unwrap_or_default()
    );
    if !yes {
        println!("Nothing saved. To keep them on this PC: add --yes");
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// `rel` from a path the user typed (full, or inside the synced folder).
fn rel_of(store: &Store, path: &str) -> Result<String> {
    let pair = oneup_app::sync::pairing(store)?;
    let rel = crate::activity::normalize(&crate::activity::within(&pair.local, path)?);
    Ok(oneup_app::filetree::clean(&rel))
}

/// Whether the item at `rel` is a folder, on this PC or in OneDrive.
fn is_folder(store: &Store, rel: &str) -> Result<bool> {
    let pair = oneup_app::sync::pairing(store)?;
    let full = rel.split('/').fold(pair.local.clone(), |p, x| p.join(x));
    Ok(full.is_dir()
        || oneup_app::sync::find_remote(store, &format!("{}/{rel}", pair.remote.trim_end_matches('/')))?.is_some())
}

/// `oneup rules --exclude-path PATH [--yes]`: what unticking the item in
/// the settings window does, with the same preview first.
pub async fn exclude_path(data_dir: &Path, store: &Store, path: &str, yes: bool) -> Result<()> {
    let rel = rel_of(store, path)?;
    let folder = is_folder(store, &rel)?;
    let p = oneup_app::filetree::preview(data_dir, &rel, folder, None, None)?;
    let size = |v: &serde_json::Value| oneup_app::versions::size(v["bytes"].as_u64().unwrap_or(0));
    let count = |v: &serde_json::Value| {
        let n = v["files"].as_u64().unwrap_or(0);
        if v["skipped"].as_u64().unwrap_or(0) > 0 { format!("at least {n}") } else { n.to_string() }
    };
    println!("/{rel}");
    if p["here"].is_object() {
        println!("  on this PC: {} file(s), {}", count(&p["here"]), size(&p["here"]));
    }
    if p["cloud"].is_object() {
        println!("  in OneDrive: {} file(s), {}", count(&p["cloud"]), size(&p["cloud"]));
    }
    let then = match p["mode"].as_str().unwrap_or_default() {
        "keep" => "stops syncing; both copies stay as they are",
        "prune" => {
            "stops uploading; OneDrive's copies go to its recycle bin once they're here (safety stops apply); \
             copies here stay"
        }
        _ => "stops uploading; OneDrive's copies and their changes still come here; copies here stay",
    };
    println!("  then: {then}");
    let online = p["here"]["online_files"].as_u64().unwrap_or(0);
    if online > 0 && p["mode"] == "prune" {
        println!("  {online} online-only file(s) download first");
    }
    println!("  Nothing is deleted from this PC. Change what happens in OneDrive: oneup rules --cloud");
    if !yes {
        println!("To exclude it: add --yes");
        return Ok(());
    }
    // Only what was just shown, even if the folder moved meanwhile.
    println!("{}", oneup_app::filetree::exclude_checked(data_dir, &p["token"])?);
    if crate::agent::nudge(data_dir).await {
        println!("The background agent applies it now.");
    }
    Ok(())
}

/// `oneup rules --include-path PATH`: what ticking it again does.
pub async fn include_path(data_dir: &Path, store: &Store, path: &str) -> Result<()> {
    let rel = rel_of(store, path)?;
    let folder = is_folder(store, &rel)?;
    println!("{}", oneup_app::filetree::set_sync(data_dir, &rel, folder, true)?);
    if crate::agent::nudge(data_dir).await {
        println!("The background agent applies it now.");
    }
    Ok(())
}

/// `oneup priority [--first RULE] [--last RULE] [--remove RULE]`.
pub async fn priority(data_dir: &Path, first: &[String], last: &[String], remove: &[String]) -> Result<()> {
    let (mut f, mut l) = config::load_priority(data_dir)?;
    let (before_f, before_l) = (f.clone(), l.clone());
    for r in first.iter().chain(last) {
        config::check_rule(r)?;
    }
    for r in remove {
        if !f.contains(r) && !l.contains(r) {
            bail!("`{r}` isn't one of the priority rules (`oneup priority` lists them)");
        }
        f.retain(|x| x != r);
        l.retain(|x| x != r);
    }
    for r in first {
        l.retain(|x| x != r);
        if !f.contains(r) {
            f.push(r.clone());
        }
    }
    for r in last {
        f.retain(|x| x != r);
        if !l.contains(r) {
            l.push(r.clone());
        }
    }
    if (f.clone(), l.clone()) != (before_f, before_l) {
        config::save_priority(data_dir, &f, &l)?;
        println!("Saved in {}.", config::path(data_dir).display());
        if crate::agent::nudge(data_dir).await {
            println!("The background agent uses it from its next round.");
        }
    }
    println!("Sent or fetched first (oneup priority --first RULE):");
    for r in &f {
        println!("  {r}");
    }
    if f.is_empty() {
        println!("  nothing in particular");
    }
    println!("Sent or fetched last (oneup priority --last RULE):");
    for r in &l {
        println!("  {r}");
    }
    if l.is_empty() {
        println!("  nothing in particular");
    }
    Ok(())
}

/// `oneup pin PATH` ("Always keep on this device", `keep`) / `oneup free
/// PATH` ("Free up space"): sets the pin state, of a folder and everything
/// in it too, as File Explorer does; the background agent downloads or
/// frees accordingly.
pub async fn pin(data_dir: &Path, store: &Store, path: &str, keep: bool) -> Result<()> {
    use oneup_cfapi::provider;
    let pair = oneup_app::sync::pairing(store)?;
    let token = store.read(|o| o.meta_get("sync.token"))?.unwrap_or_default();
    if !oneup_app::ondemand::is_on(&pair.local, &token) {
        bail!("Files On-Demand is off for this folder: every file is kept on this PC already (`oneup on-demand on`)");
    }
    let rel = crate::activity::normalize(&crate::activity::within(&pair.local, path)?);
    let at = |rel: &str| {
        rel.trim_start_matches('/').split('/').filter(|p| !p.is_empty()).fold(pair.local.clone(), |p, x| p.join(x))
    };
    let full = at(&rel);
    // What the person chose is recorded first, durably, then the pin is
    // set: a crash or an agent pass in between can't undo it.
    let mut w = oneup_app::setup::open_store(data_dir, 1024)?;
    if keep {
        // Kept by the person: theirs, the folder's contents too, so no rule
        // undoes it later (and a file freed by name is kept again).
        oneup_app::pinrules::keep_by_hand(&mut w, &rel, &mut || {
            let f = provider::open(&full).with_context(|| format!("{} isn't in the synced folder", full.display()))?;
            if full.is_dir() {
                provider::set_pin_tree(&f, provider::Pin::Pinned)
            } else {
                provider::set_pin(&f, provider::Pin::Pinned)
            }
            .with_context(|| format!("{rel} isn't an online-only-capable item"))
        })?;
        println!("{rel}: always kept on this device; the background agent downloads what isn't here yet.");
    } else {
        // A file named itself is freed even if kept on this device (a pin
        // rule then leaves it freed); in a folder, what's kept is skipped.
        let pins = config::load_rules(data_dir, store)?.pin_set();
        let mut set = |rel: &str| -> Result<()> {
            let full = at(rel);
            let f = provider::open(&full).with_context(|| format!("{} isn't in the synced folder", full.display()))?;
            provider::set_pin(&f, provider::Pin::Unpinned)
                .with_context(|| format!("{rel} isn't an online-only-capable item"))
        };
        let plan = oneup_app::pinrules::free_plan(&mut w, &pins, &rel, &mut set)?;
        if plan.released.is_some() {
            println!("{rel}: no longer kept on this device; it stays online-only until you keep it again (oneup pin).");
        }
        println!("{rel}: online-only; the background agent frees the space (what's in OneDrive stays there).");
        if plan.skipped > 0 {
            println!("  {} kept file(s) skipped (always kept on this device, or by a pin rule).", plan.skipped);
        }
    }
    if !crate::agent::nudge(data_dir).await {
        println!("(The background agent isn't running; it does this when it starts: `oneup start`.)");
    }
    Ok(())
}

/// `oneup pause --folder PATH` (`pause`) / `oneup resume --folder PATH`.
pub async fn pause_folder(data_dir: &Path, store: &Store, path: &str, pause: bool) -> Result<()> {
    let pair = oneup_app::sync::pairing(store)?;
    let rel = crate::activity::normalize(&crate::activity::within(&pair.local, path)?);
    let rel = rel.trim_start_matches('/').to_string();
    if rel.is_empty() {
        bail!("that's the whole synced folder: use `oneup pause` without --folder");
    }
    let mut rules = config::load_rules(data_dir, store)?;
    let same = |p: &String| oneup_sync::same_name(&p.trim_matches(['/', '\\']).replace('\\', "/"), &rel);
    let had = rules.paused.iter().any(same);
    if pause && !had {
        rules.paused.push(rel.clone());
    } else if !pause && had {
        rules.paused.retain(|p| !same(p));
    } else {
        println!("/{rel} {}.", if pause { "is already paused" } else { "wasn't paused" });
        return Ok(());
    }
    config::save_rules(data_dir, &rules)?;
    if pause {
        println!("Paused /{rel}: changes there wait until `oneup resume --folder` (nothing is deleted).");
    } else {
        println!("Resumed /{rel}: what changed meanwhile syncs now.");
    }
    if crate::agent::nudge(data_dir).await {
        println!("The background agent applies it now.");
    }
    Ok(())
}

/// `oneup explain PATH`. Brings the Local tree up to date first, unless
/// the agent is running (then it keeps the tree current itself).
pub async fn explain(data_dir: &Path, store: Store, path: &str) -> Result<()> {
    let store = match oneup_app::setup::DirLock::acquire(data_dir) {
        Ok(_lock) => {
            let pruning = config::load_rules(data_dir, &store)?.rule_set()?.pruning();
            oneup_app::sync::observe(store, &pruning).await?
        }
        Err(_) => store,
    };
    let store = &store;
    let pair = oneup_app::sync::pairing(store)?;
    let rel = crate::activity::normalize(&crate::activity::within(&pair.local, path)?);
    let rel = rel.trim_start_matches('/');
    let shown = if rel.is_empty() { "the synced folder".to_string() } else { format!("/{rel}") };
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();

    // Walk the Local tree down the path, collecting the rule files on the
    // way and noting a folder that listing skipped.
    let root = store.read(|o| o.local_root())?.context("no local scan")?;
    let mut set = config::load_rules(data_dir, store)?.rule_set()?;
    rulefiles::add_separate(data_dir, store, &mut set)?;
    rulefiles::add_onedrive_app(data_dir, store, &mut set)?;
    let mut verifier = oneup_local::verify::Verifier::open(&root, 64 * 1024)?;
    let mut problems = Vec::new();
    let mut row: Option<LocalRow> = store.read(|o| o.local_get(root.root_file_id))?;
    let mut skipped_at: Option<String> = None;
    for (i, part) in parts.iter().enumerate() {
        let Some(dir) = row.clone() else { break };
        if dir.kind != LocalKind::Folder && dir.kind != LocalKind::Root {
            row = None;
            break;
        }
        if dir.skip == Skip::Excluded {
            skipped_at = Some(parts[..i].join("/"));
            row = None;
            break;
        }
        let dir_rel = parts[..i].join("/");
        if let Some(f) = store.read(|o| rulefiles::find(o, dir.file_id))?
            && let Err(p) = rulefiles::add(&mut set, &mut verifier, &dir_rel, &f)
        {
            problems.push(format!("{} ignored: {p}", Path::new(&dir_rel).join(".oneupignore").display()));
        }
        row = store.read(|o| o.local_children(dir.file_id))?.into_iter().find(|c| oneup_sync::same_name(&c.name, part));
    }
    if row.as_ref().is_some_and(|r| r.skip == Skip::Excluded) && skipped_at.is_none() && !parts.is_empty() {
        skipped_at = Some(rel.to_string());
    }
    let is_dir = match &row {
        Some(r) => r.kind != LocalKind::File,
        // Not here: a folder if this PC or OneDrive has one there.
        None => {
            pair.local.join(rel).is_dir()
                || oneup_app::sync::find_remote(store, &format!("{}/{rel}", pair.remote.trim_end_matches('/')))?
                    .is_some()
        }
    };
    let name = parts.last().copied().unwrap_or_default();

    println!("{shown}");
    if let Some(row) = &row
        && store.read(|o| o.initial_held(&oneup_store::initial::local_key(row.file_id)))?
    {
        println!("  left out during setup; select it in Files or use `oneup setup-files --path \"/{rel}\" --sync on`");
    }
    for p in &problems {
        println!("  note: {p}");
    }
    // Built-in reasons first: no rule can change them.
    let engine = parts.first().is_some_and(|p| oneup_sync::same_name(p, ENGINE_DIR));
    let builtin = if engine {
        Some("OneUpDrive's own folder (version store and staging); never synced".to_string())
    } else if !is_dir && names::not_synced(name).is_some() {
        Some("Office lock files, *.tmp, desktop.ini and the like are never synced".into())
    } else if names::is_invalid(name) {
        Some("OneDrive doesn't accept this name, so it stays on this PC".into())
    } else if row.as_ref().is_some_and(|r| r.kind == LocalKind::File && r.size > names::MAX_FILE_BYTES) {
        Some("larger than OneDrive's 250 GB limit, so it stays on this PC".into())
    } else {
        None
    };
    if let Some(b) = builtin {
        println!("  not synced: {b}");
    }
    let verdict = set.verdict(rel, is_dir);
    let excluded = verdict.is_excluded();
    let paused =
        matches!(&verdict, Verdict::Excluded(m) | Verdict::InsideExcluded { by: m, .. } if m.source == Source::Pause);
    match verdict {
        Verdict::Excluded(m) | Verdict::InsideExcluded { by: m, .. } if m.source == Source::Pause => {
            println!("  paused: {} (oneup resume --folder to continue)", m.rule.trim_end_matches('/'));
        }
        Verdict::Excluded(m) => println!("  not synced: excluded by {} (line {}: {})", m.source, m.line, m.rule),
        Verdict::InsideExcluded { folder, by } => {
            println!("  not synced: inside /{folder}, excluded by {} (line {}: {})", by.source, by.line, by.rule);
        }
        Verdict::Included(Some(m)) => {
            println!("  rules: included again by {} (line {}: {})", m.source, m.line, m.rule);
        }
        Verdict::Included(None) => println!("  rules: no rule matches"),
    }
    if engine {
        return Ok(());
    }
    let released = match &row {
        Some(r) => store.read(|o| o.pin_released_has(r.file_id))?,
        None => false,
    };
    if released {
        println!("  freed on request: no pin rule keeps it until you keep it on this device again (oneup pin)");
    } else if let Some(rule) = config::load_rules(data_dir, store)?.pin_set().pinned_by(rel, is_dir) {
        println!("  always kept on this PC: pin rule {rule} (with Files On-Demand)");
        // What wins over what, said where someone looks for why.
        println!(
            "  \"Free up space\" on this file itself frees it and the rule leaves it freed; through a folder, the rule keeps it"
        );
    }
    let listed = skipped_at.is_none();
    if let Some(at) = skipped_at {
        let at = if at.is_empty() { "the synced folder".into() } else { format!("/{at}") };
        println!("  {at} is skipped while listing: its contents aren't looked at");
    }
    match &row {
        None if !listed => {}
        None => println!("  not on this PC"),
        Some(r) => {
            let synced = store.read(|o| o.synced_by_local(r.file_id))?.is_some();
            let state = match (synced, excluded) {
                (true, true) if paused => "synced; changes on either side wait until the folder is resumed",
                (true, true) => {
                    "synced before the rule; changes on either side wait until it's removed (nothing is deleted)"
                }
                (true, false) => "on this PC and synced",
                (false, true) => "on this PC only",
                (false, false) => "on this PC, not synced (yet)",
            };
            println!("  {state}");
        }
    }
    if !is_dir && !parts.is_empty() {
        database(data_dir, store, &row, rel, name).await?;
    }
    // A failed operation waiting its turn (`oneup_app::backoff`), on this
    // PC's item or OneDrive's.
    let remote = match &row {
        Some(r) => store.read(|o| o.synced_by_local(r.file_id))?.and_then(|b| b.remote),
        None if listed => oneup_app::sync::find_remote(store, &format!("{}/{rel}", pair.remote.trim_end_matches('/')))?
            .map(oneup_sync::RemoteId),
        None => None,
    };
    let failed = store.read(|o| {
        let mut v = Vec::new();
        if let Some(r) = &row {
            v.extend(o.retry_get(RetryItem::Local(oneup_sync::LocalId(r.file_id)))?);
        }
        if let Some(id) = &remote {
            v.extend(o.retry_get(RetryItem::Remote(id))?);
        }
        Ok(v)
    })?;
    let now = oneup_app::control::now_ms();
    for r in &failed {
        println!("  {}", oneup_app::backoff::describe(r, now));
    }
    if failed.iter().any(oneup_store::Retry::is_busy)
        && let Some(entry) = store.read(|o| o.activity_last_transfer(&format!("/{rel}")))?
    {
        println!("  last recorded transfer: {}", crate::activity::line(&entry, crate::activity::local_offset()));
    }
    // What can't sync until the user acts, and their answer if one waits
    // (`oneup_app::resolve`).
    let at = format!("/{rel}");
    let record = oneup_app::unsynced::load(store)?;
    if let Some(i) = record.items.iter().find(|i| oneup_sync::same_name(&i.path, &at)) {
        println!("  can't sync: {} (`oneup unsynced resolve` shows what you can do)", i.why.label());
    }
    // Waiting for a network that lets its contents through
    // (`oneup_app::network`).
    if let Some(w) = oneup_app::network::load_waiting(store)?
        && let Some((_, bytes, up)) = w.items.iter().find(|(p, _, _)| p.eq_ignore_ascii_case(&at))
    {
        let way = if *up { "upload" } else { "download" };
        println!("  waiting: its {way} ({}): {}", oneup_app::versions::size(*bytes), w.why);
    }
    let queued = store.read(oneup_app::resolve::queued)?;
    if let Some(q) = queued.iter().find(|q| oneup_sync::same_name(&q.path, &at)) {
        println!("  your choice waits for the next round: {}", q.choice.label());
    }
    let last = store.read(|o| o.activity_recent(Some(&format!("/{rel}")), 1))?;
    if let Some(e) = last.first() {
        println!("  last activity: {}", crate::activity::line(e, crate::activity::local_offset()));
    }
    // The hooks a change to it starts (`oneup hooks`).
    match oneup_app::hooks::explain(data_dir, rel) {
        Ok(lines) => lines.iter().for_each(|l| println!("  {l}")),
        Err(e) => println!("  hooks: {e:#}"),
    }
    Ok(())
}

/// `oneup explain`'s lines about a database file (`oneup_app::databases`):
/// what it is by its name and the `[databases]` patterns (the file isn't
/// read), and, from a running agent, what it waits for.
async fn database(data_dir: &Path, store: &Store, row: &Option<LocalRow>, rel: &str, name: &str) -> Result<()> {
    use oneup_rules::database::{Companion, Consistent};
    let settings = config::load_databases(data_dir)?;
    // A working file beside its namesake never syncs (`oneup_plan::park`).
    if let Some((_, main)) = Companion::of_name(name)
        && let Some(parent) = row.as_ref().and_then(|r| r.parent_id)
        && !store.read(|o| o.local_named(parent, main))?.is_empty()
        && !settings.databases()?.opted_out(&format!("{}{main}", rel.strip_suffix(name).unwrap_or_default()))
    {
        println!(
            "  not synced: a working file of {main}, beside it; it stays on this PC (`!{main}` in `oneup databases` opts it out)"
        );
        return Ok(());
    }
    if let Some(r) = settings.databases()?.by_name(rel) {
        let when = match r.format.consistent() {
            Consistent::Sqlite => "sent once every change is in the file",
            Consistent::WhileClosed => "sent only while no other program has it open",
        };
        let off = if settings.wait { "" } else { "; waiting is off ([databases] wait), so it syncs like any file" };
        println!("  database: {} ({}): {when}, replaced only while closed{off}", r.format.label(), r.by.describe());
        if r.format.never_live() && !oneup_app::databases::kept_syncing(&settings.keep_syncing, &format!("/{rel}")) {
            println!("  note: doesn't sync safely while in use (`oneup databases --exclude` excludes it)");
        }
    }
    if let Ok(mut client) = oneup_ipc::connect(data_dir).await
        && let Ok(s) = client.call(&oneup_ipc::Call::Status).await
    {
        let at = format!("/{rel}");
        for n in s.databases.iter().filter(|n| n.why != "live" && oneup_sync::same_name(&n.path, &at)) {
            println!("  waiting: {}", oneup_app::databases::detail(n));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn changes_turn_presets_on_and_off_and_edit_rules() {
        let mut r = Rules::default();
        let c = Changes { on: vec!["DEV".into(), "temp".into()], add: vec!["*.iso".into()], ..Changes::default() };
        apply(&mut r, &Changes { pin: vec!["*.psd".into(), "*.psd".into()], ..Changes::default() }).unwrap();
        assert_eq!(r.pin, ["*.psd"]);
        assert!(apply(&mut r, &Changes { unpin: vec!["*.png".into()], ..Changes::default() }).is_err());
        apply(&mut r, &Changes { unpin: vec!["*.psd".into()], ..Changes::default() }).unwrap();
        assert!(r.pin.is_empty());
        apply(&mut r, &c).unwrap();
        assert_eq!(r.presets, ["dev", "temp"]);
        assert_eq!(r.exclude, ["*.iso"]);
        apply(&mut r, &Changes { on: vec!["dev".into()], ..Changes::default() }).unwrap();
        assert_eq!(r.presets, ["dev", "temp"], "already on");
        apply(&mut r, &Changes { off: vec!["Dev".into()], remove: vec!["*.iso".into()], ..Changes::default() })
            .unwrap();
        assert_eq!((r.presets.as_slice(), r.exclude.len()), (&["temp".to_string()][..], 0));
        assert!(apply(&mut r, &Changes { on: vec!["all".into()], ..Changes::default() }).is_err());
        assert!(apply(&mut r, &Changes { remove: vec!["x".into()], ..Changes::default() }).is_err());
        assert!(apply(&mut r, &Changes { add: vec!["# no".into()], ..Changes::default() }).is_err());
    }
}
