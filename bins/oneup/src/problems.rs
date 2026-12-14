//! Everything that needs the user's attention, in one list: `oneup
//! problems` and the Activity page of the settings window.
//!
//! Nothing here is worked out anew. A running agent's status already says
//! what waits for the user (safety stops, a full version store, a problem
//! with its kind, pauses, items that can't sync), as the tray shows it; a
//! stopped one left why in [`crate::problem::STOPPED_FILE`]; the data
//! folder holds the rest (the sign-in, paused folders, the record of what
//! can't sync, the conflict copies in the activity log). [`gather`] reads
//! those for the main folder and each extra pair and vault; [`collect`]
//! turns them into the list, and is pure so it can be tested.

use std::path::{Path, PathBuf};

use oneup_ipc::{Call, ClientError, Status, Unsynced};
use serde_json::{Value, json};

use crate::l10n::Locale;
use crate::t_in;
use crate::tray::View;

/// How far back conflict copies are listed.
const CONFLICT_DAYS: i64 = 7;
/// At most this many conflict copies are listed.
const CONFLICTS_MAX: usize = 100;
/// The log's conflict entries are read this many at a time, at most
/// [`CONFLICT_PAGES`] times, so copies deleted since don't hide older ones
/// still there, and a log full of them still costs a bounded read.
const CONFLICT_PAGE: usize = 100;
const CONFLICT_PAGES: usize = 10;

/// What one data folder shows.
#[derive(Debug, Clone)]
pub struct Facts {
    /// An extra pair's or vault's name; `None` for the main folder.
    pub pair: Option<String>,
    pub dir: PathBuf,
    pub view: View,
    /// A folder pair is set up (`settingsapi::needs_setup`).
    pub set_up: bool,
    /// A sign-in is stored (the main folder's; pairs use it too).
    pub signed_in: bool,
    /// `[pause] folders`.
    pub paused_folders: Vec<String>,
    /// The record of what can't sync, read from the store: what the
    /// agent's status carries when it runs.
    pub unsynced: Option<Unsynced>,
    /// Conflict copies made lately and still there.
    pub conflicts: Vec<Conflict>,
    /// Whether there are conflict copies besides [`Facts::conflicts`].
    pub conflicts_more: More,
    /// Files whose upload may have gone over an edit in OneDrive that its
    /// version history never showed (`oneup_exec::rescues_given_up`).
    pub edits_not_found: Vec<(String, i64)>,
    /// An extra pair that should be running: the main agent runs (it starts
    /// them) and it wasn't asked to stop (`launch::start_others`). Vaults
    /// always wait for the user to unlock them.
    pub expected: bool,
    /// The note that its agent was stopped on purpose is left over from
    /// before its last start (`problem::stale_stop_note`).
    pub stale_note: bool,
    /// Reading which extra pairs and vaults the main folder has failed
    /// (the main folder only), so they aren't checked.
    pub children_unreadable: Option<String>,
}

/// Whether conflict copies were left out of the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum More {
    /// The log was read to its end: none.
    #[default]
    No,
    /// More copies that are still there than the list holds.
    Yes,
    /// The search stopped before the end of the log: older entries
    /// weren't looked at.
    NotChecked,
}

/// A conflict copy: OneDrive's version kept the name, this PC's got `copy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Relative to the synced folder (`/docs/a.txt`).
    pub path: String,
    /// The copy's name, in the same folder.
    pub copy: String,
    pub at_ms: i64,
}

/// One thing that needs the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// An extra pair's or vault's name; `None` for the main folder.
    pub pair: Option<String>,
    /// What kind: `setup`, `signed_out`, `stopped`, `not_running`,
    /// `unreachable`, `safety_stop`, `version_store`, a problem's kind
    /// (`offline`, `signin`, `cloud-full`, `disk-full`, `folder`, `records`,
    /// `onedrive`, `other`), `paused`, `auto_paused`, `data_budget`,
    /// `working_offline`, `waiting_network`, `unsynced`,
    /// `retrying`, `live_database`, `excluded_in_onedrive`, `paused_folder`, `conflict`,
    /// `edit_not_found`.
    pub kind: String,
    pub title: String,
    pub detail: String,
    /// What to do.
    pub action: String,
    /// The affected item, relative to this notice's sync root. For a
    /// conflict this identifies the particular copy, even with several siblings.
    pub path: Option<String>,
    /// The code an answer takes (`oneup approve`, `keep`, `discard`).
    pub code: Option<String>,
    /// Acknowledges only this completed version-history check.
    pub dismiss_code: Option<String>,
    /// The data folder it's about (commands for a pair take it as
    /// `--data-dir`).
    pub data_dir: PathBuf,
}

impl Item {
    fn new(kind: &str, title: impl Into<String>, detail: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            pair: None,
            kind: kind.into(),
            title: title.into(),
            detail: detail.into(),
            action: action.into(),
            path: None,
            code: None,
            dismiss_code: None,
            data_dir: PathBuf::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "pair": self.pair,
            "kind": self.kind,
            "title": self.title,
            "detail": self.detail,
            "action": self.action,
            "path": self.path,
            "code": self.code,
            "dismiss_code": self.dismiss_code,
            "data_dir": self.data_dir,
        })
    }
}

/// The list for one data folder, most pressing first, in English (as
/// `--json` gives it): [`collect_in`].
pub fn collect(f: &Facts, now_ms: i64) -> Vec<Item> {
    collect_in(f, now_ms, &Locale::english())
}

/// The list for one data folder, most pressing first: what stops all
/// syncing, then what waits for an answer, then the rest. Said in `loc`'s
/// language; the kinds and codes are the same in every language.
pub fn collect_in(f: &Facts, now_ms: i64, loc: &Locale) -> Vec<Item> {
    let mut out = Vec::new();
    // Nothing else applies before the main folder syncs anything. An extra
    // pair or vault without its records still has an agent that should run,
    // or that stopped saying why.
    if !f.set_up && f.pair.is_none() {
        let (title, detail, action) = crate::problem::Kind::Setup.words();
        out.push(Item::new("setup", loc.message(title, &[]), loc.message(detail, &[]), loc.message(action, &[])));
        return tagged(out, f);
    }
    if let Some(e) = &f.children_unreadable {
        out.push(Item::new(
            "records",
            t_in!(loc, "Other folders not checked"),
            t_in!(
                loc,
                "OneUpDrive couldn't read which other folder pairs and vaults it has, so they aren't listed here."
            ),
            t_in!(
                loc,
                "Check that the pairs and vaults folders in {folder} can be opened. Details: {why}",
                folder = f.dir.display().to_string(),
                why = e
            ),
        ));
    }
    if f.pair.is_none() && !f.signed_in {
        out.push(Item::new(
            "signed_out",
            t_in!(loc, "Not signed in"),
            t_in!(loc, "Nothing syncs until you sign in."),
            t_in!(loc, "Open Settings > Accounts and select Sign in, or run `oneup login`."),
        ));
    }
    let running = match &f.view {
        View::Running(s) => Some(s.as_ref()),
        View::Stopped(p) => {
            let (title, detail, action) = crate::problem::shown(p, loc);
            out.push(Item::new(
                "stopped",
                t_in!(loc, "Stopped: {what}", what = title),
                detail,
                t_in!(loc, "{action} `oneup start` starts it again.", action = action),
            ));
            None
        }
        View::NotRunning if f.pair.is_none() => {
            out.push(Item::new(
                "not_running",
                t_in!(loc, "Not running"),
                t_in!(loc, "Nothing syncs in the background."),
                t_in!(loc, "Start OneUpDrive from its icon, or run `oneup start`."),
            ));
            None
        }
        // An extra pair or a vault starts with the main agent: one that
        // isn't running then failed to start or ended. One stopped on
        // purpose, or a locked vault, isn't a problem.
        View::NotRunning if f.expected => {
            out.push(Item::new(
                "not_running",
                t_in!(loc, "Not running"),
                t_in!(loc, "It starts with the main folder, but isn't running: this folder doesn't sync."),
                t_in!(
                    loc,
                    "Start it on the Files page, or run `oneup --data-dir \"{folder}\" start`. If it stops again, \
                     `oneupd.log` in that folder says why.",
                    folder = f.dir.display().to_string()
                ),
            ));
            None
        }
        View::Unreachable(e) => {
            out.push(Item::new(
                "unreachable",
                t_in!(loc, "Can't connect to OneUpDrive"),
                t_in!(loc, "It runs, but doesn't answer: {why}.", why = e),
                t_in!(loc, "Restart it: `oneup stop`, then `oneup start`."),
            ));
            None
        }
        View::NotRunning | View::Connecting => None,
    };
    if let Some(s) = running {
        from_status(s, now_ms, loc, &mut out);
    } else if let Some(u) = &f.unsynced {
        out.push(unsynced(u, loc));
    }
    for folder in &f.paused_folders {
        let shown = folder.trim_matches('/');
        out.push(Item {
            path: Some(shown.to_string()),
            ..Item::new(
                "paused_folder",
                t_in!(loc, "Paused folder"),
                t_in!(loc, "/{folder}: changes there wait.", folder = shown),
                t_in!(loc, "Resume it on the Files page, or run `oneup resume --folder \"{folder}\"`.", folder = shown),
            )
        });
    }
    for c in &f.conflicts {
        let parent = c.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        out.push(Item {
            path: Some(format!("{parent}/{}", c.copy)),
            ..Item::new(
                "conflict",
                t_in!(loc, "Changed on both sides"),
                t_in!(loc, "{path} and {copy} were both kept.", path = &c.path, copy = &c.copy),
                t_in!(loc, "Review both versions in Recovery > Conflicts."),
            )
        });
    }
    for (name, at_ms) in &f.edits_not_found {
        out.push(Item {
            dismiss_code: Some(edit_code(name, *at_ms)),
            ..Item::new(
                "edit_not_found",
                t_in!(loc, "Check for an older edit in OneDrive"),
                t_in!(
                    loc,
                    "{name}: the upload finished, but repeated version-history checks could not confirm whether it replaced another cloud edit. Syncing continues.",
                    name = name.as_str()
                ),
                t_in!(loc, "On OneDrive, right-click the file and select Version history. Save any older edit you need, then dismiss this notice."),
            )
        });
    }
    if f.stale_note {
        out.push(Item::new(
            "stop_note",
            t_in!(loc, "Old stop note not deleted"),
            t_in!(loc, "OneUpDrive couldn't delete its note that this agent was stopped on purpose. It's ignored."),
            t_in!(
                loc,
                "Delete {file} when you can.",
                file = f.dir.join(crate::problem::ASKED_FILE).display().to_string()
            ),
        ));
    }
    match f.conflicts_more {
        More::Yes => out.push(Item::new(
            "more_conflicts",
            t_in!(loc, "More files changed on both sides"),
            t_in!(loc, "Only the newest {n} are listed.", n = CONFLICTS_MAX),
            t_in!(loc, "`oneup activity` lists them all (as \"keep both\")."),
        )),
        More::NotChecked => out.push(Item::new(
            "conflicts_not_checked",
            t_in!(loc, "Older conflicts not checked"),
            t_in!(
                loc,
                "Only the newest {n} conflict entries of the log were checked.",
                n = CONFLICT_PAGE * CONFLICT_PAGES
            ),
            t_in!(loc, "`oneup activity` lists them all (as \"keep both\")."),
        )),
        More::No => {}
    }
    tagged(out, f)
}

fn tagged(mut out: Vec<Item>, f: &Facts) -> Vec<Item> {
    for i in &mut out {
        i.pair.clone_from(&f.pair);
        i.data_dir.clone_from(&f.dir);
    }
    out
}

/// What a running agent's status says needs the user (what the tray shows).
fn from_status(s: &Status, now_ms: i64, loc: &Locale, out: &mut Vec<Item>) {
    if let Some(p) = &s.problem {
        let (title, detail, action) = crate::problem::shown(p, loc);
        out.push(Item::new(&p.kind, title, detail, action));
    }
    for st in &s.safety_stops {
        let notice = crate::tray::stop_notice(st, loc);
        out.push(Item {
            code: Some(st.code.clone()),
            ..Item::new(
                "safety_stop",
                notice.title,
                notice.text,
                t_in!(
                    loc,
                    "See the items on the Activity page (Safety stops). If that's what you meant, run `oneup approve {code}`.",
                    code = &st.code
                ),
            )
        });
    }
    if let Some(o) = &s.overflow
        && o.waiting
    {
        let size = crate::versions::size;
        out.push(Item {
            code: Some(o.code.clone()),
            ..Item::new(
                "version_store",
                t_in!(loc, "Version store full"),
                t_in!(
                    loc,
                    "{n} removed files ({size}) don't fit (room for {room}). They're untouched on this PC.",
                    n = o.count,
                    size = size(o.bytes),
                    room = size(o.room)
                ),
                t_in!(
                    loc,
                    "`oneup keep {code}` keeps them anyway; `oneup discard {code}` removes them without a local copy.",
                    code = &o.code
                ),
            )
        });
    }
    if s.paused.local || s.paused.remote {
        let what = match (s.paused.local, s.paused.remote) {
            (true, false) => t_in!(loc, "Changes to this PC wait; OneDrive still gets yours."),
            (false, true) => t_in!(loc, "Changes to OneDrive wait; this PC still gets OneDrive's."),
            _ => t_in!(loc, "Nothing syncs."),
        };
        let detail = match s.paused.until_ms {
            Some(u) => {
                let left = crate::tray::time_left_in(u64::try_from(u - now_ms).unwrap_or(0), loc);
                t_in!(loc, "{text} Resumes by itself in {time}.", text = what, time = left)
            }
            None => what,
        };
        out.push(Item::new(
            "paused",
            t_in!(loc, "Paused"),
            detail,
            t_in!(loc, "Resume from the icon, or run `oneup resume`."),
        ));
    }
    let net = s.network.as_ref();
    let size = crate::versions::size;
    let budget = net.and_then(|n| n.data.as_ref()).filter(|d| d.reached);
    if let Some(d) = budget {
        out.push(Item::new(
            "data_budget",
            t_in!(loc, "Data budget used up"),
            t_in!(
                loc,
                "{used} of {budget} used this month on this network; sync is paused.",
                used = size(d.up + d.down),
                budget = size(d.budget)
            ),
            t_in!(
                loc,
                "Allow {mb} MB more from the icon, or run `oneup network allow-more`.",
                mb = crate::netusage::ALLOW_MB
            ),
        ));
    } else if let Some(why) = &s.auto_pause {
        out.push(Item::new(
            "auto_paused",
            t_in!(loc, "Paused by itself"),
            format!("{}.", crate::autopause::said(why, s.auto_pause_hours.as_deref(), loc)),
            t_in!(loc, "Resumes when that ends. `oneup settings` changes when it pauses."),
        ));
    }
    if net.is_some_and(|n| n.offline) {
        out.push(Item::new(
            "working_offline",
            t_in!(loc, "Working offline"),
            t_in!(loc, "Nothing syncs over the network; changes wait."),
            t_in!(loc, "Go back online from the icon, or run `oneup offline off`."),
        ));
    }
    if let Some(w) = net.and_then(|n| n.waiting.as_ref()) {
        out.push(Item::new(
            "waiting_network",
            t_in!(loc, "{n, plural, one {Waiting: # file} other {Waiting: # files}}", n = w.count),
            t_in!(loc, "{size} in all: {why}.", size = size(w.bytes), why = w.why.as_str()),
            t_in!(
                loc,
                "`oneup offline` or `oneup network waiting` lists them; `oneup network` changes what syncs here."
            ),
        ));
    }
    if let Some(u) = &s.unsynced {
        out.push(unsynced(u, loc));
    }
    if let Some(r) = &s.retrying {
        let left = crate::tray::time_left_in(u64::try_from(r.next_ms - now_ms).unwrap_or(0), loc);
        out.push(Item::new(
            "retrying",
            t_in!(loc, "Failed: {n, plural, one {# item} other {# items}}", n = r.count),
            t_in!(loc, "Tried again in {time}.", time = left),
            t_in!(loc, "`oneup activity` says why."),
        ));
    }
    for d in s.databases.iter().filter(|d| d.why != "live") {
        out.push(Item {
            path: Some(d.path.clone()),
            ..Item::new(
                "waiting_database",
                t_in!(loc, "Database waiting: {path}", path = d.path.as_str()),
                d.detail.clone(),
                t_in!(loc, "Close the program using it, or exclude it on Files > Exclude > Databases."),
            )
        });
    }
    for d in s.databases.iter().filter(|d| d.why == "live") {
        let detail = if d.format == "outlook" {
            t_in!(loc, "Outlook writes it for as long as it runs, so it syncs only while Outlook is closed.")
        } else {
            t_in!(loc, "A virtual disk is written for as long as it's in use, so it syncs only while it isn't.")
        };
        let mut item = Item::new(
            "live_database",
            t_in!(loc, "Syncs only while closed: {path}", path = d.path.as_str()),
            detail,
            t_in!(
                loc,
                "`oneup databases --exclude \"{path}\"` excludes it; `oneup databases --keep-syncing \"{path}\"` keeps it syncing without this note.",
                path = d.path.as_str()
            ),
        );
        item.path = Some(d.path.clone());
        out.push(item);
    }
    if let Some(o) = &s.prune_offer {
        out.push(Item {
            code: Some(o.code.clone()),
            ..Item::new(
                "excluded_in_onedrive",
                t_in!(loc, "Excluded items in OneDrive"),
                t_in!(loc, "{n} items excluded by your rules are still in OneDrive.", n = o.items),
                t_in!(
                    loc,
                    "`oneup cloud prune` lists them; `--yes` removes them from OneDrive, `--keep` keeps them there."
                ),
            )
        });
    }
}

fn unsynced(u: &Unsynced, loc: &Locale) -> Item {
    Item::new(
        "unsynced",
        t_in!(loc, "Sync failure: {items}", items = crate::tray::unsynced_count(u, loc)),
        t_in!(loc, "Review the items that couldn't sync."),
        t_in!(loc, "See them on the Activity page (Sync failures), or run `oneup unsynced`."),
    )
}

/// The facts of the main data folder `main` and of each extra pair and
/// vault. Asks each running agent for its status (a short call each).
pub async fn gather(main: &Path) -> Vec<Facts> {
    // Given a pair's or vault's own data folder: that one alone, judged
    // against its main folder's agent all the same.
    if crate::vaultpair::is_child_dir(main) {
        let top = crate::vaultpair::main_dir(main);
        let main_runs = status(&top).await.is_ok();
        let same = |d: &Path| crate::test_account::same_dir(d, main);
        let found = children(&top).unwrap_or_default().into_iter().find(|(_, d, _)| same(d));
        let name = main.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut f = facts(main, Some(name)).await;
        f.expected = found.is_some_and(|(_, d, starts)| should_run(main_runs, starts, &d));
        return vec![f];
    }
    let mut all = vec![facts(main, None).await];
    let main_runs = matches!(all[0].view, View::Running(_));
    let found = children(main).unwrap_or_else(|e| {
        all[0].children_unreadable = Some(e.to_string());
        Vec::new()
    });
    for (name, dir, starts) in found {
        let mut f = facts(&dir, Some(name)).await;
        f.expected = should_run(main_runs, starts, &dir);
        all.push(f);
    }
    all
}

/// The extra pairs and vaults of `main`: name, data folder, and whether the
/// main agent starts it (`launch::start_others`: every pair; a locked vault
/// waits for its password or Windows Hello).
/// Strict: a folder that can't be read is an error, not "none", so the list
/// can say they weren't checked rather than leave them out silently.
fn children(main: &Path) -> std::io::Result<Vec<(String, PathBuf, bool)>> {
    let pairs = crate::pairs::list_strict(main)?.into_iter().map(|p| (p.name, p.dir, true));
    let vaults = crate::vaultpair::list_strict(main)?.into_iter().map(|v| (v.name, v.dir, false));
    Ok(pairs.chain(vaults).collect())
}

/// Whether the agent of the pair or vault in `dir` should be running: the
/// main agent runs, starts it, and it wasn't asked to stop since.
fn should_run(main_runs: bool, starts_with_main: bool, dir: &Path) -> bool {
    main_runs && starts_with_main && !crate::problem::asked_to_stop(dir)
}

/// Every item of every data folder of `main`, in `loc`'s language.
pub async fn list(main: &Path, loc: &Locale) -> Vec<Item> {
    let now = crate::control::now_ms();
    gather(main).await.iter().flat_map(|f| collect_in(f, now, loc)).collect()
}

async fn facts(dir: &Path, pair: Option<String>) -> Facts {
    let view = match status(dir).await {
        Ok(s) => View::Running(Box::new(s)),
        Err(ClientError::NotRunning) => match crate::problem::load_stopped(dir) {
            Some(p) => View::Stopped(Box::new(p)),
            None => View::NotRunning,
        },
        Err(e) => View::Unreachable(e.to_string()),
    };
    let set_up = !crate::settingsapi::needs_setup(dir);
    let (unsynced, (conflicts, conflicts_more), edits_not_found) =
        if set_up { from_store(dir) } else { (None, (Vec::new(), More::No), Vec::new()) };
    Facts {
        signed_in: oneup_graph::usable_sign_in(&dir.join("token.dpapi")),
        paused_folders: crate::config::paused_folders(dir),
        pair,
        dir: dir.to_path_buf(),
        view,
        set_up,
        unsynced,
        conflicts,
        conflicts_more,
        edits_not_found,
        expected: false,
        stale_note: crate::problem::stale_stop_note(dir),
        children_unreadable: None,
    }
}

async fn status(dir: &Path) -> Result<Status, ClientError> {
    oneup_ipc::connect(dir).await?.call(&Call::Status).await
}

/// What the store records: what can't sync, and the conflict copies of the
/// last [`CONFLICT_DAYS`] still in the synced folder. Unreadable: nothing
/// (the rest of the list still helps).
type StoreFacts = (Option<Unsynced>, (Vec<Conflict>, More), Vec<(String, i64)>);

fn from_store(dir: &Path) -> StoreFacts {
    let Ok(store) = crate::setup::open_store(dir, 1024) else { return (None, (Vec::new(), More::No), Vec::new()) };
    let unsynced = crate::unsynced::load(&store).ok().and_then(|r| crate::unsynced::count(&r));
    let since = crate::control::now_ms() - CONFLICT_DAYS * 24 * 3600 * 1000;
    let root = crate::sync::pairing(&store).ok().map(|p| p.local);
    let conflicts = conflicts(&store, since, CONFLICTS_MAX, |c| root.as_deref().is_none_or(|r| copy_exists(r, c)));
    let edits = store.read(oneup_exec::rescues_given_up).unwrap_or_default();
    let dismissed = store.read(dismissed_edits).unwrap_or_default();
    (unsynced, conflicts, edits.into_iter().filter(|(name, at)| !dismissed.contains(&edit_code(name, *at))).collect())
}

/// UI acknowledgments do not alter the executor's rescue records.
const DISMISSED_EDITS: &str = "ui.dismissed_edits";
const DISMISSED_MAX: usize = 1024;

fn edit_code(name: &str, at_ms: i64) -> String {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    hash.update(at_ms.to_le_bytes());
    hash.update(name.as_bytes());
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn dismissed_edits(o: &oneup_store::Ops<'_>) -> oneup_store::Result<Vec<String>> {
    Ok(o.meta_get(DISMISSED_EDITS)?.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default())
}

fn dismiss_edit_in(store: &mut oneup_store::Store, code: &str) -> oneup_store::Result<bool> {
    store.write(|o| {
        let current: Vec<_> =
            oneup_exec::rescues_given_up(o)?.into_iter().map(|(name, at)| edit_code(&name, at)).collect();
        if !current.iter().any(|c| c == code) {
            return Ok(false);
        }
        let mut dismissed = dismissed_edits(o)?;
        // Drop acknowledgments once the executor expires their incidents.
        dismissed.retain(|c| current.contains(c));
        if !dismissed.iter().any(|c| c == code) {
            if dismissed.len() >= DISMISSED_MAX {
                return Ok(false);
            }
            dismissed.push(code.to_string());
        }
        o.meta_set(DISMISSED_EDITS, &json!(dismissed).to_string())?;
        Ok(true)
    })
}

/// Acknowledge a completed check in a configured data folder. The host
/// validates the folder against its own list before calling this.
pub fn dismiss_edit(dir: &Path, code: &str) -> anyhow::Result<()> {
    let mut store = crate::setup::open_store(dir, 1024)?;
    anyhow::ensure!(
        dismiss_edit_in(&mut store, code)?,
        "This notice has changed or the dismissal limit was reached. Refresh Activity."
    );
    Ok(())
}

/// The newest `max` conflict copies logged since `since_ms` that are
/// `still_there`, and whether there are more: the log is read a page at a
/// time until one more than `max` is found or it ends, at most
/// [`CONFLICT_PAGES`] pages (stopping there: [`More::NotChecked`]). A log
/// that can't be read gives none.
fn conflicts(
    store: &oneup_store::Store,
    since_ms: i64,
    max: usize,
    still_there: impl Fn(&Conflict) -> bool,
) -> (Vec<Conflict>, More) {
    let mut found = Vec::new();
    let mut before = None;
    for _ in 0..CONFLICT_PAGES {
        let read = store.read(|o| o.activity_done(crate::sync::CONFLICT_ACTION, since_ms, before, CONFLICT_PAGE));
        let Ok(page) = read else { return (found, More::No) };
        let last = page.len() < CONFLICT_PAGE;
        for e in page {
            before = Some(e.seq);
            let Some(copy) = crate::sync::conflict_copy_name(&e.detail).map(str::to_string) else { continue };
            let c = Conflict { path: e.path, copy, at_ms: e.at_ms };
            if still_there(&c) {
                if found.len() == max {
                    return (found, More::Yes);
                }
                found.push(c);
            }
        }
        if last {
            return (found, More::No);
        }
    }
    (found, More::NotChecked)
}

/// Whether the conflict copy is still in the synced folder `root`. Looks
/// at the name only (no data access, so a placeholder isn't downloaded).
fn copy_exists(root: &Path, c: &Conflict) -> bool {
    let mut p = root.to_path_buf();
    let parts: Vec<&str> = c.path.split('/').filter(|s| !s.is_empty()).collect();
    let Some((_, folders)) = parts.split_last() else { return false };
    folders.iter().for_each(|f| p.push(f));
    p.push(&c.copy);
    std::fs::symlink_metadata(&p).is_ok()
}

/// `oneup problems`: the list, as text or JSON.
pub async fn show(main: &Path, as_json: bool) -> anyhow::Result<()> {
    // Text in the user's language; JSON the same everywhere, for scripts.
    let loc = if as_json { Locale::english() } else { crate::l10n::current().clone() };
    let items = list(main, &loc).await;
    if as_json {
        let all: Vec<Value> = items.iter().map(Item::to_json).collect();
        // Also items of their own; here for scripts that only look for these.
        let kind = |k: &str| items.iter().any(|i| i.kind == k);
        let out = json!({
            "problems": all,
            "more_conflicts": kind("more_conflicts"),
            "conflicts_not_checked": kind("conflicts_not_checked"),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if items.is_empty() {
        println!("{}", t_in!(loc, "Nothing needs your attention."));
        return Ok(());
    }
    // Headings only when extra pairs or vaults have something too.
    let headed = items.iter().any(|i| i.pair.is_some());
    let mut pair: Option<&Option<String>> = None;
    for i in &items {
        if headed && pair != Some(&i.pair) {
            pair = Some(&i.pair);
            match &i.pair {
                Some(name) => println!(
                    "{}",
                    t_in!(
                        loc,
                        "{name} (commands take --data-dir \"{dir}\"):",
                        name = name,
                        dir = i.data_dir.display().to_string()
                    )
                ),
                None => println!("{}", t_in!(loc, "Main folder:")),
            }
        }
        println!("  {}", i.title);
        println!("    {}", i.detail);
        println!("    {}", i.action);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oneup_ipc::{Activity, Overflow, PauseState, Retrying, SafetyStop};

    fn status() -> Status {
        Status {
            version: "0".into(),
            rev: 1,
            local: String::new(),
            remote: String::new(),
            activity: Activity::Idle,
            paused: PauseState::default(),
            push: true,
            checked_ms: None,
            last: None,
            safety_stops: Vec::new(),
            overflow: None,
            problem: None,
            auto_pause: None,
            auto_pause_hours: None,
            prune_offer: None,
            progress: None,
            unsynced: None,
            retrying: None,
            databases: Vec::new(),
            databases_more: 0,
            network: None,
        }
    }

    fn facts(view: View) -> Facts {
        Facts {
            pair: None,
            dir: PathBuf::new(),
            view,
            set_up: true,
            signed_in: true,
            paused_folders: Vec::new(),
            unsynced: None,
            conflicts: Vec::new(),
            conflicts_more: More::No,
            edits_not_found: Vec::new(),
            expected: false,
            stale_note: false,
            children_unreadable: None,
        }
    }

    fn kinds(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.kind.as_str()).collect()
    }

    /// An edit an upload may have gone over that was looked for until
    /// given up is listed, by name.
    #[test]
    fn an_edit_not_found_in_the_version_history_is_listed() {
        let f = Facts { edits_not_found: vec![("notes.txt".into(), 123)], ..facts(View::NotRunning) };
        let items = collect(&f, 0);
        let item = items.iter().find(|i| i.kind == "edit_not_found").expect("listed");
        assert!(item.detail.starts_with("notes.txt: "), "{}", item.detail);
    }

    fn rescue_record(name: &str, at_ms: i64) -> String {
        json!({"id":"r1", "mark":{"id":"v1","modified_ms":1,"size":3},
            "theirs":null, "parent":0, "to":name, "name":name, "etag":"old",
            "ours_etag":"new", "ours":null, "tries":20, "given_up_ms":at_ms})
        .to_string()
    }

    #[test]
    fn dismissal_survives_reopen_and_only_hides_the_reviewed_incident() {
        let dir = std::env::temp_dir().join(format!(
            "oneup-dismiss-edit-{}-{}",
            std::process::id(),
            crate::control::now_ms()
        ));
        let key = "exec.rescue.r1.v1";
        let record = rescue_record("notes.txt", 123);
        {
            let mut store = crate::setup::open_store(&dir, 1024).expect("store");
            store.write(|o| o.meta_set(key, &record)).expect("incident");
        }
        let code = edit_code("notes.txt", 123);
        assert_eq!(from_store(&dir).2, [("notes.txt".into(), 123)]);
        dismiss_edit(&dir, &code).expect("dismiss");
        dismiss_edit(&dir, &code).expect("idempotent");
        assert!(from_store(&dir).2.is_empty());
        {
            let mut store = crate::setup::open_store(&dir, 1024).expect("reopen");
            assert_eq!(store.read(|o| o.meta_get(key)).expect("record"), Some(record));
            // An incident for the same file at a later time needs its own review.
            store.write(|o| o.meta_set(key, &rescue_record("notes.txt", 456))).expect("new incident");
            assert!(!dismiss_edit_in(&mut store, &code).expect("stale code"));
        }
        assert_eq!(from_store(&dir).2, [("notes.txt".into(), 456)]);
        dismiss_edit(&dir, &edit_code("notes.txt", 456)).expect("review new incident");
        {
            let store = crate::setup::open_store(&dir, 1024).expect("reopen");
            assert_eq!(
                store.read(dismissed_edits).expect("acknowledgments"),
                [edit_code("notes.txt", 456)],
                "expired acknowledgment pruned"
            );
        }
        std::fs::remove_dir_all(&dir).expect("remove test folder");
    }

    #[test]
    fn an_agent_up_to_date_with_nothing_waiting_lists_nothing() {
        assert!(collect(&facts(View::Running(Box::new(status()))), 0).is_empty());
    }

    /// Everything a running agent's status says needs the user, most
    /// pressing first, with the codes answers take.
    #[test]
    fn what_the_status_says_needs_the_user_is_listed_with_its_codes() {
        let mut s = status();
        s.problem = Some(crate::problem::cloud_full(0, None, 60_000));
        s.safety_stops.push(SafetyStop {
            kind: "mass".into(),
            side: "local".into(),
            count: 12,
            at_least: false,
            recent: 0,
            synced_items: 100,
            code: "00000000000000ab".into(),
        });
        s.overflow =
            Some(Overflow { count: 3, bytes: 5 << 20, room: 1 << 20, code: "00000000000000cd".into(), waiting: true });
        s.paused = PauseState { local: true, remote: false, until_ms: Some(30 * 60_000) };
        s.auto_pause = Some("battery saver is on".into());
        s.unsynced = Some(Unsynced { count: 4, more: false });
        s.retrying = Some(Retrying { count: 2, next_ms: 60_000 });
        // Both a waiting database and a warning must be visible.
        let note = |why: &str| oneup_ipc::DatabaseNote {
            path: "/Mail/archive.pst".into(),
            format: "outlook".into(),
            why: why.into(),
            programs: vec!["OUTLOOK.EXE".into()],
            direction: Some("up".into()),
            detail: String::new(),
        };
        s.databases = vec![note("open"), note("live")];
        let mut f = facts(View::Running(Box::new(s)));
        f.paused_folders = vec!["Videos".into()];
        f.conflicts = vec![Conflict { path: "/docs/a.txt".into(), copy: "a (1).txt".into(), at_ms: 0 }];
        // The store's record isn't used while the agent runs: its status
        // has the same, fresher.
        f.unsynced = Some(Unsynced { count: 99, more: true });
        let items = collect(&f, 0);
        assert_eq!(
            kinds(&items),
            [
                "cloud-full",
                "safety_stop",
                "version_store",
                "paused",
                "auto_paused",
                "unsynced",
                "retrying",
                "waiting_database",
                "live_database",
                "paused_folder",
                "conflict"
            ]
        );
        assert!(items[8].action.contains("oneup databases --exclude \"/Mail/archive.pst\""), "{}", items[8].action);
        assert_eq!(items[1].code.as_deref(), Some("00000000000000ab"));
        assert!(items[1].action.contains("oneup approve 00000000000000ab"), "{}", items[1].action);
        assert!(items[2].action.contains("oneup keep 00000000000000cd"));
        assert!(items[3].detail.contains("this PC") && items[3].detail.contains("30 min"), "{}", items[3].detail);
        assert_eq!(items[5].title, "Sync failure: 4 items");
        assert!(items[9].action.contains("oneup resume --folder \"Videos\""));
        assert!(items[10].detail.contains("/docs/a.txt") && items[10].detail.contains("a (1).txt"));
        assert!(items.iter().all(|i| i.pair.is_none()));
    }

    /// The network's part: a used-up budget (instead of the pause it
    /// makes), working offline, and what waits for another network.
    #[test]
    fn a_used_up_budget_working_offline_and_what_waits_are_listed() {
        let mut s = status();
        s.auto_pause = Some("data budget reached on Phone".into());
        s.network = Some(oneup_ipc::NetStatus {
            offline: true,
            data: Some(oneup_ipc::DataUse { month: "2026-10".into(), up: 1, down: 2, budget: 3, reached: true }),
            waiting: Some(oneup_ipc::NetWaiting { count: 2, bytes: 5 << 20, why: "working offline".into() }),
            ..oneup_ipc::NetStatus::default()
        });
        let items = collect(&facts(View::Running(Box::new(s))), 0);
        assert_eq!(kinds(&items), ["data_budget", "working_offline", "waiting_network"]);
        assert!(items[0].action.contains("allow-more"));
    }

    /// Without a running agent: why it stopped, or that it isn't running,
    /// and the store's record of what can't sync.
    #[test]
    fn without_an_agent_its_state_and_the_stores_record_are_listed() {
        let mut f = facts(View::NotRunning);
        f.unsynced = Some(Unsynced { count: 1, more: false });
        assert_eq!(kinds(&collect(&f, 0)), ["not_running", "unsynced"]);
        let stopped = crate::problem::describe(&anyhow::anyhow!(crate::sync::Halted("moved".into())), None, 0, None);
        f.view = View::Stopped(Box::new(stopped));
        let items = collect(&f, 0);
        assert_eq!(kinds(&items), ["stopped", "unsynced"]);
        assert!(items[0].title.starts_with("Stopped: ") && items[0].action.contains("oneup start"));
        f.view = View::Unreachable("pipe busy".into());
        assert_eq!(kinds(&collect(&f, 0)), ["unreachable", "unsynced"]);
    }

    /// An extra pair or vault that isn't running: a problem when it should
    /// be (the main agent runs and the extra pair wasn't asked to stop), not
    /// when it was stopped on purpose or is a locked vault. Its items carry its name.
    #[test]
    fn a_pair_not_running_is_a_problem_only_when_it_should_be() {
        let mut f = facts(View::NotRunning);
        f.pair = Some("Photos".into());
        f.signed_in = false;
        assert!(collect(&f, 0).is_empty(), "stopped on purpose; a pair uses the main folder's sign-in");
        f.paused_folders = vec!["/Raw/".into()];
        let items = collect(&f, 0);
        assert_eq!(kinds(&items), ["paused_folder"]);
        assert_eq!(items[0].pair.as_deref(), Some("Photos"));
        assert_eq!(items[0].detail, "/Raw: changes there wait.");
        f.expected = true;
        f.dir = PathBuf::from("pairs").join("Photos");
        let items = collect(&f, 0);
        assert_eq!(kinds(&items), ["not_running", "paused_folder"]);
        assert!(items[0].action.contains("--data-dir") && items[0].action.contains("start"), "{}", items[0].action);
    }

    /// An extra pair or vault without its records (its database gone, or
    /// never paired) that should run is still listed: not running, or why
    /// it stopped. Only the main folder stops at "nothing to sync yet".
    #[test]
    fn a_pair_without_its_records_that_should_run_is_still_listed() {
        let mut f = facts(View::NotRunning);
        f.pair = Some("Photos".into());
        f.set_up = false;
        assert!(collect(&f, 0).is_empty(), "stopped on purpose");
        f.expected = true;
        assert_eq!(kinds(&collect(&f, 0)), ["not_running"]);
        let stopped = crate::problem::describe(&anyhow::anyhow!(crate::sync::NotPaired), None, 0, None);
        f.view = View::Stopped(Box::new(stopped));
        let items = collect(&f, 0);
        assert_eq!(kinds(&items), ["stopped"]);
        assert_eq!(items[0].title, "Stopped: Nothing to sync yet");
    }

    /// Stopped, then a start asked for that fails (here, nothing runs after
    /// it): the stop no longer counts, so the pair is listed. A note that
    /// can't be removed fails the start instead of hiding the pair.
    #[tokio::test]
    async fn a_pair_whose_start_failed_after_a_stop_is_listed() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let main = std::env::temp_dir().join(format!("oneup-problems-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&main);
        let dir = main.join(crate::pairs::PAIRS).join("Photos");
        std::fs::create_dir_all(&dir).unwrap_or_default();
        std::fs::write(dir.join(crate::pairs::MARKER), "/Photos").unwrap_or_default();
        crate::problem::note_asked_to_stop(&dir).unwrap_or_default();
        assert!(!should_run(true, true, &dir), "stopped on purpose");
        // The launcher's first step; whatever happens next, it counts.
        crate::problem::start_requested(&dir).unwrap_or_default();
        assert!(should_run(true, true, &dir));
        let mut all = gather(&main).await;
        all[1].expected = should_run(true, true, &dir);
        assert_eq!(kinds(&collect(&all[1], 0)), ["not_running"]);
        // Asked about the pair's own data folder: judged by its main
        // folder's agent, which doesn't run here.
        let alone = gather(&dir).await;
        assert_eq!((alone.len(), alone[0].pair.as_deref(), alone[0].expected), (1, Some("Photos"), false));
        // Removing the note fails (held open, not shared for deleting):
        // the start fails with it, rather than leave a stale stop.
        crate::problem::note_asked_to_stop(&dir).unwrap_or_default();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join(crate::problem::ASKED_FILE))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(crate::problem::start_requested(&dir).is_err());
        assert!(crate::launch::start_agent(&dir).is_err());
        drop(held);
        let _ = std::fs::remove_dir_all(&main);
    }

    /// A stop note the agent's last start couldn't delete is older than
    /// that start: it no longer counts, and the list says it's there.
    #[tokio::test]
    async fn a_stop_note_older_than_the_last_start_doesnt_count() {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("oneup-problems-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_default();
        let at = |f: &str, t: SystemTime| {
            let file = std::fs::OpenOptions::new().write(true).open(dir.join(f)).unwrap_or_else(|e| panic!("{e}"));
            file.set_modified(t).unwrap_or_else(|e| panic!("{e}"));
        };
        let t0 = SystemTime::now() - Duration::from_secs(60);
        // The name a stopped agent left behind (it reads as not running).
        let gone = format!(r"\\.\pipe\oneupdrive-{}", "0".repeat(32));
        std::fs::write(dir.join(oneup_ipc::PIPE_FILE), gone).unwrap_or_default();
        at(oneup_ipc::PIPE_FILE, t0);
        crate::problem::note_asked_to_stop(&dir).unwrap_or_default();
        // Started, then asked to stop: it counts.
        assert!(crate::problem::asked_to_stop(&dir) && !crate::problem::stale_stop_note(&dir));
        // Started again since, without deleting it: left over.
        at(crate::problem::ASKED_FILE, t0 - Duration::from_secs(30));
        assert!(!crate::problem::asked_to_stop(&dir) && crate::problem::stale_stop_note(&dir));
        assert!(should_run(true, true, &dir), "a pair it would have hidden is listed again");
        let f = super::facts(&dir, Some("Photos".into())).await;
        let items = collect(&Facts { expected: true, ..f }, 0);
        assert!(kinds(&items).contains(&"stop_note") && kinds(&items).contains(&"not_running"), "{items:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pairs folder that can't be read hides no pair silently: the main
    /// folder says the others weren't checked.
    #[tokio::test]
    async fn an_unreadable_pairs_folder_is_told() {
        let main = std::env::temp_dir().join(format!("oneup-problems-unreadable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&main);
        std::fs::create_dir_all(&main).unwrap_or_default();
        // A file where the folder should be: listing it fails.
        std::fs::write(main.join(crate::pairs::PAIRS), b"not a folder").unwrap_or_default();
        assert!(children(&main).is_err());
        let all = gather(&main).await;
        assert_eq!(all.len(), 1);
        assert!(all[0].children_unreadable.is_some());
        let mut f = all[0].clone();
        f.set_up = true;
        let items = collect(&f, 0);
        assert_eq!(items[0].kind, "records");
        assert_eq!(items[0].title, "Other folders not checked");
        let _ = std::fs::remove_dir_all(&main);
    }

    /// Which extra pairs and vaults should be running, from the data
    /// folders: an extra pair whose agent wasn't asked to stop; vaults always
    /// wait for explicit unlocking; none while the
    /// main agent isn't running (starting it starts them).
    #[tokio::test]
    async fn which_pairs_and_vaults_should_be_running() {
        let main = std::env::temp_dir().join(format!("oneup-problems-pairs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&main);
        let child = |kind: &str, name: &str, marker: &str| {
            let d = main.join(kind).join(name);
            std::fs::create_dir_all(&d).unwrap_or_default();
            std::fs::write(d.join(marker), "/x").unwrap_or_default();
            d
        };
        let pair = child(crate::pairs::PAIRS, "Photos", crate::pairs::MARKER);
        let stopped = child(crate::pairs::PAIRS, "Stopped", crate::pairs::MARKER);
        crate::problem::note_asked_to_stop(&stopped).unwrap_or_default();
        let remembered = child(crate::vaultpair::VAULTS, "Kept", crate::vaultpair::MARKER);
        std::fs::write(remembered.join("vault-key.dpapi"), b"k").unwrap_or_default();
        child(crate::vaultpair::VAULTS, "Locked", crate::vaultpair::MARKER);
        let should = |main_runs: bool| -> Vec<String> {
            children(&main)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, d, starts)| should_run(main_runs, *starts, d))
                .map(|c| c.0)
                .collect()
        };
        assert_eq!(should(true), ["Photos"], "neither stopped pairs nor vaults start automatically");
        assert!(should(false).is_empty(), "none while the main agent isn't running");
        let all = gather(&main).await;
        assert_eq!(all.len(), 5, "the main folder, two pairs and two vaults");
        assert!(all.iter().all(|f| !f.expected), "no agent runs here");
        // Starting again clears the note.
        crate::problem::clear_stopped(&stopped);
        assert_eq!(should(true), ["Photos", "Stopped"]);
        assert_eq!(pair.file_name(), Some(std::ffi::OsStr::new("Photos")));
        assert!(remembered.join("vault-key.dpapi").exists());
        let _ = std::fs::remove_dir_all(&main);
    }

    /// Conflict copies deleted since don't hide older ones still there:
    /// the log is read page after page, up to the limit, and what's left
    /// over is told.
    #[test]
    fn deleted_conflict_copies_dont_hide_older_ones_and_the_rest_is_told() {
        let mut store = oneup_store::Store::open_in_memory().expect("store");
        let entry = |n: usize| oneup_store::ActivityEntry {
            seq: 0,
            at_ms: n as i64,
            outcome: oneup_store::ActivityOutcome::Done,
            action: crate::sync::CONFLICT_ACTION.into(),
            path: format!("/f{n:04}.txt"),
            detail: format!("-> f{n:04} (1).txt; changed on both sides"),
        };
        // Oldest first: 0..250. The newest 150 (100..250) were deleted.
        let all: Vec<_> = (0..250).map(entry).collect();
        store.write(|o| o.activity_add(&all)).expect("log");
        let there = |c: &Conflict| c.path.as_str() < "/f0100.txt";
        let (found, more) = conflicts(&store, 0, 10, there);
        assert_eq!(found.len(), 10);
        assert_eq!(found[0].path, "/f0099.txt", "the newest still there, past a page of deleted ones");
        assert_eq!(more, More::Yes, "more still there");
        let (found, more) = conflicts(&store, 0, 100, there);
        assert_eq!((found.len(), more), (100, More::No), "exactly all of them");
        // A log of more than the pages read, every copy in them deleted:
        // not "more", but "not checked".
        let many: Vec<_> = (250..250 + CONFLICT_PAGE * CONFLICT_PAGES).map(entry).collect();
        store.write(|o| o.activity_add(&many)).expect("log");
        let (found, more) = conflicts(&store, 0, 100, there);
        assert_eq!((found.len(), more), (0, More::NotChecked));
        let mut f = facts(View::Running(Box::new(status())));
        f.conflicts_more = More::Yes;
        assert_eq!(kinds(&collect(&f, 0)), ["more_conflicts"]);
        f.conflicts_more = More::NotChecked;
        let items = collect(&f, 0);
        assert_eq!(kinds(&items), ["conflicts_not_checked"]);
        assert_eq!(items[0].title, "Older conflicts not checked");
    }

    #[test]
    fn nothing_set_up_or_not_signed_in_comes_first() {
        let mut f = facts(View::NotRunning);
        f.set_up = false;
        f.paused_folders = vec!["x".into()];
        assert_eq!(kinds(&collect(&f, 0)), ["setup"]);
        f.set_up = true;
        f.signed_in = false;
        assert_eq!(kinds(&collect(&f, 0)), ["signed_out", "not_running", "paused_folder"]);
    }

    #[test]
    fn the_list_is_said_in_the_readers_language_and_json_stays_english() {
        let de = r#"{
            "Not signed in": "Nicht angemeldet",
            "Paused folder": "Pausierter Ordner",
            "/{folder}: changes there wait.": "/{folder}: Änderungen dort warten.",
            "Stopped: {what}": "Angehalten: {what}",
            "OneDrive is full": "OneDrive ist voll",
            "Uploads wait until there's room in OneDrive. Downloads go on.": "Uploads warten auf Platz."
        }"#;
        let loc =
            Locale::with_catalogue("de", de, "de-DE", crate::l10n::Numbers::new(",", ".", "3;0")).expect("catalogue");
        let mut f = facts(View::Stopped(Box::new(crate::problem::cloud_full(0, None, 0))));
        f.signed_in = false;
        f.paused_folders = vec!["Fotos".into()];
        let shown = collect_in(&f, 0, &loc);
        assert_eq!(kinds(&shown), ["signed_out", "stopped", "paused_folder"]);
        assert_eq!(shown[0].title, "Nicht angemeldet");
        // The agent's own words (kept in English) are said in German too.
        assert_eq!(shown[1].title, "Angehalten: OneDrive ist voll");
        assert_eq!(shown[1].detail, "Uploads warten auf Platz.");
        assert_eq!(
            (shown[2].title.as_str(), shown[2].detail.as_str()),
            ("Pausierter Ordner", "/Fotos: Änderungen dort warten.")
        );
        // Untranslated text stays English rather than missing.
        assert_eq!(shown[0].action, "Open Settings > Accounts and select Sign in, or run `oneup login`.");
        // What `--json` gives: English, the same kinds.
        let json = collect(&f, 0);
        assert_eq!(kinds(&json), kinds(&shown));
        assert_eq!(json[0].title, "Not signed in");
        assert_eq!(json[1].title, "Stopped: OneDrive is full");
    }

    #[test]
    fn items_become_json_with_their_codes() {
        let i = Item { code: Some("ab".into()), ..Item::new("safety_stop", "t", "d", "a") };
        assert_eq!(
            i.to_json(),
            json!({
                "pair": null,
                "kind": "safety_stop",
                "path": null,
                "title": "t",
                "detail": "d",
                "action": "a",
                "code": "ab",
                "dismiss_code": null,
                "data_dir": "",
            })
        );
    }

    /// The data folder's own records, read without an agent: what can't
    /// sync, paused folders, and conflict copies still there.
    #[tokio::test]
    async fn a_data_folders_records_are_read_without_an_agent() {
        let dir = std::env::temp_dir().join(format!("oneup-problems-data-{}", std::process::id()));
        let synced = dir.join("synced");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(synced.join("docs")).unwrap_or_default();
        std::fs::write(dir.join("token.dpapi"), b"x").unwrap_or_default();
        std::fs::write(
            dir.join("config.toml"),
            "[pause]
folders = [\"Videos\"]
",
        )
        .unwrap_or_default();
        std::fs::write(synced.join("docs").join("a (1).txt"), b"x").unwrap_or_default();
        {
            let mut store = crate::setup::open_store(&dir, 1024).expect("store");
            let entry = |path: &str, copy: &str| oneup_store::ActivityEntry {
                seq: 0,
                at_ms: crate::control::now_ms(),
                outcome: oneup_store::ActivityOutcome::Done,
                action: crate::sync::CONFLICT_ACTION.into(),
                path: path.into(),
                detail: format!("-> {copy}; changed on both sides"),
            };
            store
                .write(|o| {
                    o.meta_set(crate::sync::KEY_LOCAL, &synced.to_string_lossy())?;
                    o.meta_set(crate::sync::KEY_REMOTE, "/")?;
                    // One copy still there, one deleted since.
                    o.activity_add(&[entry("/docs/a.txt", "a (1).txt"), entry("/b.txt", "b (1).txt")])
                })
                .expect("write");
            crate::unsynced::update(
                &mut store,
                &synced,
                &oneup_rules::RuleSet::new(&[] as &[&str], &[] as &[&str]).expect("rules"),
                [("/gone.txt".to_string(), crate::unsynced::Why::GoneHere)],
                [],
                false,
            )
            .expect("unsynced");
        }
        let all = gather(&dir).await;
        assert_eq!(all.len(), 1);
        let items = collect(&all[0], crate::control::now_ms());
        assert_eq!(kinds(&items), ["not_running", "unsynced", "paused_folder", "conflict"]);
        assert!(items[3].detail.starts_with("/docs/a.txt "), "{}", items[3].detail);
        assert_eq!(items[3].to_json()["path"], "/docs/a (1).txt");
        assert!(items.iter().all(|i| i.data_dir == dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A conflict copy counts only while it's still there, found by name
    /// in the original's folder.
    #[test]
    fn a_conflict_copy_counts_while_it_is_there() {
        let root = std::env::temp_dir().join(format!("oneup-problems-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs")).unwrap_or_default();
        let c = Conflict { path: "/docs/a.txt".into(), copy: "a (1).txt".into(), at_ms: 0 };
        assert!(!copy_exists(&root, &c));
        std::fs::write(root.join("docs").join("a (1).txt"), b"x").unwrap_or_default();
        assert!(copy_exists(&root, &c));
        let _ = std::fs::remove_dir_all(&root);
    }
}
