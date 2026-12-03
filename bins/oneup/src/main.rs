//! `oneup`: OneUpDrive's command-line tool.
//!
//! Signing in, folder pairs and sync, the agent's controls, rules, Files
//! On-Demand, vaults and the developer commands. Everything that changes
//! user content goes through the shared engine (`oneup_app::sync`), the
//! safety gate and the effects layer; the read-only commands (`mirror`,
//! `scan`, `plan`, `verify`, `explain`) change nothing outside OneUpDrive's
//! own data folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use oneup_graph::auth::{READ_WRITE_ALL_SCOPE, READ_WRITE_SCOPE};
use oneup_graph::{Aimd, Auth, DpapiFileStore, Graph};
use oneup_remote::{Config, Mirror, Phase, SplitHint};
use oneup_rules::ExcludeSet;
use oneup_store::Store;

mod activity;
mod agent;
mod cloud_check;
mod cloud_prune;
mod databases_cmd;
mod dev_remote;
mod duplicates_cmd;
mod find;
mod hooks_cmd;
mod migrate;
mod netcmd;
mod org_check;
mod pair;
mod rules;
mod settings;
mod shellverb;
mod unsynced_cmd;
mod upload_bench;
mod vault;

use oneup_app::setup::DirLock;
use oneup_app::{organization, setup, sync, test_account, versions};

/// `oneup rules` options that change the rules: each of --exclude-path,
/// --include-path and --suggest does one thing, so combining them with
/// these is refused rather than one of them silently ignored.
const RULE_CHANGES: [&str; 8] = ["cloud", "on", "off", "add", "remove", "pin", "unpin", "allow_downloads"];

#[derive(Parser)]
#[command(name = "oneup", version, about = "OneUpDrive: a lightweight, careful OneDrive client (beta)")]
struct Cli {
    /// Where OneUpDrive keeps its state [default: %LOCALAPPDATA%\OneUpDrive]
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// App registration client ID
    #[arg(long, global = true, env = "ONEUP_CLIENT_ID", hide_env_values = true)]
    client_id: Option<String>,
    /// More log output (-v, -vv)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in with your Microsoft account (opens your browser)
    Login(LoginArgs),
    /// Browse a signed-in work account's drives, libraries and folders
    Organization {
        #[command(subcommand)]
        cmd: OrganizationCmd,
    },
    /// Sign out and forget the stored credentials
    Logout,
    /// Build or update the local mirror of your OneDrive's file list (read-only)
    Mirror(MirrorArgs),
    /// Record the file list of a folder on this PC (read-only; never opens or downloads files)
    Scan(ScanArgs),
    /// Bring the last folder scan up to date from the drive's change journal (read-only; no rescan)
    Observe(ProfileArg),
    /// Compare the scanned folder with your OneDrive and report what a sync would do (changes nothing)
    Plan(PlanArgs),
    /// Show what the background agent is doing, and what the local mirror and the last scan contain
    Status(ProfileArg),
    /// Review and change initial one-sided file choices
    SetupFiles {
        #[arg(long, default_value="local", value_parser=["local","cloud","missing"])]
        side: String,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long, value_enum, requires = "path")]
        sync: Option<Toggle>,
        /// Record that a missing online-only item is no longer needed
        #[arg(long, requires = "path", conflicts_with = "sync")]
        acknowledge: bool,
        /// Rebuild the missing-item report from the current checked metadata
        #[arg(long)]
        refresh: bool,
    },
    /// Review, import or publish portable settings in OneDrive
    SharedSettings {
        #[arg(default_value="review", value_parser=["review","import","publish","disable"])]
        action: String,
        #[arg(long)]
        code: Option<String>,
        /// Publish future local changes automatically
        #[arg(long)]
        automatic: bool,
    },
    /// List everything that needs your attention: failures, pauses and safety stops
    Problems {
        /// As JSON, for scripts
        #[arg(long)]
        json: bool,
    },
    /// Pause the background agent (oneupd): nothing syncs until `oneup resume`
    /// (or the time given with --for). Kept if oneupd restarts
    Pause {
        /// Pause only this folder (and everything in it), until
        /// `oneup resume --folder` (saved in config.toml; the agent needn't run)
        #[arg(long, value_name = "PATH", conflicts_with_all = ["only", "for_minutes"])]
        folder: Option<String>,
        /// Pause only one direction: `local` (changes to this PC) or `remote`
        /// (changes to OneDrive)
        #[arg(long, value_enum)]
        only: Option<DirectionArg>,
        /// Resume by itself after this long (e.g. 30m, 2h, 1d)
        #[arg(long = "for", value_name = "DURATION", value_parser = agent::parse_minutes)]
        for_minutes: Option<u64>,
    },
    /// Resume the background agent after `oneup pause`
    Resume {
        /// Resume a folder paused with `oneup pause --folder`
        #[arg(long, value_name = "PATH", conflicts_with = "only")]
        folder: Option<String>,
        /// Resume only one direction (`local` or `remote`)
        #[arg(long, value_enum)]
        only: Option<DirectionArg>,
    },
    /// Go ahead with a batch that tripped the background agent's safety stop
    /// (the code it showed; see `oneup status`)
    Approve {
        #[arg(value_parser = parse_code)]
        code: u64,
    },
    /// Keep a batch of removed files in the version store although it doesn't
    /// fit (the code the background agent showed)
    Keep {
        #[arg(value_parser = parse_code)]
        code: u64,
    },
    /// Remove a batch of files that doesn't fit in the version store from
    /// this PC without a local copy (the code the background agent showed)
    Discard {
        #[arg(value_parser = parse_code)]
        code: u64,
    },
    /// Have the background agent check both sides for changes now; with a
    /// path, transfer what's there before anything else
    SyncNow {
        /// A file or folder (full path, or inside the synced folder)
        path: Option<String>,
    },
    /// Start the background agent (oneupd) without a window; its output goes
    /// to oneupd.log in the data folder
    Start,
    /// Stop the background agent after its current step
    Stop,
    /// Show OneUpDrive's icon in the notification area (`oneup start` shows it
    /// too, unless `oneup settings --tray-icon off`)
    Tray,
    /// Start the background agent when you sign in to Windows: `on` or `off`
    /// (without either, shows whether it does)
    Autostart {
        #[arg(value_enum)]
        state: Option<Toggle>,
    },
    /// Show or change what syncs: presets, your own rules (config.toml)
    #[command(group(clap::ArgGroup::new("yes_for").multiple(true).args(["exclude_path", "pin", "unpin"])))]
    Rules {
        /// What happens to OneDrive's copies of excluded items (excluding
        /// always stops uploads): pull (the default: bring them and their
        /// changes here), keep (leave them alone, not brought here) or prune
        /// (bring them here, then remove them there automatically)
        #[arg(long, value_name = "MODE")]
        cloud: Option<String>,
        /// Turn a preset on (dev, temp, os-junk)
        #[arg(long, value_name = "PRESET")]
        on: Vec<String>,
        /// Turn a preset off
        #[arg(long, value_name = "PRESET")]
        off: Vec<String>,
        /// Add a rule, gitignore style, relative to the synced folder (e.g. "*.iso", "/Downloads/")
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        add: Vec<String>,
        /// Remove one of your rules
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        remove: Vec<String>,
        /// Add a pin rule: with Files On-Demand, matching files and folders
        /// are always kept on this PC (e.g. "*.psd", "/Work/")
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        pin: Vec<String>,
        /// Remove a pin rule
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        unpin: Vec<String>,
        /// Let pin rules download what they're waiting for (past what you
        /// approved when you added them)
        #[arg(long)]
        allow_downloads: bool,
        /// Exclude this file or folder (a full path, or one inside the synced
        /// folder): shows what stops syncing; --yes to do it
        #[arg(long, value_name = "PATH", conflicts_with_all = RULE_CHANGES)]
        exclude_path: Option<String>,
        /// Sync this excluded file or folder again
        #[arg(long, value_name = "PATH", conflicts_with_all = ["cloud", "on", "off", "add", "remove", "pin", "unpin", "allow_downloads", "exclude_path", "yes"])]
        include_path: Option<String>,
        /// With --exclude-path: exclude it. With --pin/--unpin: save pin rules
        /// that download files (shown first)
        #[arg(long, requires = "yes_for")]
        yes: bool,
        /// Suggest folders to exclude: the largest, and the busiest lately
        #[arg(long, conflicts_with_all = ["cloud", "on", "off", "add", "remove", "pin", "unpin", "allow_downloads", "exclude_path", "include_path", "yes"])]
        suggest: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Show or change how the background agent uses this PC: bandwidth
    /// caps, memory, priority (config.toml [agent])
    Settings {
        /// Upload cap in KiB/s (0 = none)
        #[arg(long, value_name = "KIB_PER_S")]
        upload_kib: Option<u64>,
        /// Download cap in KiB/s (0 = none)
        #[arg(long, value_name = "KIB_PER_S")]
        download_kib: Option<u64>,
        /// How much memory the agent may use for caching
        #[arg(long, value_enum)]
        memory: Option<MemoryProfile>,
        /// Run at background priority so your programs come first (on by default)
        #[arg(long, value_enum)]
        background: Option<Toggle>,
        /// Pause by itself on a metered connection (on by default)
        #[arg(long, value_enum)]
        pause_on_metered: Option<Toggle>,
        /// Pause by itself while battery saver is on (on by default)
        #[arg(long, value_enum)]
        pause_on_battery_saver: Option<Toggle>,
        /// Pause by itself while a game, a presentation or another full-screen program runs (on by default)
        #[arg(long, value_enum)]
        pause_on_full_screen: Option<Toggle>,
        /// Pause by itself while a video plays full screen, in a browser or a video player (on by default)
        #[arg(long, value_enum)]
        pause_on_full_screen_video: Option<Toggle>,
        /// Don't sync during these hours, local time (e.g. 22:00-07:00), or `off`
        #[arg(long, value_name = "FROM-TO")]
        quiet_hours: Option<String>,
        /// Apply the bandwidth caps only in these hours (e.g. 09:00-18:00), or `always`
        #[arg(long, value_name = "FROM-TO")]
        cap_hours: Option<String>,
        /// Show OneUpDrive's icon in the notification area when the agent starts (on by default)
        #[arg(long, value_enum)]
        tray_icon: Option<Toggle>,
        /// Hold the uploads of files that keep changing until they're left alone (on by default)
        #[arg(long, value_enum)]
        hold_busy_files: Option<Toggle>,
        /// Changes within --busy-window-s that make a file busy (default 2)
        #[arg(long, value_name = "N")]
        busy_changes: Option<u32>,
        /// The window those changes must fall in, in seconds (default 5)
        #[arg(long, value_name = "SECONDS")]
        busy_window_s: Option<u64>,
        /// How long a busy file must go unchanged before it's sent, in seconds (default 15)
        #[arg(long, value_name = "SECONDS")]
        busy_quiet_s: Option<u64>,
        /// The longest a busy file's upload waits, in seconds (default 600)
        #[arg(long, value_name = "SECONDS")]
        busy_max_s: Option<u64>,
        /// Compact the database when the agent starts, if deleted rows left most of it empty (on by default)
        #[arg(long, value_enum)]
        compact_database: Option<Toggle>,
        /// Developers only: show and allow experimental options (off by default)
        #[arg(long, value_enum, hide = true)]
        experimental: Option<Toggle>,
        #[command(flatten)]
        tuning: settings::TuningArgs,
        /// Sync every this many minutes; `off` (or 0): within seconds of a change
        #[arg(long, value_name = "MINUTES|off", value_parser = parse_interval)]
        sync_interval: Option<u32>,
        /// With a sync interval, still sync OneDrive's changes at once (off by default)
        #[arg(long, value_enum)]
        keep_push: Option<Toggle>,
    },
    /// Show or change freeing up space by itself (with Files On-Demand)
    Space {
        /// Make files online-only once they haven't been used for this many
        /// days (`off`: never)
        #[arg(long, value_name = "DAYS|off", value_parser = parse_guard)]
        free_unused_days: Option<usize>,
        /// When the disk runs low, make the files unused for longest
        /// online-only until there's room again
        #[arg(long, value_enum)]
        free_when_low: Option<Toggle>,
        /// What "low" means: less than this share of the disk free (default 10)
        #[arg(long, value_name = "PERCENT")]
        low_disk_percent: Option<u32>,
    },
    /// Show which programs changed and opened files in your synced folder
    Apps {
        /// Over the last this many days (1 to 90)
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// Instead: the files programs used lately, newest first; only this
        /// program's if given (as listed, e.g. Word, or its WINWORD.EXE)
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        files: Option<String>,
    },
    /// List the largest files in your OneDrive, and whether each is on this PC
    Largest {
        /// How many
        #[arg(long, default_value_t = 10)]
        count: usize,
    },
    /// Find files and folders in your OneDrive by name, online-only ones
    /// too, and show where each is
    Find(find::Options),
    /// Show or change search settings (config.toml [search]); to search,
    /// use `oneup find`
    Search {
        /// Also search inside files with OneDrive in the settings window
        /// (sends the search text to Microsoft; off by default)
        #[arg(long, value_enum)]
        onedrive: Option<Toggle>,
        /// Keys that open search from anywhere (e.g. Ctrl+Alt+F), or `off`
        #[arg(long, value_name = "KEYS|off")]
        hotkey: Option<String>,
        /// Index file and folder names on fixed local drives
        #[arg(long, value_enum)]
        local_drives: Option<Toggle>,
        /// Index file and folder names on mapped network shares
        #[arg(long, value_enum)]
        network_shares: Option<Toggle>,
        /// Pause or resume drive and network share indexing
        #[arg(long, value_enum)]
        pause_index: Option<Toggle>,
        /// Compact the local drive indexes (rewrites them without free space)
        #[arg(long)]
        compact_index: bool,
    },
    #[command(hide = true)]
    DriveIndexWorker,
    /// List files with the same content, most space saved first; or remove
    /// the copies you choose
    Duplicates {
        #[command(subcommand)]
        cmd: Option<DupCmd>,
        /// As JSON
        #[arg(long)]
        json: bool,
        /// How many groups
        #[arg(long, default_value_t = 20)]
        count: usize,
        /// The next page: the cursor the last page printed
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        /// Instead: hash files on this PC that aren't in OneDrive (1 MiB or
        /// more), at background priority, so they're compared too. Stops when
        /// sync is paused; a later run continues
        #[arg(long)]
        hash_local: bool,
        /// With --hash-local: at most this many files this run
        #[arg(long, value_name = "N", default_value_t = 2000)]
        max_files: usize,
    },
    /// Show or change the safety stops: when sync stops and asks you first
    Safety {
        /// Stop when a round would delete, replace or move more than this
        /// many items on one side (default 200)
        #[arg(long, value_name = "N")]
        max_changes: Option<usize>,
        /// ...or more than this share of all synced items, in percent
        /// (default 10; small changes of 20 items or fewer never stop)
        #[arg(long, value_name = "PERCENT")]
        max_percent: Option<u32>,
        /// Stop when more than this many edited files no longer look like
        /// their type, as when ransomware encrypts them (default 20; `off`)
        #[arg(long, value_name = "N|off", value_parser = parse_guard)]
        content_guard: Option<usize>,
    },
    /// Show or change what to send or fetch first, and last (rules as for `oneup rules`)
    Priority {
        /// Transfer what this rule matches first (e.g. "/Work/", "*.docx")
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        first: Vec<String>,
        /// Transfer what this rule matches last (e.g. "*.iso")
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        last: Vec<String>,
        /// Remove a priority rule
        #[arg(long, value_name = "RULE", allow_hyphen_values = true)]
        remove: Vec<String>,
    },
    /// Show or change how database files sync: sent only in a consistent
    /// state, replaced only while closed (config.toml [databases])
    Databases {
        /// Databases other than SQLite wait for their programs to close them
        /// (on, the default); SQLite databases always wait until consistent
        #[arg(long, value_enum)]
        wait: Option<Toggle>,
        /// Turn a database preset on (finance, firebird, filemaker, dbase, lotus-notes)
        #[arg(long, value_name = "PRESET")]
        on: Vec<String>,
        /// Turn a database preset off
        #[arg(long, value_name = "PRESET")]
        off: Vec<String>,
        /// Treat files this pattern matches as databases, gitignore style (e.g. "*.ledger"; "!x" for one that isn't)
        #[arg(long, value_name = "PATTERN", allow_hyphen_values = true)]
        add: Vec<String>,
        /// Remove one of your patterns
        #[arg(long, value_name = "PATTERN", allow_hyphen_values = true)]
        remove: Vec<String>,
        /// Exclude this file (an Outlook data file, a virtual disk) from sync
        #[arg(long, value_name = "PATH")]
        exclude: Vec<String>,
        /// Keep this Outlook data file or virtual disk syncing, without the warning
        #[arg(long, value_name = "PATH")]
        keep_syncing: Vec<String>,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Why a file or folder does or doesn't sync
    Explain {
        /// A full path, or one inside the synced folder
        path: String,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Show what sync did recently (oldest first, newest last), for
    /// everything or one file or folder
    Activity {
        /// Only this file or folder, as a path inside the synced folders
        /// (e.g. docs\report.docx)
        path: Option<String>,
        /// How many entries to show at most
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// List what can't sync until you do something about it (hard links,
    /// names OneDrive refuses, files over its size limit), or resolve it
    Unsynced {
        #[command(subcommand)]
        cmd: Option<UnsyncedCmd>,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Show what the background agent does as it happens: synced items,
    /// conflicts, failures, safety stops, pauses and problems (Ctrl+C to stop)
    Watch {
        /// One JSON object per line, for scripts
        #[arg(long)]
        json: bool,
    },
    /// Show the hooks (programs the background agent starts on events, set
    /// in config.toml), or pause, resume, turn one on or off
    Hooks {
        #[command(subcommand)]
        cmd: Option<HooksCmd>,
    },
    /// Work offline (nothing goes over the network but files you open) or
    /// go back online; without on/off, list what waits, the largest first
    Offline {
        #[arg(value_enum)]
        state: Option<Toggle>,
    },
    /// Show the network this PC is on and what syncs on it, or change that
    /// for metered networks, this network or the default
    Network {
        #[command(subcommand)]
        cmd: Option<NetworkCmd>,
    },
    /// Check the state database's internal consistency
    Verify(ProfileArg),
    /// Show where the initial enumeration spent its downloads (paths are shown locally only)
    Diagnose {
        /// How many units to list
        #[arg(long, default_value_t = 20)]
        top: usize,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Two-way sync of a folder on this PC with a OneDrive folder
    Sync(SyncArgs),
    /// List what sync kept in the version store (replaced or removed files),
    /// or remove old items from it
    Versions {
        /// Remove items kept more than this many days ago
        #[arg(long)]
        older_than_days: Option<u64>,
        /// Remove the oldest items until the store is under this size (GiB)
        #[arg(long)]
        max_gib: Option<f64>,
        /// Actually remove (without it, only shows what would go)
        #[arg(long)]
        yes: bool,
        /// Automatic trimming: never remove items younger than this many days [default: 30]
        #[arg(long, value_name = "DAYS")]
        set_min_days: Option<u32>,
        /// Automatic trimming: size limit in GiB, 0 for none [default: 5]
        #[arg(long, value_name = "GIB")]
        set_max_gib: Option<f64>,
        /// Automatic trimming: size limit as a % of the disk, 0 for none [default: 2].
        /// With both limits at 0, nothing is ever trimmed automatically
        #[arg(long, value_name = "PERCENT")]
        set_max_percent: Option<f64>,
        /// When new items don't fit, remove the oldest kept items to make
        /// room, whatever their age [default: off]
        #[arg(long, value_enum, value_name = "ON|OFF")]
        set_rotate: Option<Toggle>,
        /// When removed files don't fit in the store: `hold` leaves them on
        /// this PC until you decide, `keep` keeps them anyway and tells you,
        /// `discard` removes them without a local copy (OneDrive's recycle
        /// bin has them) and tells you [default: hold]
        #[arg(long, value_enum, value_name = "HOLD|KEEP|DISCARD")]
        set_overflow: Option<OverflowChoice>,
        /// Keep copies of files deleted or replaced in OneDrive; off, a file
        /// that matches the version last synced is removed without a local
        /// copy (OneDrive's recycle bin or version history has that version)
        /// [default: on]
        #[arg(long, value_enum, value_name = "ON|OFF")]
        set_keep_removed: Option<Toggle>,
        /// Also keep files replaced by a newer version from OneDrive
        /// (OneDrive's version history has them anyway) [default: off]
        #[arg(long, value_enum, value_name = "ON|OFF")]
        set_keep_replaced: Option<Toggle>,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Put an item from the version store back into the synced folder (never
    /// replaces anything: a taken name gets " (restored N)")
    Restore {
        /// The item's ID, from `oneup versions`
        id: String,
        /// Where to put it, relative to the synced folder [default: where it was]
        #[arg(long)]
        to: Option<String>,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Rewind a folder to how it was at an earlier moment: lists what would
    /// change; `--start` has the agent do it, once you approve it as a
    /// safety stop (`oneup approve CODE`). Nothing is destroyed: what it
    /// replaces or removes goes to the version store or OneDrive's recycle
    /// bin and version history
    Rewind {
        /// The folder, relative to the synced folder (`/docs`; `/` for all of it)
        #[arg(required_unless_present_any = ["before_stop", "cancel", "approve", "set_history_days", "set_history_changes"])]
        folder: Option<String>,
        /// The moment, in this PC's time: `2026-10-19 14:05`
        #[arg(long, required_unless_present_any = ["before_stop", "cancel", "approve", "set_history_days", "set_history_changes"])]
        to: Option<String>,
        /// The content guard's stop CODE: its folder, to just before its batch
        #[arg(long, value_name = "CODE", conflicts_with_all = ["folder", "to"])]
        before_stop: Option<String>,
        /// Have the agent do it (it waits for your approval)
        #[arg(long)]
        start: bool,
        /// With --start: only if the list is still the one with this CODE
        /// (the preview's); otherwise the new list is shown and nothing starts
        #[arg(long, value_name = "CODE", requires = "start")]
        expect: Option<String>,
        /// Cancel the rewind under way (what it did stays done)
        #[arg(long, conflicts_with = "start")]
        cancel: bool,
        /// Approve the rewind waiting, only if its list is still the one
        /// with this CODE; otherwise the new list is shown and nothing is
        /// approved
        #[arg(long, value_name = "CODE", conflicts_with_all = ["start", "cancel", "before_stop", "folder", "to"])]
        approve: Option<String>,
        /// Keep this many days of history to rewind with [default: 30];
        /// 0 turns rewinding off and drops the history
        #[arg(long, value_name = "DAYS")]
        set_history_days: Option<u32>,
        /// Keep at most this many changes of history (about 165 bytes
        /// each) [default: 1000000]; 0 turns rewinding off
        #[arg(long, value_name = "N")]
        set_history_changes: Option<u64>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Files changed on both sides, kept as two copies (`name (conflict
    /// N).ext`): list them, or keep one (the other goes to the version
    /// store and OneDrive's recycle bin)
    Conflicts {
        /// The file whose conflict to answer, relative to the synced folder
        path: Option<String>,
        /// Which copy to keep: `original`, `copy` or `both`
        #[arg(long, value_name = "ORIGINAL|COPY|BOTH", requires = "path")]
        keep: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// Items deleted from OneDrive since OneUpDrive began keeping their
    /// history (OneDrive's own recycle bin can't be listed); `--restore N`
    /// brings one back from it
    RecycleBin {
        /// Bring back this item (its number from the list)
        #[arg(long, value_name = "N")]
        restore: Option<usize>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// A file's versions in OneDrive; open a copy of one, or make one the
    /// current version again (the replaced one stays in the history)
    History {
        /// A full path in a synced folder
        path: PathBuf,
        /// Save a copy of this version (its number from the list) outside the
        /// synced folder and open it
        #[arg(long, value_name = "N", conflicts_with = "restore")]
        open: Option<usize>,
        /// Make this version (its number from the list) the current one
        #[arg(long, value_name = "N")]
        restore: Option<usize>,
    },
    /// Open a Word, Excel or PowerPoint file from OneDrive, so Office saves
    /// as you work (AutoSave) and others can edit with you; this PC gets
    /// each saved version by syncing. Office must be signed in with the
    /// same Microsoft account
    Office {
        path: PathBuf,
        /// Only print the address Office would open
        #[arg(long)]
        print: bool,
    },
    /// Leave OneDrive folders to the OneDrive app, so Office's AutoSave works
    /// there when you double-click a file: OneUpDrive leaves them alone.
    /// Without options, shows what's left to it and how to set it up
    OnedriveApp {
        /// A OneDrive folder to leave to the OneDrive app (e.g. /Office)
        #[arg(long, value_name = "PATH")]
        add: Vec<String>,
        /// Stop leaving this folder to the OneDrive app
        #[arg(long, value_name = "PATH")]
        remove: Vec<String>,
        /// Also leave the files at the top of your OneDrive to it (it always
        /// syncs those)
        #[arg(long, value_enum)]
        top_files: Option<Toggle>,
    },
    /// Copy a sharing link for a file or folder: anyone with the link can
    /// view it (`--edit`: also change it)
    Share {
        path: PathBuf,
        #[arg(long)]
        edit: bool,
    },
    /// What you share in OneDrive and who can open it (links, people,
    /// expiry); stop sharing or set an expiry
    Shared {
        #[command(subcommand)]
        cmd: Option<SharedCmd>,
        #[command(flatten)]
        list: SharedList,
    },
    /// Files On-Demand: always keep this file or folder on this PC
    Pin {
        /// A full path, or one inside the synced folder
        path: String,
    },
    /// Files On-Demand: make this file or folder online-only, freeing its space
    Free {
        /// A full path, or one inside the synced folder
        path: String,
    },
    /// Files On-Demand for the synced folder: `on` (files can be online-only,
    /// downloaded when opened), `off`, or show the state. Stop the agent first
    OnDemand {
        #[arg(value_enum)]
        state: Option<Toggle>,
    },
    /// Moving over from the OneDrive app
    #[command(subcommand)]
    Migrate(MigrateCmd),
    /// Act on OneDrive's copies of what your rules exclude
    #[command(subcommand)]
    Cloud(CloudCmd),
    /// Cryptomator vaults in a local folder (preview: for checking
    /// compatibility; never changes or removes what exists), and encrypted
    /// vaults synced with OneDrive. Experimental: the encryption hasn't had
    /// an outside security review yet
    #[command(subcommand)]
    Vault(VaultCmd),
    /// More folder pairs under this sign-in: any OneDrive folder, a folder
    /// shared with you, or Windows' own folders (PC folder backup)
    #[command(subcommand)]
    Pair(PairCmd),
    /// Show or change updating: installing by itself, preview versions;
    /// `--check` looks for a new version now (the icon in the taskbar
    /// corner installs it)
    Updates {
        #[arg(long, value_enum)]
        auto: Option<Toggle>,
        #[arg(long, value_parser = ["stable", "preview"])]
        channel: Option<String>,
        #[arg(long)]
        check: bool,
        /// The tray's automatic download, in a process of its own so a
        /// change of network can stop it. Reports the verified release.
        #[arg(long, hide = true)]
        fetch: bool,
    },
    /// List broken shortcuts to OneDrive files (Desktop, Start menu,
    /// taskbar); `--fix` updates them to the synced folder, `--undo`
    /// restores them
    Shortcuts {
        /// Update them
        #[arg(long, conflicts_with = "undo")]
        fix: bool,
        /// Restore the shortcuts the last --fix updated
        #[arg(long)]
        undo: bool,
        /// The OneDrive app's folder, if it was somewhere else
        #[arg(long)]
        from: Option<PathBuf>,
        /// Print what was found as JSON
        #[arg(long)]
        json: bool,
    },
    /// The Microsoft accounts on this PC, each with its own data folder;
    /// `add NAME` makes one (sign in from the settings window it opens)
    Accounts {
        #[command(subcommand)]
        add: Option<AccountsCmd>,
    },
    /// Stop syncing the main folder for good (as `oneup pair remove` does for
    /// a pair): it keeps what it holds, OneDrive too; online-only files
    /// leave it. The sign-in, settings and other pairs stay
    Unpair {
        #[arg(long)]
        yes: bool,
    },
    /// Which way changes travel: `both` (the default) or `backup` (this PC →
    /// OneDrive only: deleting here never deletes there, nothing from
    /// OneDrive changes this PC). Without either, shows it. Stop the agent
    /// first; `--data-dir` picks a folder pair's
    Flow {
        #[arg(value_enum)]
        to: Option<FlowArg>,
    },
    /// Developers only: exercise every cloud write against the test account,
    /// inside a temporary folder that is removed afterwards
    #[command(hide = true)]
    CloudCheck,
    /// Developers only: check Microsoft 365 sign-in and Graph metadata
    #[command(hide = true)]
    OrgCheck(org_check::Args),
    /// Developers only: change the test account's OneDrive directly (as
    /// another device would), to try `sync` in the cloud-to-PC direction
    #[command(hide = true, subcommand)]
    DevRemote(dev_remote::DevRemote),
    /// Developers only: whether this program has OneUpDrive's package
    /// identity (Explorer integration)
    /// What Explorer's OneUpDrive commands run (explain, activity, first,
    /// online) for a file or folder
    #[command(hide = true)]
    ShellVerb { verb: String, path: PathBuf },
    /// Developers only: the settings window's file tree for a folder (JSON)
    #[command(hide = true)]
    DevTree {
        /// The folder, relative to the synced folder
        #[arg(default_value = "")]
        rel: String,
        /// Search names instead
        #[arg(long)]
        find: Option<String>,
    },
    /// What Office asks about a file before opening it from OneDrive (for
    /// the shell extension's experimental Office integration)
    #[command(hide = true)]
    OfficeProps { path: PathBuf },
    /// Experimental: tell Office that files in OneUpDrive's folders are in
    /// OneDrive, so double-clicking one may open it with AutoSave: `on`,
    /// `off`, or show the state. Hidden; `on` needs `settings --experimental on`
    #[command(hide = true)]
    OfficeIntegration {
        #[arg(value_enum)]
        state: Option<Toggle>,
    },
    /// Let OneUpDrive open Office files when you make it their default
    /// program: in its folders from OneDrive with AutoSave, elsewhere in
    /// Office as usual. `on` offers it to Windows (then pick it in Default
    /// apps), `off` removes it, nothing shows the state
    OfficeOpener {
        #[arg(value_enum)]
        state: Option<Toggle>,
        /// How this file would open, and why
        #[arg(long, value_name = "FILE", conflicts_with = "state")]
        explain: Option<PathBuf>,
    },
    #[command(hide = true)]
    DevIdentity {
        /// Register the identity package unsigned for this build (Developer Mode)
        #[arg(long)]
        register: bool,
        /// Remove it
        #[arg(long, conflicts_with = "register")]
        remove: bool,
    },
    /// Brings the synced folder's Explorer entry up to date with these
    /// programs (run by the agent at start: registering needs the package
    /// identity, which the agent runs without)
    #[command(hide = true)]
    RefreshExplorerEntry {
        /// First register the folder again if Windows lost its Files
        /// On-Demand registration, when that's safe (the agent's start,
        /// before it connects)
        #[arg(long)]
        repair: bool,
    },
    /// Moves this user's folders from the development identity package to
    /// the signed one, then removes the development one (run by the tray on
    /// a PC that ran a development build)
    #[command(hide = true)]
    MoveIdentity {
        /// Stop OneUpDrive first, start the icon afterwards, and report a
        /// failure in a window: the tray's way of running this
        #[arg(long)]
        then_start: bool,
        /// The icon's arguments
        #[arg(last = true)]
        tray_args: Vec<std::ffi::OsString>,
    },
    /// Developers only: register (or with --remove, unregister) a temp
    /// folder with the Windows shell, to try Explorer integration
    #[command(hide = true)]
    DevShellRoot {
        folder: PathBuf,
        #[arg(long)]
        remove: bool,
    },
    /// Developers only: measure upload speeds on the test account, inside a
    /// temporary folder that is removed afterwards
    #[command(hide = true)]
    UploadBench {
        /// Size of the file sent through upload sessions, MiB
        #[arg(long, default_value_t = 64)]
        session_mib: usize,
        /// Repeat each measurement this many times
        #[arg(long, default_value_t = 1)]
        rounds: u32,
        /// Instead: upload files of this many MiB the way sync does
        /// (adaptive fragments), for each memory profile
        #[arg(long)]
        smart_mib: Option<usize>,
    },
}

#[derive(clap::Args)]
struct LoginArgs {
    /// Entra directory (tenant) ID for a work or school sign-in
    #[arg(long, requires = "user", conflicts_with_all = ["test_account", "shared_folders"])]
    tenant: Option<oneup_graph::auth::TenantId>,
    /// Object ID of the work or school user in this tenant
    #[arg(long, requires = "tenant")]
    user: Option<oneup_graph::auth::OrganizationalUserId>,
    /// Developers only: sign in a dedicated *test* account with write access.
    /// Needs its own --data-dir (never the default one) and shows Microsoft's
    /// account picker, so your usual account stays signed in everywhere
    #[arg(long)]
    test_account: bool,
    /// Also allow syncing folders others shared with the account (a broader
    /// permission, asked for only with this)
    #[arg(long)]
    shared_folders: bool,
}

#[derive(Subcommand)]
enum OrganizationCmd {
    /// List the account's visible OneDrive drives
    Drives,
    /// List document libraries at a SharePoint site URL
    Libraries { site_url: String },
    /// List direct child folders in a drive or folder
    Folders {
        drive_id: String,
        #[arg(long)]
        folder_id: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum FlowArg {
    Both,
    Backup,
}

#[derive(Subcommand)]
enum PairCmd {
    /// Sync a OneDrive folder with a folder on this PC (both may already hold
    /// files: equal files are matched, different ones both kept)
    Add {
        /// The folder in OneDrive (created if missing), e.g. /Photos
        remote: String,
        /// The folder on this PC (created if missing), outside every synced folder
        folder: PathBuf,
        /// One way, this PC → OneDrive (see `oneup flow`)
        #[arg(long)]
        backup: bool,
        /// Files from OneDrive arrive online-only (not with --backup)
        #[arg(long, conflicts_with = "backup")]
        on_demand: bool,
        /// Don't start syncing it now
        #[arg(long)]
        no_start: bool,
    },
    /// Sync a folder someone shared with you (as `oneup pair shared` lists it)
    AddShared {
        name: String,
        folder: PathBuf,
        #[arg(long)]
        backup: bool,
        #[arg(long, conflicts_with = "backup")]
        on_demand: bool,
        #[arg(long)]
        no_start: bool,
    },
    /// PC folder backup: back Windows' own folders (Desktop, Documents,
    /// Pictures, Music, Videos) up to OneDrive folders of the same name,
    /// where they are (nothing is moved)
    BackupPc {
        #[arg(required = true)]
        folders: Vec<String>,
        /// Sync both ways instead of backing up
        #[arg(long)]
        two_way: bool,
        #[arg(long)]
        no_start: bool,
    },
    /// The extra folder pairs
    List,
    /// The folders others shared with this account
    Shared,
    /// Stop syncing a pair for good (both folders keep what they hold)
    Remove {
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::Args)]
struct MirrorArgs {
    /// Folder levels always listed before splitting the work into parallel units
    #[arg(long, default_value_t = 2)]
    depth: u32,
    /// Keep listing large folders (see --split-size-mib) down to this depth, so
    /// junk inside them is skipped instead of downloaded. Not used when a
    /// folder scan or previous mirror shows where the junk is (see --no-hints)
    #[arg(long, default_value_t = 6)]
    max_depth: u32,
    /// Folders at least this large (MiB, recursive) keep being listed below
    /// --depth (when no hints are available)
    #[arg(long, default_value_t = 256)]
    split_size_mib: i64,
    /// Upper limit on parallel requests (adapts down automatically if OneDrive throttles)
    #[arg(long, default_value_t = 16)]
    max_concurrency: usize,
    /// Which folders to leave out. Required on the first run, then remembered.
    /// `dev` skips dependency/build folders (node_modules, .venv, __pycache__, ...);
    /// `none` mirrors everything.
    #[arg(long, value_enum)]
    exclude: Option<ExcludePreset>,
    /// Throw away the local mirror and start from scratch
    #[arg(long)]
    rebuild: bool,
    /// Don't steer the first enumeration with the last folder scan or the
    /// previous mirror; use only --depth/--max-depth/--split-size-mib
    #[arg(long)]
    no_hints: bool,
    #[command(flatten)]
    profile: ProfileArg,
}

#[derive(clap::Args)]
struct ScanArgs {
    /// The folder to scan, e.g. your existing OneDrive folder
    path: PathBuf,
    /// Which folders to leave out (same choice as `mirror`, and remembered for both).
    /// Required the first time either command runs.
    #[arg(long, value_enum)]
    exclude: Option<ExcludePreset>,
    #[command(flatten)]
    profile: ProfileArg,
}

#[derive(clap::Args)]
struct PlanArgs {
    /// Also compare the contents of files that have the same name and size on
    /// both sides, by reading them. Files that are cloud placeholders (e.g.
    /// managed by the OneDrive app) are never read, so nothing is downloaded
    #[arg(long)]
    verify: bool,
    /// How many example paths to show per category
    #[arg(long, default_value_t = 5)]
    examples: usize,
    #[command(flatten)]
    profile: ProfileArg,
}

#[derive(clap::Args)]
struct SyncArgs {
    /// The folder on this PC
    local: PathBuf,
    /// The OneDrive folder, as a path from the top of your OneDrive (e.g.
    /// /Sync-Test). Created if missing
    #[arg(long)]
    remote: Option<String>,
    /// Work or school drive ID or SharePoint document library ID
    #[arg(long, conflicts_with = "remote")]
    drive_id: Option<String>,
    /// Limit the work sync to this folder ID
    #[arg(long, requires = "drive_id")]
    folder_id: Option<String>,
    /// Show what the first round would do, and change nothing
    #[arg(long)]
    dry_run: bool,
    /// With --dry-run: list at most this many changes (the totals always)
    #[arg(long, value_name = "N", requires = "dry_run")]
    limit: Option<usize>,
    /// Set up the pair (scan, list, open the folder) and leave the syncing
    /// to the background agent (`oneup start`)
    #[arg(long, conflicts_with = "dry_run")]
    pair_only: bool,
    /// Review one-sided items before first sync; local-only items wait for selection
    #[arg(long)]
    review_initial: bool,
    /// Use Files On-Demand from the start: OneDrive's files arrive
    /// online-only (see `oneup on-demand`)
    #[arg(long, conflicts_with = "dry_run")]
    on_demand: bool,
    /// Stop after this many rounds even if work remains
    #[arg(long, default_value_t = 20)]
    max_rounds: usize,
    /// Go ahead with a batch of deletions/overwrites/moves that triggered a
    /// safety stop. Takes the code the stop printed; it approves exactly that
    /// batch, nothing more
    #[arg(long, value_name = "CODE", value_parser = parse_code)]
    approve: Vec<u64>,
    /// Keep a batch of removed files in the version store although it
    /// doesn't fit (the code the "Version store full" message printed)
    #[arg(long, value_name = "CODE", value_parser = parse_code)]
    keep: Vec<u64>,
    /// Remove a batch of files that doesn't fit in the version store from
    /// this PC without a local copy (the code the message printed)
    #[arg(long, value_name = "CODE", value_parser = parse_code)]
    discard: Vec<u64>,
    /// Which folders to leave out (same choice as `mirror` and `scan`)
    #[arg(long, value_enum)]
    exclude: Option<ExcludePreset>,
    #[command(flatten)]
    profile: ProfileArg,
}

#[derive(Clone, Copy, ValueEnum)]
enum DirectionArg {
    Local,
    Remote,
}

fn direction(only: Option<DirectionArg>) -> oneup_ipc::Direction {
    match only {
        None => oneup_ipc::Direction::Both,
        Some(DirectionArg::Local) => oneup_ipc::Direction::Local,
        Some(DirectionArg::Remote) => oneup_ipc::Direction::Remote,
    }
}

#[derive(Subcommand)]
enum AccountsCmd {
    /// A new account, with its own data folder, called NAME (like Work)
    Add { name: String },
}

#[derive(Subcommand)]
enum MigrateCmd {
    /// What moving over would involve (read-only: changes, opens and downloads nothing)
    Check {
        /// Print the result as JSON (for the settings window)
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// When the OneDrive app's unlinking is stuck ("Signing out" that never
    /// ends): gets it finished. First restarts the app, then tries the app's
    /// own reset, and as a last resort finishes it itself, after checking
    /// that every online-only file is in OneDrive (asks first)
    FinishUnlink {
        /// Only this step
        #[arg(long, value_enum)]
        step: Option<UnlinkStep>,
        /// Don't ask before OneUpDrive finishes the unlinking itself
        #[arg(long)]
        yes: bool,
        /// How long to wait for the app after restarting or resetting it
        #[arg(long, default_value_t = 3)]
        wait_minutes: u64,
        /// Print the result as JSON (for the settings window)
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        profile: ProfileArg,
    },
    /// What the OneDrive app left in the registry after moving over: its
    /// empty personal account settings and its "OneDrive - Personal"
    /// navigation-pane entry. Moving over clears them; this shows them
    Leftovers {
        /// Clear them now (a backup goes to the data folder)
        #[arg(long, conflicts_with = "undo")]
        clear: bool,
        /// Put back what was last cleared
        #[arg(long)]
        undo: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum UnlinkStep {
    /// Restart the OneDrive app
    Restart,
    /// The OneDrive app's own reset (`OneDrive.exe /reset`)
    Reset,
    /// OneUpDrive finishes the unlinking itself
    Release,
}

#[derive(Subcommand)]
enum VaultCmd {
    /// Create a new vault in an empty (or new) folder
    Create { folder: PathBuf },
    /// List what's in the vault (or in PATH inside it)
    Ls {
        folder: PathBuf,
        path: Option<String>,
        /// Include everything below, too
        #[arg(short, long)]
        recursive: bool,
    },
    /// Decrypt the file at PATH in the vault to DEST (a new file)
    Get { folder: PathBuf, path: String, dest: PathBuf },
    /// Encrypt SRC into the vault as a new file at PATH
    Put { folder: PathBuf, src: PathBuf, path: String },
    /// Create a new folder at PATH in the vault
    Mkdir { folder: PathBuf, path: String },
    /// Read and verify every file in the vault
    Check { folder: PathBuf },
    /// Sync a vault in OneDrive with a folder on this PC, decrypted
    /// (experimental). Files are online-only and decrypted when opened, unless
    /// --full-files
    Add {
        /// The vault's folder in OneDrive (the one with vault.cryptomator)
        remote: String,
        /// A new or empty folder on this PC, outside every synced folder
        folder: PathBuf,
        /// Keep every file decrypted on this PC instead of online-only
        #[arg(long)]
        full_files: bool,
        /// Don't start syncing it now
        #[arg(long)]
        no_start: bool,
    },
    /// Create a new vault in OneDrive and sync it with a new or empty folder
    /// here (experimental). Shows its recovery key
    New {
        /// A new or empty folder in OneDrive, e.g. /Private
        remote: String,
        /// A new or empty folder on this PC, outside every synced folder
        folder: PathBuf,
        #[arg(long)]
        full_files: bool,
        #[arg(long)]
        no_start: bool,
    },
    /// Show a synced vault's recovery key (asks for its password)
    RecoveryKey { name: String },
    /// Set a new password for a synced vault, with the current password or
    /// the recovery key
    ChangePassword {
        name: String,
        /// Use the recovery key instead of the current password
        #[arg(long)]
        recovery_key: bool,
    },
    /// Unlock a synced vault with Windows Hello (face, fingerprint or PIN)
    /// instead of its password: `on`, `off`, or show whether it does
    Hello {
        name: String,
        #[arg(value_enum)]
        state: Option<Toggle>,
    },
    /// The vaults synced with folders on this PC
    List,
    /// Show or change a synced vault's sync interval and what locking does
    Settings {
        name: String,
        /// Sync every N minutes; 0 syncs within seconds
        #[arg(long, value_name = "MINUTES")]
        interval: Option<u32>,
        /// Lock after N minutes without a file opened or changed; 0 never
        #[arg(long, value_name = "MINUTES")]
        lock_after: Option<u32>,
        /// Lock when Windows locks or goes to sleep
        #[arg(long, value_enum)]
        lock_with_windows: Option<Toggle>,
        /// After an unclean shutdown, keep changes not synced yet,
        /// decrypted, until the next unlock (off: discard them)
        #[arg(long, value_enum)]
        keep_unsent: Option<Toggle>,
    },
    /// Start syncing a vault (asks for its password or Windows Hello)
    Unlock { name: String },
    /// Stop syncing a vault; its keys leave memory
    Lock { name: String },
    /// Stop syncing a vault for good (the vault in OneDrive stays; so do
    /// the decrypted files on this PC that aren't online-only)
    Remove {
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum HooksCmd {
    /// Start no hooks until `oneup hooks resume`
    Pause,
    Resume,
    /// Turn a hook on, by name
    On {
        name: String,
    },
    /// Turn a hook off, by name
    Off {
        name: String,
    },
}

#[derive(Subcommand)]
enum DupCmd {
    /// Preview removing copies, named as `oneup duplicates` lists them; with
    /// --yes, hand the removal to OneUpDrive, which asks you to approve it.
    /// Copies in OneDrive go to its recycle bin, copies on this PC to the
    /// version store; the last copy never goes
    Remove {
        paths: Vec<String>,
        #[arg(long)]
        yes: bool,
        /// The code the preview showed: go ahead only if the removal is still
        /// exactly that
        #[arg(long, value_name = "CODE")]
        expect: Option<String>,
    },
    /// Drop the removal waiting for approval
    Cancel,
}

#[derive(Subcommand)]
enum UnsyncedCmd {
    /// Resolve items `oneup unsynced` lists; without a choice, shows each
    /// item's choices. OneUpDrive carries it out in its next round
    Resolve(ResolveArgs),
}

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("choice")))]
struct ResolveArgs {
    /// Items as `oneup unsynced` lists them (or their full paths); a folder
    /// counts with what's in it
    paths: Vec<String>,
    /// Every listed item the choice fits
    #[arg(long, conflicts_with = "paths")]
    all: bool,
    /// Go ahead only if the choice still concerns exactly the items it did
    /// when this code was shown (a run without --yes shows it)
    #[arg(long, value_name = "CODE")]
    expect: Option<String>,
    /// Gone from this PC: delete it in OneDrive too, into its recycle bin
    #[arg(long, group = "choice")]
    delete_in_onedrive: bool,
    /// Gone from this PC, in a backup pair: leave it in OneDrive
    #[arg(long, group = "choice")]
    keep_in_onedrive: bool,
    /// Gone from this PC: download it again from OneDrive
    #[arg(long, group = "choice")]
    restore: bool,
    /// Gone from OneDrive: delete it on this PC too, into its kept copies
    #[arg(long, group = "choice")]
    delete_here: bool,
    /// Gone from OneDrive: upload it again
    #[arg(long, group = "choice")]
    upload: bool,
    /// A name OneDrive refuses, or one differing only in case: rename it
    #[arg(long, group = "choice", value_name = "NAME")]
    rename: Option<String>,
    /// Suggest valid, distinct names for invalid names and case clashes
    #[arg(long, group = "choice")]
    repair_names: bool,
    /// Leave it out of sync (adds a rule)
    #[arg(long, group = "choice")]
    exclude: bool,
    /// Go ahead (without it, only shows what would be done; --exclude
    /// needs none)
    #[arg(long)]
    yes: bool,
    #[command(flatten)]
    profile: ProfileArg,
}

impl ResolveArgs {
    fn choice(&self) -> Option<oneup_app::resolve::Choice> {
        use oneup_app::resolve::Choice as C;
        [
            (self.delete_in_onedrive, C::DeleteInOnedrive),
            (self.keep_in_onedrive, C::KeepInOnedrive),
            (self.restore, C::Restore),
            (self.delete_here, C::DeleteHere),
            (self.upload, C::Upload),
            (self.rename.is_some(), C::Rename),
            (self.repair_names, C::RepairNames),
            (self.exclude, C::Exclude),
        ]
        .into_iter()
        .find_map(|(on, c)| on.then_some(c))
    }
}

/// Which network profile to change.
#[derive(clap::Args)]
#[group(required = true, multiple = false)]
struct NetworkTarget {
    /// The network this PC is on now (by Windows' ID for it)
    #[arg(long)]
    this: bool,
    /// Every metered network without settings of its own
    #[arg(long)]
    metered: bool,
    /// Networks that aren't metered and have no settings of their own
    #[arg(long)]
    default: bool,
    /// A network by Windows' ID, as `oneup network` shows it
    #[arg(long, value_name = "ID")]
    id: Option<String>,
}

impl NetworkTarget {
    fn target(&self) -> oneup_app::network::Target {
        match (&self.id, self.this, self.metered) {
            (Some(id), ..) => oneup_app::network::Target::Id(id.clone()),
            (None, true, _) => oneup_app::network::Target::This,
            (None, false, true) => oneup_app::network::Target::Metered,
            _ => oneup_app::network::Target::Default,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum TransferArg {
    /// Nothing syncs (opening an online-only file still downloads it)
    Paused,
    Everything,
    /// Names, folders and online-only files; no file contents
    Metadata,
    /// Contents of files under --small-mb
    Small,
    /// Only files you open or change
    Opened,
}

#[derive(Subcommand)]
enum NetworkCmd {
    /// Change what syncs on a network
    Set {
        #[command(flatten)]
        target: NetworkTarget,
        /// What transfers
        #[arg(long, value_enum)]
        transfer: Option<TransferArg>,
        /// With --transfer small: the size limit in MB (default 10)
        #[arg(long, value_name = "MB")]
        small_mb: Option<u64>,
        /// Upload cap in KiB/s (0 = none)
        #[arg(long, value_name = "KIB_PER_S")]
        upload_kib: Option<u64>,
        /// Download cap in KiB/s (0 = none)
        #[arg(long, value_name = "KIB_PER_S")]
        download_kib: Option<u64>,
        /// Sync every this many minutes; `off` (or 0): within seconds of a change
        #[arg(long, value_name = "MINUTES|off", value_parser = parse_interval)]
        sync_interval: Option<u32>,
        /// With a sync interval, still sync OneDrive's changes at once
        #[arg(long, value_enum)]
        keep_push: Option<Toggle>,
        /// A monthly data budget in MB; `off` (or 0): none
        #[arg(long, value_name = "MB|off", value_parser = parse_guard)]
        budget_mb: Option<usize>,
    },
    /// Remove a network's own settings (it then gets the default or metered profile)
    Forget {
        #[command(flatten)]
        target: NetworkTarget,
    },
    /// Allow more data this month on the network's budget (sync goes on if it paused for it)
    AllowMore {
        /// How many megabytes
        #[arg(long, default_value_t = oneup_app::netusage::ALLOW_MB)]
        mb: u64,
    },
    /// List what waits for a network that lets it through, the largest first
    Waiting {
        /// How many to list at most
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum SharedCmd {
    /// Stop sharing: remove one link, or one person's or group's access, as
    /// `oneup shared` lists it
    Stop(SharedChange),
    /// Experimental: set the last day a link or access works
    Expire {
        #[command(flatten)]
        change: SharedChange,
        /// The last day it works (YYYY-MM-DD; it stops at the end of that day)
        #[arg(long, value_name = "DATE")]
        on: String,
    },
}

#[derive(clap::Args)]
struct SharedList {
    /// Print JSON: one page, with where the next starts (`next`, for --after)
    #[arg(long)]
    json: bool,
    /// Start after this item (a page's `next`)
    #[arg(long, value_name = "NEXT", conflicts_with = "with_me")]
    after: Option<String>,
    /// With --json: at most this many items in the page
    #[arg(long, default_value_t = 50, requires = "json")]
    limit: usize,
    /// List what others share with you instead
    #[arg(long)]
    with_me: bool,
    /// List all of OneDrive once to find items shared before OneUpDrive
    /// kept track of sharing (slow on a large OneDrive)
    #[arg(long, conflicts_with = "with_me")]
    scan: bool,
}

#[derive(clap::Args)]
struct SharedChange {
    /// The item as `oneup shared` lists it (its path in OneDrive), or its ID
    item: String,
    /// The link's or access's ID, as listed
    permission: String,
    /// The code shown without --yes: go ahead only if it's still exactly
    /// as it was then
    #[arg(long, value_name = "CODE", value_parser = parse_share_code)]
    expect: Option<u64>,
    /// Go ahead (needs --expect; without it, only shows what would be done
    /// and its code)
    #[arg(long, requires = "expect")]
    yes: bool,
}

fn parse_share_code(s: &str) -> Result<u64, String> {
    u64::from_str_radix(s.trim(), 16).map_err(|_| "expected the 16-character code `oneup shared` printed".into())
}

#[derive(Subcommand)]
enum CloudCmd {
    /// List the items in OneDrive that your rules exclude; with --yes,
    /// remove them once they are on this PC (whatever is not is brought here
    /// first; into OneDrive's recycle bin; the copies on this PC stay)
    Prune {
        /// Remove them
        #[arg(long)]
        yes: bool,
        /// Keep them in OneDrive instead: they're brought here but never sent
        /// (`cloud_copies = "pull"`), and not offered for removal again
        #[arg(long, conflicts_with = "yes")]
        keep: bool,
        /// List what's inside one of them (a path as `oneup cloud prune` shows it)
        #[arg(long, value_name = "PATH", conflicts_with_all = ["yes", "keep"])]
        details: Option<String>,
        /// Which page of --details (100 entries each)
        #[arg(long, default_value_t = 1, requires = "details")]
        page: usize,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Toggle {
    On,
    Off,
}

impl Toggle {
    fn on(self) -> bool {
        matches!(self, Toggle::On)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum OverflowChoice {
    Hold,
    Keep,
    Discard,
}

fn shortcuts_cmd(dir: &Path, fix: bool, undo: bool, from: Option<&Path>, json: bool) -> Result<()> {
    use oneup_app::shortcuts;
    let n = |k: usize| format!("{k} shortcut{}", if k == 1 { "" } else { "s" });
    let skipped = |o: &shortcuts::Outcome| {
        for (link, why) in &o.skipped {
            println!("  skipped {} ({why})", link.display());
        }
    };
    if undo {
        let o = shortcuts::undo(dir)?;
        println!("Restored {}.", n(o.changed));
        skipped(&o);
        return Ok(());
    }
    let s = shortcuts::find(dir, from)?;
    if json && !fix {
        println!("{}", shortcuts::scan_json(dir, &s));
        return Ok(());
    }
    for f in &s.found {
        println!(
            "{:<10}  {}{}\n            → {}",
            f.place.label(),
            f.link.display(),
            if f.broken { "  (broken)" } else { "" },
            f.new_target.display()
        );
    }
    if s.unmatched > 0 {
        let verb = if s.unmatched == 1 { "leads" } else { "lead" };
        println!("{} {verb} to items not in the synced folder; not changed.", n(s.unmatched));
    }
    if s.found.is_empty() {
        println!("Nothing found.");
    } else if fix {
        let o = shortcuts::fix(dir, &s.found)?;
        println!("Updated {}. Undo: oneup shortcuts --undo", n(o.changed));
        skipped(&o);
    } else {
        println!("Update: oneup shortcuts --fix");
    }
    Ok(())
}

/// `oneup shared`: the sharing audit (`oneup_app::sharing`).
async fn shared_cmd(dir: &Path, cmd: Option<&SharedCmd>, list: &SharedList) -> Result<()> {
    use oneup_app::sharing;
    let graph = sharing::graph(dir)?;
    let offset = activity::local_offset();
    let day = |ms: Option<i64>| ms.map_or_else(|| "–".to_string(), |t| activity::when(t, offset));
    if let Some(SharedCmd::Stop(c) | SharedCmd::Expire { change: c, .. }) = cmd
        && c.yes
    {
        setup::require_test_account(dir)?;
    }
    // Whatever the command, changes an earlier one left unsettled are
    // settled first (`sharing::begin`). Notes go to stderr: stdout may be JSON.
    let mut store = setup::open_store(dir, 4 * 1024)?;
    let mode = if cmd.is_some() { sharing::Mode::Change } else { sharing::Mode::Look };
    let begun = sharing::begin(dir, &mut store, &graph, mode).await?;
    for line in sharing::settled_text(begun.settled) {
        eprintln!("{line}");
    }
    if let Some(c) = cmd {
        let (change, at) = match c {
            SharedCmd::Stop(change) => (change, oneup_gate::sharing::Change::Stop),
            SharedCmd::Expire { change, on } => {
                (change, oneup_gate::sharing::Change::Expire(sharing::end_of_day(on, sharing::local_offset_on)?))
            }
        };
        let lock = begun.lock.as_ref().context("the sharing lock wasn't taken")?;
        let ask = sharing::Ask {
            item: &change.item,
            permission: &change.permission,
            expect: change.expect,
            change: at,
            yes: change.yes,
            experimental: oneup_app::config::load_experimental(dir)?,
            now_ms: time::OffsetDateTime::now_utc().unix_timestamp() * 1000,
        };
        match sharing::change(&mut store, &graph, lock, &ask).await? {
            sharing::Outcome::Would { what, code } if code.is_empty() => bail!("{what}"),
            sharing::Outcome::Would { what, code } => println!("{}", sharing::would_text(&what, &code)),
            sharing::Outcome::Done(msg) => println!("{msg}"),
        }
        return Ok(());
    }
    if list.with_me {
        let found = sharing::with_me_json(&graph, sharing::WITH_ME_MAX).await?;
        if list.json {
            println!("{found}");
        } else {
            for line in sharing::with_me_text(&found, &day) {
                println!("{line}");
            }
        }
        return Ok(());
    }
    if list.scan {
        let n = sharing::scan(&mut store, &graph).await?;
        if !list.json {
            println!("{}", sharing::scanned_text(n));
        }
    }
    if list.json {
        // One page; `next` says where the following one starts (--after).
        let p = sharing::list_page(&mut store, &graph, list.after.as_deref(), list.limit.max(1), sharing::PAGE_CHECKS)
            .await?;
        println!("{}", sharing::page_json(&p));
        return Ok(());
    }
    // One page, and how to go on (`--after`): one run's cost stays bounded.
    for line in sharing::listing_text(&mut store, &graph, list.after.as_deref(), &day).await? {
        println!("{line}");
    }
    Ok(())
}

/// An approval code: the 16 hex digits a safety stop prints.
/// `oneup updates`: shows or changes `[updates]`; `check` looks for a new
/// version now, as the settings window's Check now does.
fn updates_cmd(dir: &Path, auto: Option<bool>, channel: Option<&str>, check: bool) -> Result<()> {
    let mut u = oneup_app::config::load_updates(dir)?;
    if auto.is_some() || channel.is_some() {
        if let Some(a) = auto {
            u.auto = a;
        }
        if let Some(c) = channel {
            u.channel = Some(c.to_string());
        }
        oneup_app::config::save_updates(dir, &u)?;
    }
    println!(
        "Updates: {}; {}.",
        if u.auto { "installed by themselves" } else { "installed when you choose" },
        if oneup_app::updates::previews_wanted(&u) { "preview versions too" } else { "stable versions only" }
    );
    if check {
        let Some(um) = oneup_app::updates::manager(dir)? else {
            bail!(
                "this copy doesn't update itself (it wasn't installed with OneUpDrive's installer, or it has no release feed)"
            );
        };
        match oneup_app::updates::check(um)? {
            None => println!("This is the latest version."),
            Some(r) => {
                let told = oneup_sys::signal::raise(&oneup_app::updates::check_signal(dir)).unwrap_or(false);
                println!(
                    "Version {} is downloaded and checked. {}",
                    r.version,
                    if told {
                        "The OneUpDrive icon installs it.".to_string()
                    } else {
                        oneup_app::t!("Start OneUpDrive and check again to install it.")
                    }
                );
            }
        }
    }
    Ok(())
}

/// A sync interval in minutes, or `off`.
fn parse_interval(s: &str) -> Result<u32, String> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("off") {
        return Ok(0);
    }
    let n: u64 = s.parse().map_err(|_| "expected a number of minutes, or off".to_string())?;
    oneup_app::pace::check_minutes(n).map_err(|e| e.to_string())
}

fn parse_code(s: &str) -> Result<u64, String> {
    u64::from_str_radix(s.trim(), 16).map_err(|_| "expected the 16-character code the safety stop printed".into())
}

#[derive(clap::Args)]
struct ProfileArg {
    /// How much memory OneUpDrive may use for caching
    #[arg(long, value_enum, default_value_t = MemoryProfile::Balanced)]
    memory_profile: MemoryProfile,
}

#[derive(Clone, Copy, ValueEnum)]
enum MemoryProfile {
    Minimal,
    Balanced,
    Performance,
}

impl MemoryProfile {
    /// As in config.toml.
    fn name(self) -> &'static str {
        match self {
            MemoryProfile::Minimal => "minimal",
            MemoryProfile::Balanced => "balanced",
            MemoryProfile::Performance => "performance",
        }
    }

    fn cache_kib(self) -> u32 {
        match self {
            MemoryProfile::Minimal => 4 * 1024,
            MemoryProfile::Balanced => 16 * 1024,
            MemoryProfile::Performance => 64 * 1024,
        }
    }

    /// Read buffer for hashing files (`plan --verify`).
    fn hash_buffer(self) -> usize {
        match self {
            MemoryProfile::Minimal => 256 * 1024,
            MemoryProfile::Balanced => 1024 * 1024,
            MemoryProfile::Performance => 4 * 1024 * 1024,
        }
    }
}

fn data_dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.data_dir {
        Some(d) => Ok(d.clone()),
        None => test_account::default_dir(),
    }
}

fn db_path(cli: &Cli) -> Result<PathBuf> {
    Ok(data_dir(cli)?.join("state.db"))
}

fn open_store(cli: &Cli, profile: MemoryProfile) -> Result<Store> {
    setup::open_store(&data_dir(cli)?, profile.cache_kib())
}

/// The data folder's sign-in (see [`setup::auth`]).
fn auth(cli: &Cli, http: &reqwest::Client) -> Result<Arc<Auth>> {
    setup::auth(&data_dir(cli)?, cli.client_id.as_deref(), http)
}

fn http() -> Result<reqwest::Client> {
    setup::http()
}

/// The command-line tool's work is one large future (one arm per command);
/// Windows gives the main thread 1 MiB of stack, which a debug build of it
/// outgrows. So it runs on a thread with more, as do the runtime's workers.
const STACK: usize = 16 << 20;

fn main() -> Result<()> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(STACK)
                .build()
                .context("starting the async runtime")?
                .block_on(run())
        })
        .context("starting the main thread")?
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the command panicked")))
}

async fn run() -> Result<()> {
    setup::tls();
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "org-pilot") {
        let args = oneup_app::org_pilot::Args::parse_from(std::env::args_os().skip(1));
        return oneup_app::org_pilot::run(args).await;
    }
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| level.into()))
        .with_writer(std::io::stderr)
        .init();

    if matches!(cli.cmd, Cmd::OrgCheck(_)) && cli.data_dir.is_some() {
        bail!("org-check does not use a data folder");
    }

    if let Some(dir) = &cli.data_dir
        && oneup_app::vaultpair::is_child_dir(dir)
        && matches!(
            cli.cmd,
            Cmd::Login(_)
                | Cmd::Logout
                | Cmd::Mirror(_)
                | Cmd::Scan(_)
                | Cmd::Observe(_)
                | Cmd::Plan(_)
                | Cmd::Sync(_)
                | Cmd::OnDemand { .. }
                | Cmd::Cloud(_)
                | Cmd::Migrate(_)
                | Cmd::Vault(_)
                | Cmd::Shared { .. }
        )
    {
        bail!(
            "that's a vault's or a folder pair's data folder; this command works on the main data folder \
             (see `oneup vault`, `oneup pair`)"
        );
    }
    match &cli.cmd {
        Cmd::Login(args) => {
            let dir = data_dir(&cli)?;
            let saved = organization::read(&dir)?;
            if let (Some(tenant), Some(user)) = (&args.tenant, &args.user) {
                let client = cli
                    .client_id
                    .as_deref()
                    .or(saved.as_ref().map(|a| a.client.as_str()))
                    .or(setup::BUILT_CLIENT_ID)
                    .context("Set ONEUP_CLIENT_ID or pass --client-id.")?;
                login_work(
                    &dir,
                    organization::Account {
                        tenant: tenant.clone(),
                        user: user.clone(),
                        client: client.to_ascii_lowercase(),
                    },
                )
                .await
            } else if let Some(account) = saved {
                anyhow::ensure!(
                    !args.test_account && !args.shared_folders,
                    "Use oneup login to renew this work sign-in."
                );
                if let Some(client) = &cli.client_id {
                    anyhow::ensure!(
                        client.eq_ignore_ascii_case(&account.client),
                        "This work account uses a different application ID."
                    );
                }
                login_work(&dir, account).await
            } else if args.test_account {
                login_test_account(&cli, args.shared_folders).await
            } else {
                login(&cli, args.shared_folders).await
            }
        }
        Cmd::Organization { cmd } => browse_work(&data_dir(&cli)?, cmd).await,
        Cmd::Logout => {
            let dir = data_dir(&cli)?;
            if let Some(account) = organization::read(&dir)? {
                agent::stop(&dir).await?;
                let _lock = DirLock::acquire(&dir)?;
                let _pin = organization::pin_data(&dir)?;
                account.auth(&dir, true)?.sign_out().await?;
                println!("Signed out of the work account. The pair and local files were kept.");
                return Ok(());
            }
            auth(&cli, &http()?)?.sign_out().await?;
            // Without its marker, the folder reverts to read-only.
            test_account::remove(&data_dir(&cli)?)?;
            match std::fs::remove_file(data_dir(&cli)?.join(oneup_app::accounts::SIGNED_IN_FILE)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            println!("Signed out. The local mirror was kept; delete {} to remove it.", data_dir(&cli)?.display());
            Ok(())
        }
        Cmd::Mirror(args) => mirror(&cli, args).await,
        Cmd::Scan(args) => scan(&cli, args).await,
        Cmd::Observe(p) => observe(&cli, p.memory_profile).await,
        Cmd::Plan(args) => plan(&cli, args).await,
        Cmd::Status(p) => {
            agent::status(&data_dir(&cli)?).await?;
            status(&cli, p.memory_profile)
        }
        Cmd::Problems { json } => oneup_app::problems::show(&data_dir(&cli)?, *json).await,
        Cmd::SetupFiles { side, after, path, sync, acknowledge, refresh } => {
            let dir = data_dir(&cli)?;
            let side = match side.as_str() {
                "local" => "l",
                "cloud" => "r",
                _ => "m",
            };
            if *refresh {
                if side != "m" {
                    bail!("--refresh requires --side missing");
                }
                oneup_app::initial::collect_missing(&dir)?;
            }
            if *acknowledge && side != "m" {
                bail!("--acknowledge requires --side missing");
            }
            if sync.is_some() && side == "m" {
                bail!("use --acknowledge for missing items");
            }
            if let Some(path) = path {
                let selected = if *acknowledge { true } else { sync.context("choose --sync or --acknowledge")?.on() };
                let store = setup::open_store(&dir, 1024)?;
                let path = format!("/{}", path.trim_matches('/'));
                let key = store
                    .read(|o| match side {
                        "l" => {
                            Ok(oneup_app::resolve::local_at(o, &path)?.map(|l| oneup_store::initial::local_key(l.0)))
                        }
                        "r" => Ok(oneup_app::resolve::remote_at(o, &path)?.map(|r| format!("r:{}", r.0))),
                        _ => o.initial_key_at(side, &path),
                    })?
                    .context("item not in initial choices")?;
                drop(store);
                oneup_app::initial::select(&dir, &key, selected)?;
                agent::nudge(&dir).await;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&oneup_app::initial::page(&dir, side, after.as_deref().unwrap_or(""))?)?
            );
            Ok(())
        }
        Cmd::SharedSettings { action, code, automatic } => {
            let dir = data_dir(&cli)?;
            if action == "disable" {
                return oneup_app::shared_settings::disable(&dir);
            }
            setup::require_test_account(&dir)?;
            let http = http()?;
            let auth = auth(&cli, &http)?;
            let graph = Graph::new(http, auth, oneup_graph::Aimd::new(2, 4));
            match action.as_str() {
                "review" => println!(
                    "{}",
                    serde_json::to_string_pretty(&oneup_app::shared_settings::preview(&dir, &graph).await?)?
                ),
                "import" => {
                    oneup_app::shared_settings::import(
                        &dir,
                        &graph,
                        code.as_deref().context("review first, then pass --code")?,
                        *automatic,
                    )
                    .await?;
                    agent::nudge(&dir).await;
                }
                "publish" => {
                    oneup_app::shared_settings::publish(
                        &dir,
                        &graph,
                        code.as_deref().context("review first, then pass --code")?,
                        *automatic,
                    )
                    .await?
                }
                _ => bail!("unknown shared settings action"),
            }
            Ok(())
        }
        Cmd::Pause { folder: Some(f), .. } => {
            rules::pause_folder(&data_dir(&cli)?, &open_store(&cli, MemoryProfile::Balanced)?, f, true).await
        }
        Cmd::Resume { folder: Some(f), .. } => {
            rules::pause_folder(&data_dir(&cli)?, &open_store(&cli, MemoryProfile::Balanced)?, f, false).await
        }
        Cmd::Pause { only, for_minutes, .. } => agent::pause(&data_dir(&cli)?, direction(*only), *for_minutes).await,
        Cmd::Resume { only, .. } => agent::resume(&data_dir(&cli)?, direction(*only)).await,
        Cmd::Approve { code } => agent::answer(&data_dir(&cli)?, *code, oneup_ipc::Answer::Approve).await,
        Cmd::Keep { code } => agent::answer(&data_dir(&cli)?, *code, oneup_ipc::Answer::Keep).await,
        Cmd::Discard { code } => agent::answer(&data_dir(&cli)?, *code, oneup_ipc::Answer::Discard).await,
        Cmd::SyncNow { path } => {
            let first = match path {
                Some(p) => {
                    let store = open_store(&cli, MemoryProfile::Balanced)?;
                    let pair = sync::pairing(&store)?;
                    let rel = activity::normalize(&activity::within(&pair.local, p)?);
                    Some(rel.trim_start_matches('/').to_string()).filter(|r| !r.is_empty())
                }
                None => None,
            };
            agent::sync_now(&data_dir(&cli)?, first).await
        }
        Cmd::RefreshExplorerEntry { repair } => {
            let store = open_store(&cli, MemoryProfile::Minimal)?;
            let pair = sync::pairing(&store)?;
            let Some(token) = store.read(|o| o.meta_get("sync.token"))? else { return Ok(()) };
            if *repair {
                use oneup_app::syncroot::Repair;
                match oneup_app::syncroot::repair(&pair.local, &token, &store)? {
                    Repair::NotNeeded => {}
                    Repair::Repaired => println!("the folder was registered for Files On-Demand again"),
                    Repair::Refused(why) => bail!("the folder wasn't registered again: {why}"),
                }
            }
            if oneup_app::syncroot::refresh(&pair.local, &token)? {
                println!("the folder's Explorer entry was brought up to date");
            }
            Ok(())
        }
        Cmd::MoveIdentity { then_start: true, tray_args } => {
            oneup_app::install::move_then_start(tray_args).await;
            Ok(())
        }
        Cmd::MoveIdentity { .. } => {
            use oneup_app::install::MovedIdentity;
            match oneup_app::install::move_identity().await? {
                MovedIdentity::NothingToDo => println!("No development package."),
                MovedIdentity::Moved { folders } => println!("Moved {folders} folders. Development package removed."),
                MovedIdentity::Kept { why } => bail!("{}", MovedIdentity::kept_message(&why)),
            }
            Ok(())
        }
        Cmd::DevShellRoot { folder, remove } => {
            let sid = oneup_sys::pipe::current_user_sid()?;
            let id = oneup_cfapi::shell::root_id(&sid, "devtoken00000000");
            if *remove {
                oneup_cfapi::shell::unregister(&id)?;
                println!("unregistered {id}");
            } else {
                std::fs::create_dir_all(folder)?;
                let icon = format!("{},0", oneup_app::launch::sibling("oneupd.exe")?.display());
                oneup_cfapi::shell::register(folder, &id, "devtoken00000000", "OneUpDrive (test)", &icon, "0.1.0")?;
                println!("registered {id}");
                println!("Cloud Files sees: {:?}", oneup_cfapi::provider::registration(folder));
            }
            Ok(())
        }
        Cmd::ShellVerb { verb, path } => shellverb::run(verb, path).await,
        Cmd::DevIdentity { register, remove } => {
            if *register {
                use oneup_app::identity::DevRegistration;
                match oneup_app::identity::register_dev()? {
                    DevRegistration::Done(at) => {
                        println!("Registered for the programs in {} (new processes get identity).", at.display())
                    }
                    DevRegistration::Pending(at) => println!(
                        "Re-registering for the programs in {} once every OneUpDrive program has exited \
                         (stop the agents and the tray; check with `oneup dev-identity`).",
                        at.display()
                    ),
                }
            } else if *remove {
                oneup_app::install::only_this_program_running()?;
                let done = oneup_app::identity::remove_unowned()?;
                if done.kept > 0 {
                    bail!("A folder is registered with this package. Turn Files On-Demand off for it first.");
                }
                println!("{}", if done.removed > 0 { "Removed." } else { "Wasn't registered." });
            } else {
                println!("{}", oneup_sys::identity::package_name().unwrap_or_else(|| "no package identity".into()));
            }
            Ok(())
        }
        Cmd::Start => {
            let dir = data_dir(&cli)?;
            agent::start(&dir).await?;
            for (what, why) in oneup_app::launch::start_others(&dir).await {
                println!("{what}: {why}");
            }
            Ok(())
        }
        Cmd::Watch { json } => hooks_cmd::watch(&data_dir(&cli)?, *json).await,
        Cmd::Hooks { cmd } => {
            let dir = data_dir(&cli)?;
            match cmd {
                None => hooks_cmd::list(&dir),
                Some(HooksCmd::Pause) => hooks_cmd::pause(&dir, true).await,
                Some(HooksCmd::Resume) => hooks_cmd::pause(&dir, false).await,
                Some(HooksCmd::On { name }) => hooks_cmd::enable(&dir, name, true).await,
                Some(HooksCmd::Off { name }) => hooks_cmd::enable(&dir, name, false).await,
            }
        }
        Cmd::Stop => {
            let dir = data_dir(&cli)?;
            for p in oneup_app::pairs::list(&dir) {
                if agent::current(&p.dir).await.ok().flatten().is_some() {
                    println!("Folder pair {}:", p.name);
                    agent::stop(&p.dir).await?;
                }
            }
            agent::stop(&dir).await
        }
        Cmd::Tray => {
            oneup_app::launch::start_tray(&data_dir(&cli)?)?;
            println!("The OneUpDrive icon is in the notification area (it may be in the overflow, under ^).");
            Ok(())
        }
        Cmd::Autostart { state } => agent::autostart(&data_dir(&cli)?, state.map(Toggle::on)),
        Cmd::Rules {
            cloud,
            on,
            off,
            add,
            remove,
            pin,
            unpin,
            allow_downloads,
            exclude_path,
            include_path,
            yes,
            suggest,
            profile,
        } => {
            let dir = data_dir(&cli)?;
            if *suggest {
                return rules::suggest(&dir, &open_store(&cli, profile.memory_profile)?);
            }
            if let Some(p) = exclude_path {
                return rules::exclude_path(&dir, &open_store(&cli, profile.memory_profile)?, p, *yes).await;
            }
            if let Some(p) = include_path {
                return rules::include_path(&dir, &open_store(&cli, profile.memory_profile)?, p).await;
            }
            let changes = rules::Changes {
                cloud: cloud.clone(),
                on: on.clone(),
                off: off.clone(),
                add: add.clone(),
                remove: remove.clone(),
                pin: pin.clone(),
                unpin: unpin.clone(),
                yes: *yes,
                allow_downloads: *allow_downloads,
            };
            rules::run(&dir, &open_store(&cli, profile.memory_profile)?, &changes).await
        }
        Cmd::Settings {
            upload_kib,
            download_kib,
            memory,
            background,
            pause_on_metered,
            pause_on_battery_saver,
            pause_on_full_screen,
            pause_on_full_screen_video,
            quiet_hours,
            cap_hours,
            tray_icon,
            hold_busy_files,
            busy_changes,
            busy_window_s,
            busy_quiet_s,
            busy_max_s,
            compact_database,
            experimental,
            tuning,
            sync_interval,
            keep_push,
        } => {
            let changes = settings::Changes {
                upload_kib: *upload_kib,
                download_kib: *download_kib,
                memory: memory.map(MemoryProfile::name),
                background: background.map(Toggle::on),
                pause_on_metered: pause_on_metered.map(Toggle::on),
                pause_on_battery_saver: pause_on_battery_saver.map(Toggle::on),
                pause_on_full_screen: pause_on_full_screen.map(Toggle::on),
                pause_on_full_screen_video: pause_on_full_screen_video.map(Toggle::on),
                quiet_hours: quiet_hours.clone(),
                cap_hours: cap_hours.clone(),
                tray_icon: tray_icon.map(Toggle::on),
                hold_busy_files: hold_busy_files.map(Toggle::on),
                busy_changes: *busy_changes,
                busy_window_s: *busy_window_s,
                busy_quiet_s: *busy_quiet_s,
                busy_max_s: *busy_max_s,
                compact_database: compact_database.map(Toggle::on),
                experimental: experimental.map(Toggle::on),
                tuning: tuning.clone(),
                sync_interval: *sync_interval,
                keep_push: keep_push.map(Toggle::on),
            };
            settings::run(&data_dir(&cli)?, &changes).await
        }
        Cmd::Space { free_unused_days, free_when_low, low_disk_percent } => {
            let dir = data_dir(&cli)?;
            let mut s = oneup_app::config::load_space(&dir)?;
            let before = s.clone();
            if let Some(d) = free_unused_days {
                s.free_unused_days = u32::try_from(*d).unwrap_or(u32::MAX);
            }
            if let Some(t) = free_when_low {
                s.free_when_low = t.on();
            }
            if let Some(p) = low_disk_percent {
                if !(1..=50).contains(p) {
                    anyhow::bail!("--low-disk-percent must be between 1 and 50");
                }
                s.low_disk_percent = *p;
            }
            if s != before {
                oneup_app::config::save_space(&dir, &s)?;
                agent::nudge(&dir).await;
            }
            match s.free_unused_days {
                0 => println!("Files not used for a while: kept on this PC."),
                d => println!("Files not used for {d} days: made online-only (their content stays in OneDrive)."),
            }
            if s.free_when_low {
                println!(
                    "When less than {}% of the disk is free: the files unused for longest are made online-only.",
                    s.low_disk_percent
                );
            } else {
                println!("When the disk runs low: nothing happens by itself.");
            }
            println!(
                "Files set to \"Always keep on this device\" are never freed. Needs Files On-Demand (`oneup on-demand on`)."
            );
            Ok(())
        }
        Cmd::Apps { files: Some(which), .. } => {
            let dir = data_dir(&cli)?;
            // A program as listed (its friendly name) or by its file name.
            let exe = if which.is_empty() {
                None
            } else {
                let s = oneup_app::apps::summary(&dir, 90)?;
                let apps = s["apps"].as_array().cloned().unwrap_or_default();
                let found = apps.iter().find(|a| {
                    // A program's display name ("Word") isn't a file name.
                    a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(which))
                        || a["exe"].as_str().is_some_and(|e| oneup_sync::same_name(e, which))
                });
                Some(found.and_then(|a| a["exe"].as_str()).unwrap_or(which).to_string())
            };
            let list = oneup_app::apps::recent_files(&dir, exe.as_deref(), 100)?;
            let list = list.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No files noted yet.");
            }
            let offset = activity::local_offset();
            for f in list.iter().rev() {
                println!(
                    "{}  {:<8} {:<28} {}",
                    activity::when(f["at_ms"].as_i64().unwrap_or(0), offset),
                    f["kind"].as_str().unwrap_or_default(),
                    f["name"].as_str().unwrap_or_default(),
                    f["path"].as_str().unwrap_or_default()
                );
            }
            Ok(())
        }
        Cmd::Apps { days, .. } => {
            let s = oneup_app::apps::summary(&data_dir(&cli)?, *days)?;
            let apps = s["apps"].as_array().cloned().unwrap_or_default();
            if apps.is_empty() {
                println!("No program has changed or opened files in the synced folder in that time.");
            } else {
                println!("{:<36} {:>8} {:>8} {:>10}", "Program", "changed", "opened", "size");
                for a in apps {
                    println!(
                        "{:<36} {:>8} {:>8} {:>10}",
                        a["name"].as_str().unwrap_or_default(),
                        a["changed"].as_i64().unwrap_or(0),
                        a["opened"].as_i64().unwrap_or(0),
                        oneup_app::versions::size(a["bytes"].as_u64().unwrap_or(0)),
                    );
                }
            }
            if !oneup_app::config::load_agent(&data_dir(&cli)?)?.track_apps {
                println!(
                    "(Noting programs is off: `[agent] track_apps = true` in config.toml, or the settings window, turns it on.)"
                );
            }
            Ok(())
        }
        Cmd::Largest { count } => {
            let size = oneup_app::versions::size;
            let list = oneup_app::settingsapi::largest(&data_dir(&cli)?, (*count).clamp(1, 1000))?;
            if list.is_empty() {
                println!("No files listed yet (the background agent lists your OneDrive when it starts).");
            }
            for l in list {
                println!("{:>10}  {:<13} {}", size(u64::try_from(l.size).unwrap_or(0)), l.state.name(), l.path);
            }
            Ok(())
        }
        Cmd::Find(args) => find::run(&data_dir(&cli)?, cli.client_id.as_deref(), args).await,
        Cmd::Search { onedrive, hotkey, local_drives, network_shares, pause_index, compact_index } => find::settings(
            &data_dir(&cli)?,
            onedrive.map(Toggle::on),
            hotkey.as_deref(),
            local_drives.map(Toggle::on),
            network_shares.map(Toggle::on),
            pause_index.map(Toggle::on),
            *compact_index,
        ),
        Cmd::DriveIndexWorker => oneup_app::search::drives::worker(&data_dir(&cli)?),
        Cmd::Duplicates { cmd, json, count, after, hash_local, max_files } => {
            let dir = data_dir(&cli)?;
            let store = open_store(&cli, MemoryProfile::Balanced)?;
            match cmd {
                Some(DupCmd::Remove { paths, yes, expect }) => {
                    let a = duplicates_cmd::Remove { paths, yes: *yes, expect: expect.as_deref() };
                    duplicates_cmd::remove(&dir, store, a).await
                }
                Some(DupCmd::Cancel) => duplicates_cmd::cancel(&dir, store).await,
                None if *hash_local => duplicates_cmd::hash_local(&dir, store, *max_files).await,
                None => duplicates_cmd::list(&dir, &store, *json, *count, after.as_deref()),
            }
        }
        Cmd::Safety { max_changes, max_percent, content_guard } => {
            let mut store = open_store(&cli, MemoryProfile::Balanced)?;
            let s = oneup_app::versions::Safety {
                max_changes: *max_changes,
                max_percent: *max_percent,
                content_guard: *content_guard,
            };
            oneup_app::versions::set_safety(&mut store, &s)?;
            let p = oneup_app::versions::policy(&store)?;
            println!("Safety stops (sync stops and asks you first):");
            println!(
                "  deletions, replacements and moves  more than {} on one side, or more than {}% of all synced \
                 items (over 20)",
                p.max_count, p.max_percent
            );
            match p.max_suspicious {
                0 => println!("  content guard                      off"),
                n => println!(
                    "  content guard                      more than {n} edited files that no longer look like their type"
                ),
            }
            if agent::nudge(&data_dir(&cli)?).await {
                println!("The background agent uses them from its next round.");
            }
            Ok(())
        }
        Cmd::History { path, open, restore } => history(path, *open, *restore).await,
        Cmd::Rewind { set_history_days, set_history_changes, profile, .. }
            if set_history_days.is_some() || set_history_changes.is_some() =>
        {
            let mut store = open_store(&cli, profile.memory_profile)?;
            oneup_app::rewind::set_history(&mut store, *set_history_days, *set_history_changes)?;
            match store.read(oneup_app::rewind::history_keep)? {
                Some(k) => println!("History kept for rewinds: {} days, at most {} changes.", k.days, k.rows),
                None => println!("Rewinding is off: no history is kept."),
            }
            Ok(())
        }
        Cmd::Rewind { folder, to, before_stop, start, expect, cancel, approve, json, profile, .. } => {
            let dir = data_dir(&cli)?;
            let code = |c: &String| u64::from_str_radix(c, 16).ok().filter(|_| c.len() == 16).context("not a code");
            let expect = expect.as_ref().map(code).transpose()?;
            let approve = approve.as_ref().map(code).transpose()?;
            let ask = RewindAsk {
                folder: folder.as_deref(),
                to: to.as_deref(),
                before_stop: before_stop.as_deref(),
                start: *start,
                expect,
                approve,
                cancel: *cancel,
                json: *json,
            };
            rewind(&dir, open_store(&cli, profile.memory_profile)?, ask).await
        }
        Cmd::Conflicts { path, keep, json, profile } => {
            conflicts(
                &data_dir(&cli)?,
                open_store(&cli, profile.memory_profile)?,
                path.as_deref(),
                keep.as_deref(),
                *json,
            )
            .await
        }
        Cmd::RecycleBin { restore, json, profile } => {
            recycle_bin(&data_dir(&cli)?, open_store(&cli, profile.memory_profile)?, *restore, *json).await
        }
        Cmd::OnedriveApp { add, remove, top_files } => {
            let dir = data_dir(&cli)?;
            let mut a = oneup_app::config::load_onedrive_app(&dir)?;
            let norm = |p: &str| format!("/{}", p.trim_matches(['/', '\\']).replace('\\', "/"));
            for p in add {
                let p = norm(p);
                if p == "/" {
                    bail!("give a folder, like /Office");
                }
                if !a.folders.iter().any(|f| oneup_sync::same_name(f, &p)) {
                    a.folders.push(p);
                }
            }
            for p in remove {
                let p = norm(p);
                a.folders.retain(|f| !oneup_sync::same_name(f, &p));
            }
            if let Some(t) = top_files {
                a.top_files = t.on();
            }
            if !add.is_empty() || !remove.is_empty() || top_files.is_some() {
                oneup_app::config::save_onedrive_app(&dir, &a)?;
                agent::nudge(&dir).await;
            }
            if a.folders.is_empty() {
                println!("Nothing is left to the OneDrive app (`oneup onedrive-app --add /Office`).");
            } else {
                println!("Left to the OneDrive app (OneUpDrive doesn't touch them): {}", a.folders.join(", "));
                if a.top_files {
                    println!("...and the files at the top of your OneDrive.");
                }
                println!(
                    "In the OneDrive app: Settings > Account > Choose folders, and tick only these. Its folder on this PC \
                     must be apart from OneUpDrive's. Then double-clicking an Office file there opens it with AutoSave."
                );
            }
            Ok(())
        }
        Cmd::OfficeProps { path } => {
            let p = oneup_app::item::office_props(path).await?;
            let hex: String = p.sha256.iter().map(|b| format!("{b:02x}")).collect();
            println!("uri={}\ninsync={}\nsha256={hex}", p.uri, u8::from(p.in_sync));
            Ok(())
        }
        Cmd::DevTree { rel, find } => {
            let dir = data_dir(&cli)?;
            let v = match find {
                Some(q) => oneup_app::filetree::find(&dir, q, 50)?,
                None => oneup_app::filetree::list(&dir, rel, &[])?,
            };
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(())
        }
        Cmd::OfficeOpener { state, explain } => {
            use oneup_app::officeopen;
            if let Some(path) = explain {
                match officeopen::choose(path).await {
                    officeopen::Choice::Cloud(uri) => println!("Opens from OneDrive, with AutoSave ({uri})."),
                    officeopen::Choice::Local(why) => println!("Opens on this PC in Office as usual: {why}."),
                }
                return Ok(());
            }
            match state.map(Toggle::on) {
                Some(true) => {
                    let exe = oneup_app::launch::sibling("oneup-open.exe")?;
                    let types = officeopen::register(&exe)?;
                    if types.is_empty() {
                        bail!("Office isn't installed for Word, Excel or PowerPoint files here");
                    }
                    println!(
                        "OneUpDrive can now open .{} files. Windows lets only you choose the default program: \
                         in Default apps (opening now), set OneUpDrive for the types you want.",
                        types.join(", .")
                    );
                    officeopen::choose_in_settings()?;
                }
                Some(false) => {
                    let was = officeopen::unregister()?;
                    if was.is_empty() {
                        println!("OneUpDrive no longer opens Office files.");
                    } else {
                        println!(
                            "OneUpDrive no longer opens Office files. It was the default for .{}: Windows asks \
                             which program to use the next time you open one (pick Word, Excel or PowerPoint).",
                            was.join(", .")
                        );
                    }
                }
                None => {
                    let d = officeopen::defaults();
                    println!(
                        "{}; default program for: {}.",
                        if officeopen::is_registered() { "Offered to Windows" } else { "Off" },
                        if d.is_empty() { "none".to_string() } else { format!(".{}", d.join(", .")) }
                    );
                }
            }
            Ok(())
        }
        Cmd::OfficeIntegration { state } => {
            let dir = data_dir(&cli)?;
            match state.map(Toggle::on) {
                Some(true) => {
                    let n = oneup_app::officeint::turn_on(&dir).await?;
                    println!(
                        "Office integration is on for {n} folder(s), experimentally. Open a Word, Excel or PowerPoint file \
                         there: if Word shows AutoSave switched on (and the title shows it's from OneDrive), it works."
                    );
                }
                Some(false) => {
                    oneup_app::officeint::turn_off(&dir)?;
                    println!("Office integration is off; Office opens files here as ordinary local files.");
                }
                None => println!(
                    "Office integration is {} (experimental; `oneup office-integration on|off`).",
                    if oneup_app::officeint::is_on(&dir) { "on" } else { "off" }
                ),
            }
            Ok(())
        }
        Cmd::Office { path, print } => {
            let uri = oneup_app::item::office_uri(path).await?;
            if *print {
                println!("{uri}");
            } else {
                oneup_app::item::launch(&uri)?;
            }
            Ok(())
        }
        Cmd::Share { path, edit } => {
            let link = oneup_app::item::share(path, *edit).await?;
            oneup_sys::clipboard::set_text(&link)?;
            println!(
                "{link}\n(copied: anyone with this link can {} it)",
                if *edit { "view and change" } else { "view" }
            );
            Ok(())
        }
        Cmd::Pin { path } => {
            rules::pin(&data_dir(&cli)?, &open_store(&cli, MemoryProfile::Balanced)?, path, true).await
        }
        Cmd::Free { path } => {
            rules::pin(&data_dir(&cli)?, &open_store(&cli, MemoryProfile::Balanced)?, path, false).await
        }
        Cmd::OnDemand { state } => {
            let dir = data_dir(&cli)?;
            let store = open_store(&cli, MemoryProfile::Balanced)?;
            match state.map(Toggle::on) {
                None => {
                    let pair = sync::pairing(&store)?;
                    let token = store.read(|o| o.meta_get("sync.token"))?.unwrap_or_default();
                    if oneup_app::ondemand::is_on(&pair.local, &token) {
                        let (need, _) = oneup_app::ondemand::off_needs(&store)?;
                        println!(
                            "Files On-Demand is on: {} of files are online-only.",
                            oneup_app::versions::size(need)
                        );
                    } else {
                        println!("Files On-Demand is off: every file is kept on this PC (`oneup on-demand on`).");
                    }
                    Ok(())
                }
                Some(true) => {
                    setup::require_test_account(&dir)?;
                    let _lock = DirLock::acquire(&dir)?;
                    let done = oneup_app::ondemand::turn_on(&store)?;
                    println!(
                        "Files On-Demand is on: {} folders and {} files are now placeholders that keep their content; {} changed files follow after their next upload. Nothing was removed from this PC.",
                        done.folders, done.files, done.left
                    );
                    println!("New files from OneDrive arrive online-only; `oneup start` serves them when opened.");
                    Ok(())
                }
                Some(false) => {
                    setup::require_test_account(&dir)?;
                    let _lock = DirLock::acquire(&dir)?;
                    let work = organization::read(&dir)?;
                    let _pin = work.as_ref().map(|_| organization::pin_data(&dir)).transpose()?;
                    let graph = if let Some(account) = &work {
                        organization::saved_graph(&dir, account, &store, Aimd::new(4, 8))?
                    } else {
                        let http = http()?;
                        let auth = auth(&cli, &http)?;
                        if !auth.is_signed_in()? {
                            bail!("not signed in; run `oneup login --test-account` first");
                        }
                        Arc::new(Graph::new(http, auth, Aimd::new(4, 8)))
                    };
                    let got = oneup_app::ondemand::turn_off(&dir, store, graph).await?;
                    println!(
                        "Files On-Demand is off: downloaded {}; every file is an ordinary file on this PC again.",
                        oneup_app::versions::size(got)
                    );
                    Ok(())
                }
            }
        }
        Cmd::Migrate(MigrateCmd::Check { json, profile }) => {
            migrate::check(&data_dir(&cli)?, &open_store(&cli, profile.memory_profile)?, *json)
        }
        Cmd::Migrate(MigrateCmd::Leftovers { clear, undo, json }) => {
            migrate::leftovers(&data_dir(&cli)?, &open_store(&cli, MemoryProfile::Balanced)?, *clear, *undo, *json)
        }
        Cmd::Migrate(MigrateCmd::FinishUnlink { step, yes, wait_minutes, json, profile }) => {
            use oneup_app::moveover::Step;
            let steps: Vec<Step> = match step {
                Some(UnlinkStep::Restart) => vec![Step::Restart],
                Some(UnlinkStep::Reset) => vec![Step::Reset],
                Some(UnlinkStep::Release) => vec![Step::Release],
                None => Step::ALL.to_vec(),
            };
            migrate::finish_unlink(&cli, &steps, *yes, *wait_minutes, *json, profile.memory_profile).await
        }
        Cmd::Cloud(CloudCmd::Prune { keep: true, .. }) => cloud_prune::keep(&data_dir(&cli)?).await,
        Cmd::Cloud(CloudCmd::Prune { yes, details, page, .. }) => {
            let dir = data_dir(&cli)?;
            let store = open_store(&cli, MemoryProfile::Balanced)?;
            let http = http()?;
            let auth = auth(&cli, &http)?;
            if !auth.is_signed_in()? {
                bail!("not signed in; run `oneup login --test-account` first");
            }
            let graph = Arc::new(Graph::new(http, auth, Aimd::new(4, 8)));
            cloud_prune::run(&dir, store, graph, *yes, details.as_deref(), *page).await
        }
        Cmd::Vault(v) => match v {
            VaultCmd::Create { folder } => vault::create(folder),
            VaultCmd::Ls { folder, path, recursive } => vault::ls(folder, path.as_deref(), *recursive),
            VaultCmd::Get { folder, path, dest } => vault::get(folder, path, dest),
            VaultCmd::Put { folder, src, path } => vault::put(folder, src, path),
            VaultCmd::Mkdir { folder, path } => vault::mkdir(folder, path),
            VaultCmd::Check { folder } => vault::check(folder),
            VaultCmd::Add { remote, folder, full_files, no_start } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(4, 8)));
                vault::add(&data_dir(&cli)?, graph, remote, folder, !*full_files, !*no_start).await
            }
            VaultCmd::List => vault::list(&data_dir(&cli)?).await,
            VaultCmd::Settings { name, interval, lock_after, lock_with_windows, keep_unsent } => vault::settings(
                &data_dir(&cli)?,
                name,
                *interval,
                *lock_after,
                lock_with_windows.map(Toggle::on),
                keep_unsent.map(Toggle::on),
            ),
            VaultCmd::Hello { name, state } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4)));
                vault::hello(&data_dir(&cli)?, graph, name, state.map(Toggle::on)).await
            }
            VaultCmd::New { remote, folder, full_files, no_start } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(4, 8)));
                vault::new(&data_dir(&cli)?, graph, remote, folder, !*full_files, !*no_start).await
            }
            VaultCmd::RecoveryKey { name } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4)));
                vault::recovery_key(&data_dir(&cli)?, graph, name).await
            }
            VaultCmd::ChangePassword { name, recovery_key } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4)));
                vault::change_password(&data_dir(&cli)?, graph, name, *recovery_key).await
            }
            VaultCmd::Unlock { name } => {
                let http = http()?;
                let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(4, 8)));
                vault::unlock(&data_dir(&cli)?, graph, name).await
            }
            VaultCmd::Lock { name } => vault::lock(&data_dir(&cli)?, name).await,
            VaultCmd::Remove { name, yes } => vault::remove(&data_dir(&cli)?, name, *yes).await,
        },
        Cmd::Pair(p) => {
            let dir = data_dir(&cli)?;
            let http = http()?;
            match p {
                PairCmd::List => pair::list(&dir).await,
                PairCmd::Remove { name, yes } => pair::remove(&dir, name, *yes).await,
                PairCmd::Shared => {
                    let graph = Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4));
                    pair::shared(&graph).await
                }
                PairCmd::Add { remote, folder, backup, on_demand, no_start } => {
                    let a = pair::Add {
                        cloud: oneup_app::pairs::Cloud::Path(remote.clone()),
                        folder,
                        backup: *backup,
                        on_demand: *on_demand,
                        start: !*no_start,
                        known: None,
                    };
                    pair::add(&dir, http.clone(), auth(&cli, &http)?, a).await
                }
                PairCmd::AddShared { name, folder, backup, on_demand, no_start } => {
                    let graph = Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4));
                    let s = pair::find_shared(&graph, name).await?;
                    let a = pair::Add {
                        cloud: oneup_app::pairs::Cloud::Shared(s),
                        folder,
                        backup: *backup,
                        on_demand: *on_demand,
                        start: !*no_start,
                        known: None,
                    };
                    pair::add(&dir, http.clone(), auth(&cli, &http)?, a).await
                }
                PairCmd::BackupPc { folders, two_way, no_start } => {
                    pair::backup_pc(&dir, http.clone(), auth(&cli, &http)?, folders, *two_way, !*no_start).await
                }
            }
        }
        Cmd::Updates { fetch: true, .. } => oneup_app::updates::fetch(&data_dir(&cli)?, std::io::stdout().lock()),
        Cmd::Updates { auto, channel, check, fetch: false } => {
            updates_cmd(&data_dir(&cli)?, auto.map(Toggle::on), channel.as_deref(), *check)
        }
        Cmd::Shortcuts { fix, undo, from, json } => {
            shortcuts_cmd(&data_dir(&cli)?, *fix, *undo, from.as_deref(), *json)
        }
        Cmd::Shared { cmd, list } => shared_cmd(&data_dir(&cli)?, cmd.as_ref(), list).await,
        Cmd::Accounts { add } => match add {
            Some(AccountsCmd::Add { name }) => {
                let dir = oneup_app::accounts::add(name)?;
                println!("Added {name}: its data folder is {}.", dir.display());
                println!(
                    "Sign it in from the settings window that opens (or `oneup --data-dir \"{}\" login`).",
                    dir.display()
                );
                oneup_app::launch::start_settings(&dir)
            }
            None => {
                for a in oneup_app::accounts::list() {
                    println!(
                        "{}{}: {}{}
  {}",
                        a.name,
                        if a.default { " (default)" } else { "" },
                        if a.signed_in { "signed in" } else { "not signed in" },
                        if a.test_account { ", test account" } else { "" },
                        a.dir.display()
                    );
                }
                Ok(())
            }
        },
        Cmd::Unpair { yes } => pair::unpair(&data_dir(&cli)?, *yes).await,
        Cmd::Flow { to } => pair::set_flow(
            &data_dir(&cli)?,
            to.map(|f| match f {
                FlowArg::Both => oneup_app::flow::Flow::TwoWay,
                FlowArg::Backup => oneup_app::flow::Flow::Backup,
            }),
        ),
        Cmd::Priority { first, last, remove } => rules::priority(&data_dir(&cli)?, first, last, remove).await,
        Cmd::Databases { wait, on, off, add, remove, exclude, keep_syncing, json, profile } => {
            let changes = databases_cmd::Changes {
                wait: wait.map(Toggle::on),
                on: on.clone(),
                off: off.clone(),
                add: add.clone(),
                remove: remove.clone(),
                exclude: exclude.clone(),
                keep_syncing: keep_syncing.clone(),
            };
            let store = open_store(&cli, profile.memory_profile)?;
            databases_cmd::run(&data_dir(&cli)?, &store, &changes, *json).await
        }
        Cmd::Explain { path, profile } => {
            rules::explain(&data_dir(&cli)?, open_store(&cli, profile.memory_profile)?, path).await
        }
        Cmd::Activity { path, limit, profile } => {
            activity::show(&open_store(&cli, profile.memory_profile)?, path.as_deref(), (*limit).max(1))
        }
        Cmd::Unsynced { cmd: None, profile } => oneup_app::unsynced::show(&open_store(&cli, profile.memory_profile)?),
        Cmd::Unsynced { cmd: Some(UnsyncedCmd::Resolve(r)), .. } => {
            let ask = unsynced_cmd::Ask {
                paths: &r.paths,
                all: r.all,
                expect: r.expect.as_deref(),
                choice: r.choice(),
                name: r.rename.as_deref(),
                yes: r.yes,
            };
            unsynced_cmd::resolve(&data_dir(&cli)?, open_store(&cli, r.profile.memory_profile)?, ask).await
        }
        Cmd::Offline { state: Some(t) } => agent::offline(&data_dir(&cli)?, t.on()).await,
        Cmd::Offline { state: None } => {
            agent::status(&data_dir(&cli)?).await?;
            netcmd::waiting(&open_store(&cli, MemoryProfile::Balanced)?, 30)
        }
        Cmd::Network { cmd: None } => netcmd::show(&data_dir(&cli)?),
        Cmd::Network {
            cmd:
                Some(NetworkCmd::Set {
                    target,
                    transfer,
                    small_mb,
                    upload_kib,
                    download_kib,
                    sync_interval,
                    keep_push,
                    budget_mb,
                }),
        } => {
            use oneup_app::network::Transfer;
            let changes = oneup_app::network::Changes {
                transfer: transfer.map(|t| match t {
                    TransferArg::Paused => Transfer::Paused,
                    TransferArg::Everything => Transfer::Everything,
                    TransferArg::Metadata => Transfer::Metadata,
                    TransferArg::Small => Transfer::Small,
                    TransferArg::Opened => Transfer::Opened,
                }),
                small_mb: *small_mb,
                upload_kib: *upload_kib,
                download_kib: *download_kib,
                interval: *sync_interval,
                keep_push: keep_push.map(Toggle::on),
                budget_mb: budget_mb.map(|n| n as u64),
            };
            netcmd::set(&data_dir(&cli)?, &target.target(), &changes).await
        }
        Cmd::Network { cmd: Some(NetworkCmd::AllowMore { mb }) } => agent::allow_data(&data_dir(&cli)?, *mb).await,
        Cmd::Network { cmd: Some(NetworkCmd::Waiting { limit }) } => {
            netcmd::waiting(&open_store(&cli, MemoryProfile::Balanced)?, *limit)
        }
        Cmd::Network { cmd: Some(NetworkCmd::Forget { target }) } => {
            netcmd::forget(&data_dir(&cli)?, &target.target()).await
        }
        Cmd::Verify(p) => verify(&cli, p.memory_profile),
        Cmd::Diagnose { top, profile } => diagnose(&cli, *top, profile.memory_profile),
        Cmd::Sync(args) => {
            let dir = data_dir(&cli)?;
            setup::require_test_account(&dir)?;
            let _lock = DirLock::acquire(&dir)?;
            let work = organization::read(&dir)?;
            let _pin = work.as_ref().map(|_| organization::pin_data(&dir)).transpose()?;
            let remote = if work.is_some() {
                anyhow::ensure!(args.remote.is_none(), "Select the work folder by drive and folder ID.");
                organization::check_local(&dir, &args.local)?;
                "/".to_owned()
            } else {
                anyhow::ensure!(
                    args.drive_id.is_none(),
                    "Sign in to a work or school account before selecting a drive ID."
                );
                args.remote.clone().context("Pass --remote to select the OneDrive folder.")?
            };
            let preset = exclusion_choice(&cli, args.exclude, args.profile.memory_profile)?;
            let mut store = open_store(&cli, args.profile.memory_profile)?;
            store.write(|o| o.meta_set("exclude_preset", preset.name()))?;
            let requests = oneup_app::config::load_agent(&dir).unwrap_or_default().requests();
            let graph = if let Some(account) = &work {
                organization::graph(
                    &dir,
                    account,
                    &mut store,
                    requests,
                    args.drive_id.as_deref().map(|drive| (drive, args.folder_id.as_deref())),
                )
                .await?
            } else {
                let http = http()?;
                let auth = auth(&cli, &http)?;
                if !auth.is_signed_in()? {
                    bail!("not signed in; run `oneup login --test-account` first");
                }
                Arc::new(Graph::new(http, auth, requests))
            };
            let opts = sync::Options {
                data_dir: dir.clone(),
                local: args.local.clone(),
                remote,
                dry_run: args.dry_run,
                preview_limit: args.limit,
                pair_only: args.pair_only,
                review_initial: args.review_initial,
                on_demand: args.on_demand,
                max_rounds: args.max_rounds.max(1),
                answers: sync::Answers {
                    approve: args.approve.clone(),
                    keep: args.keep.clone(),
                    discard: args.discard.clone(),
                    ..sync::Answers::default()
                },
            };
            sync::run(store, graph, preset.rules(), &opts).await
        }
        Cmd::Versions {
            older_than_days,
            max_gib,
            yes,
            set_min_days,
            set_max_gib,
            set_max_percent,
            set_rotate,
            set_overflow,
            set_keep_replaced,
            set_keep_removed,
            profile,
        } => {
            let _lock = DirLock::acquire(&data_dir(&cli)?)?;
            let mut store = open_store(&cli, profile.memory_profile)?;
            let changes = versions::Changes {
                min_days: *set_min_days,
                max_gib: *set_max_gib,
                max_percent: *set_max_percent,
                rotate: set_rotate.map(Toggle::on),
                overflow: set_overflow.map(|c| match c {
                    OverflowChoice::Hold => oneup_gate::OverflowPolicy::Hold,
                    OverflowChoice::Keep => oneup_gate::OverflowPolicy::Keep,
                    OverflowChoice::Discard => oneup_gate::OverflowPolicy::Discard,
                }),
                keep_replaced: set_keep_replaced.map(Toggle::on),
                keep_removed: set_keep_removed.map(Toggle::on),
            };
            if !changes.is_empty() {
                versions::set(&mut store, &changes)?;
                println!("{}", versions::describe(&store)?);
                return Ok(());
            }
            versions::versions(&store, *older_than_days, *max_gib, *yes)
        }
        Cmd::Restore { id, to, profile } => {
            let dir = data_dir(&cli)?;
            let mut store = open_store(&cli, profile.memory_profile)?;
            let at = oneup_app::restores::kept(&mut store, id, to.as_deref())?;
            if agent::nudge(&dir).await {
                println!("Restoring {at}; `oneup activity` says when it's done.");
            } else {
                println!("The next sync restores {at}, then sends it to OneDrive.");
            }
            Ok(())
        }
        Cmd::OrgCheck(args) => org_check::run(cli.client_id.as_deref(), args).await,
        Cmd::CloudCheck | Cmd::DevRemote(_) | Cmd::UploadBench { .. } => {
            let dir = data_dir(&cli)?;
            if test_account::load(&dir)?.is_none() {
                bail!(
                    "this developer command needs a test-account data folder (--data-dir); it never runs on your own account"
                );
            }
            let http = http()?;
            let graph = Arc::new(Graph::new(http.clone(), auth(&cli, &http)?, Aimd::new(2, 4)));
            match &cli.cmd {
                Cmd::DevRemote(c) => dev_remote::run(graph, c).await,
                Cmd::UploadBench { session_mib, rounds, smart_mib } => {
                    upload_bench::run(&dir, graph, *session_mib, *rounds, *smart_mib).await
                }
                _ => cloud_check::run(&dir, graph).await,
            }
        }
    }
}

/// What `oneup rewind` was asked.
struct RewindAsk<'a> {
    folder: Option<&'a str>,
    to: Option<&'a str>,
    before_stop: Option<&'a str>,
    start: bool,
    /// The code of the preview the user saw.
    expect: Option<u64>,
    /// Approve the rewind waiting, if its list still has this code.
    approve: Option<u64>,
    cancel: bool,
    json: bool,
}

/// `oneup rewind FOLDER --to TIME [--start]`, `--before-stop CODE`, `--cancel`.
async fn rewind(dir: &std::path::Path, mut store: Store, ask: RewindAsk<'_>) -> Result<()> {
    use oneup_app::rewind as rw;
    let now = oneup_app::sync::now_ms();
    if ask.cancel {
        if rw::cancel(&mut store, now)? {
            agent::nudge(dir).await;
            println!("Rewind cancelled. What it did stays done.");
        } else {
            println!("No rewind is under way.");
        }
        return Ok(());
    }
    let (folder, at) = match (ask.approve, ask.before_stop) {
        (Some(_), _) => {
            let job = store.read(rw::load)?.context("no rewind is waiting for an approval")?;
            if job.approval.is_some() {
                bail!("that rewind is approved already");
            }
            (job.folder, job.at_ms)
        }
        (None, Some(code)) => rw::before_stop(&store, dir, code, now)?,
        (None, None) => {
            (ask.folder.unwrap_or("/").to_string(), rw::parse_when(ask.to.context("--to: the moment to rewind to")?)?)
        }
    };
    let (rules, _) = oneup_app::rulefiles::load(dir, &store, &mut oneup_app::rulefiles::Cache::default())?;
    // Approved only as shown: the list is planned again now, and a change
    // in the folder since (it syncs meanwhile) gives another list, shown
    // instead. The agent checks the same again when it takes the answer.
    let mut approved = false;
    let (p, started) = if let Some(code) = ask.approve {
        let p = rw::preview(&store, &rules, &folder, at, now)?;
        if p.code == code {
            agent::answer(dir, code, oneup_ipc::Answer::Approve).await?;
            approved = true;
        }
        (p, false)
    } else if ask.start {
        let (p, started) = rw::start(&mut store, dir, &rules, &folder, at, now, ask.expect)?;
        if started {
            agent::nudge(dir).await;
        }
        (p, started)
    } else {
        (rw::preview(&store, &rules, &folder, at, now)?, false)
    };
    if ask.json {
        let changes: Vec<serde_json::Value> = p
            .changes
            .iter()
            .map(|c| {
                serde_json::json!({
                    "kind": format!("{:?}", c.kind), "folder": c.item == oneup_sync::NodeKind::Folder,
                    "then": c.then, "now": c.now, "size": c.size, "source": format!("{:?}", c.source),
                })
            })
            .collect();
        let skipped: Vec<serde_json::Value> = p
            .skipped
            .iter()
            .map(|(path, why)| serde_json::json!({ "path": path, "why": format!("{why:?}") }))
            .collect();
        let v = serde_json::json!({
            "folder": p.folder, "at_ms": p.at_ms, "code": format!("{:016x}", p.code),
            "started": started, "approved": approved,
            "changed": (ask.start && !started) || (ask.approve.is_some() && !approved), "changes": changes, "skipped": skipped, "lines": rw::describe(&p),
        });
        println!("{v}");
        return Ok(());
    }
    let shown = if folder.trim_matches('/').is_empty() { "the whole folder".to_string() } else { folder.clone() };
    println!("Rewinding {shown} to {}:", rw::when(at));
    for l in rw::describe(&p) {
        println!("  {l}");
    }
    if ask.approve.is_some() && !approved {
        println!(
            "The list changed since it was shown, so nothing was approved. To approve this one: --approve {:016x}.",
            p.code
        );
    } else if approved {
        // `agent::answer` said so.
    } else if ask.start && !started {
        println!(
            "The list changed since the preview, so nothing started. To rewind this one: --start --expect {:016x}.",
            p.code
        );
    } else if p.changes.is_empty() {
        println!("Nothing to change.");
    } else if ask.start {
        println!(
            "The rewind waits for your approval and the rest syncs meanwhile: `oneup rewind --approve {:016x}`.",
            p.code
        );
    } else {
        println!("Nothing changed. To do it, run this again with --start.");
    }
    Ok(())
}

/// `oneup conflicts [PATH --keep original|copy|both]`.
async fn conflicts(
    dir: &std::path::Path,
    mut store: Store,
    path: Option<&str>,
    keep: Option<&str>,
    json: bool,
) -> Result<()> {
    use oneup_app::conflicts as cf;
    let listed = store.read(cf::list)?;
    if let (Some(path), Some(keep)) = (path, keep) {
        let want = format!("/{}", path.replace('\\', "/").trim_matches('/'));
        let c = listed
            .iter()
            .find(|l| oneup_sync::same_name(&l.path, &want) || oneup_sync::same_name(&l.copy_path, &want))
            .with_context(|| format!("no conflict for {want}"))?;
        match cf::parse_keep(keep)? {
            None => println!("Both copies stay as they are."),
            Some(k) => {
                cf::answer(&mut store, &c.conflict, k)?;
                if agent::nudge(dir).await {
                    println!("The agent keeps the copy you chose; the other goes to the version store.");
                } else {
                    println!("Queued: the next sync keeps the copy you chose (the agent isn't running).");
                }
            }
        }
        return Ok(());
    }
    if json {
        let v: Vec<serde_json::Value> = listed.iter().map(cf::to_json).collect();
        println!("{}", serde_json::Value::Array(v));
        return Ok(());
    }
    if listed.is_empty() {
        println!("No conflicts.");
        return Ok(());
    }
    let when = |ft: i64| oneup_app::rewind::when(cf::filetime_ms(ft));
    for l in &listed {
        let c = &l.conflict;
        let newer = match c.original.mtime.cmp(&c.copy.mtime) {
            std::cmp::Ordering::Greater => " (newer)",
            _ => "",
        };
        let copy_newer = if c.copy.mtime > c.original.mtime { " (newer)" } else { "" };
        println!("{}", l.path);
        println!(
            "  original  {}  {}{newer}",
            oneup_app::versions::size(c.original.size.max(0) as u64),
            when(c.original.mtime)
        );
        println!(
            "  copy      {}  {}{copy_newer}  {}",
            oneup_app::versions::size(c.copy.size.max(0) as u64),
            when(c.copy.mtime),
            l.copy_path
        );
    }
    println!("Keep one with `oneup conflicts PATH --keep original` (or `copy`).");
    Ok(())
}

/// `oneup recycle-bin [--restore N]`.
async fn recycle_bin(dir: &std::path::Path, mut store: Store, restore: Option<usize>, json: bool) -> Result<()> {
    use oneup_app::cloudbin;
    let listed = store.read(|o| cloudbin::list(o, cloudbin::MAX))?;
    if let Some(n) = restore {
        let d =
            listed.get(n.wrapping_sub(1)).with_context(|| format!("there's no item {n} (1 to {})", listed.len()))?;
        oneup_app::setup::require_test_account(dir)?;
        if oneup_app::vaultpair::is_vault_dir(dir) {
            bail!("this is an encrypted vault: OneDrive only has its encrypted files");
        }
        let to = oneup_app::restores::deleted(&mut store, d.seq)?;
        if agent::nudge(dir).await {
            println!("Bringing it back as {to}; `oneup activity` says when it's done.");
        } else {
            println!("The next sync brings it back as {to}.");
        }
        return Ok(());
    }
    if json {
        let v: Vec<serde_json::Value> = listed.iter().map(cloudbin::to_json).collect();
        println!("{}", serde_json::Value::Array(v));
        return Ok(());
    }
    if listed.is_empty() {
        println!("Nothing deleted from OneDrive since OneUpDrive began keeping its history.");
        return Ok(());
    }
    for (i, d) in listed.iter().enumerate() {
        let gone = match (&d.folder, d.elsewhere) {
            (None, _) => "  (its folder is gone too)",
            (Some(_), true) => "  (restore it from OneDrive's recycle bin on the web)",
            (Some(_), false) => "",
        };
        println!(
            "  {:>3}  {}  {:>10}  {}{gone}",
            i + 1,
            oneup_app::rewind::when(d.at_ms),
            oneup_app::versions::size(d.size.max(0) as u64),
            d.path
        );
    }
    println!("Only items OneUpDrive saw deleted are listed; OneDrive's website shows its whole recycle bin.");
    Ok(())
}

/// `oneup history PATH [--open N | --restore N]`.
async fn history(path: &std::path::Path, open: Option<usize>, restore: Option<usize>) -> Result<()> {
    let v = oneup_app::item::versions_json(path).await?;
    let list = v["versions"].as_array().cloned().unwrap_or_default();
    if v["folder"].as_bool() == Some(true) {
        bail!("folders have no versions; give a file");
    }
    let pick = |n: usize| -> Result<&serde_json::Value> {
        list.get(n.wrapping_sub(1)).with_context(|| format!("there's no version {n} (1 to {})", list.len()))
    };
    let when = |x: &serde_json::Value| {
        x["modified_ms"]
            .as_i64()
            .and_then(|ms| time::OffsetDateTime::from_unix_timestamp(ms / 1000).ok())
            .map(|t| {
                let t = time::UtcOffset::current_local_offset().map_or(t, |o| t.to_offset(o));
                format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute())
            })
            .unwrap_or_else(|| "?".into())
    };
    // On screen, in the regional format (`when` also names saved copies).
    let shown =
        |x: &serde_json::Value| x["modified_ms"].as_i64().map_or_else(|| "?".into(), oneup_app::l10n::date_time);
    if let Some(n) = open {
        let x = pick(n)?;
        let to = oneup_app::item::open_version(path, x["id"].as_str().unwrap_or_default(), &when(x).replace(':', ""))
            .await?;
        println!("Saved a copy of version {n} as {}", to.display());
        std::process::Command::new("explorer.exe").arg(&to).spawn()?;
        return Ok(());
    }
    if let Some(n) = restore {
        if n == 1 {
            bail!("version 1 is the current one already");
        }
        let x = pick(n)?;
        let dir = oneup_app::item::restore_version(path, x["id"].as_str().unwrap_or_default())?;
        if agent::nudge(&dir).await {
            println!("Version {n} ({}) is restoring; `oneup activity` says when it's done.", shown(x));
        } else {
            println!("Version {n} ({}) is restored by the next sync.", shown(x));
        }
        return Ok(());
    }
    println!("{} in OneDrive:", v["path"].as_str().unwrap_or_default());
    for (i, x) in list.iter().enumerate() {
        println!(
            "  {:>3}  {}  {:>10}  {}{}",
            i + 1,
            shown(x),
            oneup_app::versions::size(x["size"].as_u64().unwrap_or(0)),
            x["by"].as_str().unwrap_or(""),
            if i == 0 { "  (current)" } else { "" }
        );
    }
    println!("`--open N` saves a copy of one and opens it; `--restore N` makes one current again.");
    Ok(())
}

fn open_browser(url: &str) {
    println!("Opening your browser to sign in. If it doesn't open, visit:\n\n{url}\n");
    let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
}

async fn login_work(dir: &Path, account: organization::Account) -> Result<()> {
    if let Some(saved) = organization::read(dir)? {
        anyhow::ensure!(saved == account, "Use a separate data folder for a different work account or application.");
        agent::stop(dir).await?;
    } else {
        organization::check_new_account(dir)?;
    }
    let _lock = DirLock::acquire(dir)?;
    let _pin = organization::pin_data(dir)?;
    organization::register(dir, &account)?;
    let auth = account.auth(dir, true)?;
    organization::sign_in(&auth).await?;
    println!("Signed in to your work or school account. Use oneup organization to browse its drives.");
    Ok(())
}

async fn browse_work(dir: &Path, cmd: &OrganizationCmd) -> Result<()> {
    use oneup_graph::DriveKind;

    let account = organization::read(dir)?.context("Sign in with a tenant ID and work or school user ID first.")?;
    let _pin = organization::pin_data(dir)?;
    let auth = account.auth(dir, false)?;
    let graph = Graph::new(http()?, auth, Aimd::new(1, 2));
    let site = if let OrganizationCmd::Libraries { site_url } = cmd {
        Some(graph.site_by_url(site_url).await.map_err(oneup_app::org_read::safe_error)?.id)
    } else {
        None
    };
    let folder = if let OrganizationCmd::Folders { drive_id, folder_id } = cmd {
        let root = oneup_app::org_read::inventory_root(&graph, drive_id).await?;
        let folder = folder_id.as_deref().unwrap_or(&root);
        oneup_app::org_read::Scope { graph: &graph, drive: drive_id, root: &root, folder }
            .verify_folder(folder)
            .await?;
        Some((drive_id, folder.to_string()))
    } else {
        None
    };
    let mut next = None;
    // Stream one page at a time, including for large libraries.
    loop {
        if let Some((drive, folder)) = &folder {
            let page = graph
                .drive_children_page(drive, folder, next.as_deref())
                .await
                .map_err(oneup_app::org_read::safe_error)?;
            for item in page.value.into_iter().filter(|item| item.is_folder()) {
                println!("{}", serde_json::json!({"id": item.id, "name": item.name}));
            }
            next = page.next_link;
        } else {
            let page = match site.as_deref() {
                Some(site) => graph.site_drives_page(site, next.as_deref()).await,
                None => graph.organizational_drives_page(next.as_deref()).await,
            }
            .map_err(oneup_app::org_read::safe_error)?;
            let kind = if site.is_some() { DriveKind::DocumentLibrary } else { DriveKind::Business };
            for drive in page.value.into_iter().filter(|drive| drive.kind() == kind) {
                println!("{}", serde_json::json!({"id": drive.id, "name": drive.name}));
            }
            next = page.next_link;
        }
        if next.is_none() {
            return Ok(());
        }
    }
}

async fn login(cli: &Cli, shared: bool) -> Result<()> {
    let dir = data_dir(cli)?;
    if test_account::load(&dir)?.is_some() {
        bail!("this data folder belongs to a test account; use `oneup login --test-account`");
    }
    // The marker decides which permission the sign-in (and every refresh)
    // asks for (`setup::auth`); it goes again if signing in fails.
    let marker = dir.join(setup::SHARED_MARKER);
    let had = marker.exists();
    if shared {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&marker, "Files.ReadWrite.All\n")?;
    }
    let http = http()?;
    let auth = auth(cli, &http)?;
    // Microsoft's account picker every time: otherwise the browser quietly
    // signs in whichever account it used last, which can put a test account
    // where someone's own belongs.
    if let Err(e) = auth.sign_in_with_browser(true, open_browser).await {
        if shared && !had {
            let _ = std::fs::remove_file(&marker);
        }
        return Err(e.into());
    }
    let drive = Graph::new(http, Arc::clone(&auth), Aimd::new(1, 1)).drive().await?;
    let name = drive.owner_name().unwrap_or("your Microsoft account").to_string();
    match oneup_app::accounts::record_sign_in(&dir, &drive.id, &name) {
        Err(e) => {
            auth.sign_out().await?;
            return Err(e.context("signed back out"));
        }
        Ok(oneup_app::accounts::Switched::Cleared) => {
            println!("This data folder listed another account's OneDrive; that listing was dropped.");
        }
        Ok(oneup_app::accounts::Switched::No) => {}
    }
    if oneup_app::setup::PRE_RELEASE {
        println!("Signed in as {name} (read-only access). Next: `oneup mirror`.");
    } else {
        println!("Signed in as {name}.");
    }
    Ok(())
}

/// Signs in a dedicated test account with write access, in its own data
/// folder. Refuses the default folder, and refuses the drive that the
/// default folder mirrors (that's the personal account).
async fn login_test_account(cli: &Cli, shared: bool) -> Result<()> {
    let default = test_account::default_dir()?;
    let Some(dir) = cli.data_dir.clone() else {
        bail!("a test account needs its own data folder: pass --data-dir (e.g. %LOCALAPPDATA%\\OneUpDrive-test)");
    };
    if test_account::same_dir(&dir, &default) {
        bail!("a test account can't use the default data folder; pick another --data-dir");
    }
    let client_id = cli
        .client_id
        .clone()
        .or(test_account::load(&dir)?.map(|t| t.client_id))
        .context("no client ID: set ONEUP_CLIENT_ID or pass --client-id")?;
    let http = http()?;
    let store = DpapiFileStore::new(dir.join("token.dpapi"));
    let scope = if shared { READ_WRITE_ALL_SCOPE } else { READ_WRITE_SCOPE };
    let auth = Arc::new(Auth::new(http.clone(), client_id.clone(), scope, Box::new(store)));
    println!("Pick the TEST account in Microsoft's account list (not your usual one).");
    auth.sign_in_with_browser(true, open_browser).await?;

    let graph = Graph::new(http, Arc::clone(&auth), Aimd::new(1, 1));
    let drive = graph.drive().await?;
    let refuse =
        |why: &str| -> Result<()> { bail!("{why}; nothing was changed, and this folder's sign-in has been removed") };
    if drive.drive_type.as_deref() != Some("personal") {
        auth.sign_out().await?;
        return refuse("that isn't a OneDrive Personal account");
    }
    if let Some(personal) = test_account::personal_drive(&default)
        && test_account::is_same_drive(&drive.id, &personal)
    {
        auth.sign_out().await?;
        return refuse("that is the account mirrored in your default data folder, not a test account");
    }
    test_account::save(&dir, &test_account::TestAccount { client_id, drive_id: drive.id.clone() })?;
    oneup_app::accounts::record_sign_in(&dir, &drive.id, drive.owner_name().unwrap_or("the test account"))?;
    // The sign-in's permission decides which one refreshing asks for.
    let marker = dir.join(setup::SHARED_MARKER);
    if shared {
        std::fs::write(&marker, "Files.ReadWrite.All\n")?;
    } else if marker.exists() {
        std::fs::remove_file(&marker)?;
    }
    let tail: String = drive.id.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    println!(
        "Signed in the test account (drive …{tail}) with write access, for {} only.\n\
         Your usual account and the default data folder are unchanged (read-only).",
        dir.display()
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ExcludePreset {
    None,
    Dev,
}

impl ExcludePreset {
    fn name(self) -> &'static str {
        match self {
            ExcludePreset::None => "none",
            ExcludePreset::Dev => "dev",
        }
    }

    fn from_name(s: &str) -> Option<Self> {
        match s {
            "none" => Some(ExcludePreset::None),
            "dev" => Some(ExcludePreset::Dev),
            _ => None,
        }
    }

    fn rules(self) -> ExcludeSet {
        match self {
            ExcludePreset::None => ExcludeSet::none(),
            ExcludePreset::Dev => ExcludeSet::dev(),
        }
    }
}

/// The exclusion choice: given now, or remembered from an earlier run.
/// Nothing is excluded unless the user chose it. `mirror` and `scan` share
/// one choice, because comparing a local folder with OneDrive only makes
/// sense if both sides leave out the same things.
fn parse_guard(s: &str) -> std::result::Result<usize, String> {
    match s {
        "off" => Ok(0),
        n => n.parse().map_err(|_| "a number, or `off`".to_string()),
    }
}

fn exclusion_choice(cli: &Cli, given: Option<ExcludePreset>, profile: MemoryProfile) -> Result<ExcludePreset> {
    if let Some(p) = given {
        return Ok(p);
    }
    if db_path(cli)?.exists() {
        let stored = open_store(cli, profile)?.read(|o| o.meta_get("exclude_preset"))?;
        if let Some(p) = stored.as_deref().and_then(ExcludePreset::from_name) {
            return Ok(p);
        }
    }
    bail!(
        "choose what to leave out (remembered for later runs of `mirror` and `scan`):\n  \
         --exclude dev    skip dependency/build folders (node_modules, .venv, __pycache__, target, ...)\n  \
         --exclude none   leave nothing out"
    )
}

async fn mirror(cli: &Cli, args: &MirrorArgs) -> Result<()> {
    // Read before a rebuild discards the database that remembers it.
    let preset = exclusion_choice(cli, args.exclude, args.profile.memory_profile)?;
    let http = http()?;
    let auth = auth(cli, &http)?;
    if !auth.is_signed_in()? {
        bail!("not signed in; run `oneup login` first");
    }
    let limiter = Aimd::new(4, args.max_concurrency.max(1));
    let graph = Arc::new(Graph::new(http, auth, Arc::clone(&limiter)));
    let rules = preset.rules();
    let fingerprint = rules.fingerprint();
    let mut store = open_store(cli, args.profile.memory_profile)?;
    // Where the previous mirror found excluded folders: worth keeping as a
    // hint before a rebuild forgets them (only if built with the same rules).
    let mut previous_excluded = Vec::new();
    if args.rebuild {
        if store.read(|o| o.meta_get("rules"))?.as_deref() == Some(fingerprint.as_str()) {
            previous_excluded = store.read(|o| o.remote_excluded_paths())?;
        }
        // Only the Remote tree: the last folder scan and settings stay.
        store.write(|o| o.clear_remote())?;
        println!("Local mirror cleared; rebuilding from scratch.");
    }
    store.write(|o| o.meta_set("exclude_preset", preset.name()))?;
    let fresh = store.read(|o| o.cursor())?.is_none();
    let hint = if fresh && !args.no_hints && !rules.is_empty() {
        enumeration_hint(&store, &fingerprint, previous_excluded)?
    } else {
        None
    };
    let cfg = Config {
        list_depth: args.depth,
        max_list_depth: args.max_depth.max(args.depth),
        split_bytes: args.split_size_mib.saturating_mul(1 << 20),
        rules,
        max_tasks: 32,
        hint: hint.map(Arc::new),
    };
    let m = Mirror::new(Arc::clone(&graph), store, cfg);

    let cancel = m.cancel_flag();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nStopping at the next page boundary… (progress is saved; run `oneup mirror` to resume)");
            cancel.store(true, Relaxed);
        }
    });

    let progress = m.progress();
    let (g2, l2) = (Arc::clone(&graph), Arc::clone(&limiter));
    let started = Instant::now();
    let ticker = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.tick().await;
        loop {
            tick.tick().await;
            let secs = started.elapsed().as_secs_f64().max(1e-9);
            let req = g2.stats.requests.load(Relaxed);
            let mem = oneup_sys::metrics::memory();
            let ls = l2.stats();
            eprintln!(
                "[{:>6.0}s] {:<16} units {}/{}  entries {} ({:.0}/s)  stored {}  excluded {}  pruned {}  requests {} (limit {}, throttled {}, paused {:.0}s{})  mem {:.0} MiB",
                secs,
                phase_name(progress.phase()),
                progress.units_done.load(Relaxed),
                progress.units_known.load(Relaxed),
                progress.entries.load(Relaxed),
                progress.entries.load(Relaxed) as f64 / secs,
                progress.stored.load(Relaxed),
                progress.excluded.load(Relaxed),
                progress.pruned.load(Relaxed),
                req,
                ls.limit,
                g2.stats.throttled.load(Relaxed),
                ls.paused_total.as_secs_f64(),
                if ls.paused_now { " NOW" } else { "" },
                mem.working_set as f64 / 1_048_576.0,
            );
        }
    });

    let result = m.run().await;
    ticker.abort();
    let summary = match result {
        Ok(s) => s,
        Err(oneup_remote::Error::ResyncRequired) => {
            bail!("OneDrive says the saved position is too old. Run `oneup mirror --rebuild`.")
        }
        Err(e) => return Err(e.into()),
    };
    let st = &summary.stats;
    let mem = oneup_sys::metrics::memory();
    println!("{}", if summary.fresh { "Initial mirror complete." } else { "Mirror up to date." });
    println!("  elapsed           {:.1?}", summary.elapsed);
    println!("  files             {}  ({:.1} GiB)", st.files, st.file_bytes as f64 / (1u64 << 30) as f64);
    println!(
        "  folders           {}  (+{} excluded, {} pruned inside them)",
        st.folders, st.excluded_folders, st.pruned_folders
    );
    println!("  packages          {}", st.packages);
    let ls = limiter.stats();
    println!(
        "  requests          {}  (retries {}, {:.1} MiB received, final concurrency limit {})",
        graph.stats.requests.load(Relaxed),
        graph.stats.retries.load(Relaxed),
        graph.stats.bytes.load(Relaxed) as f64 / 1_048_576.0,
        ls.limit
    );
    println!(
        "  throttling        {} responses, all requests paused {:.0} s in total (longest Retry-After {} s), {} early warnings",
        graph.stats.throttled.load(Relaxed),
        ls.paused_total.as_secs_f64(),
        graph.stats.retry_after_max_s.load(Relaxed),
        graph.stats.rate_limit_warnings.load(Relaxed)
    );
    println!("  peak memory       {:.1} MiB", mem.peak_working_set as f64 / 1_048_576.0);
    println!("  database          {:.1} MiB", st.db_bytes as f64 / 1_048_576.0);
    Ok(())
}

const GIB: f64 = (1u64 << 30) as f64;
const MIB: f64 = (1u64 << 20) as f64;

/// `oneup scan`: a read-only scan of a local folder into the Local tree.
async fn scan(cli: &Cli, args: &ScanArgs) -> Result<()> {
    let preset = exclusion_choice(cli, args.exclude, args.profile.memory_profile)?;
    let mut store = open_store(cli, args.profile.memory_profile)?;
    store.write(|o| o.meta_set("exclude_preset", preset.name()))?;
    let mut scan = oneup_local::Scan::open(store, &args.path, oneup_local::Config::new(preset.rules()))
        .with_context(|| format!("scanning {}", args.path.display()))?;

    use oneup_local::{Replaced, Start};
    match scan.start() {
        Start::Fresh => println!("Scanning {} (read-only)…", scan.root().path),
        Start::Resumed => println!("Resuming the unfinished scan of {}…", scan.root().path),
        Start::Replaced(why) => {
            let why = match why {
                Replaced::Finished => "rescanning from scratch",
                Replaced::OtherFolder => "the previous scan was of a different folder; starting over",
                Replaced::RulesChanged => "the exclusion choice changed; starting over",
                Replaced::OlderScanner => "the previous scan was made by an older version; starting over",
                Replaced::ManagerChanged => {
                    "another sync app started or stopped managing the folder since; starting over"
                }
                Replaced::JournalLost => "the drive's change journal lost changes during the scan; starting over",
            };
            println!("Scanning {} (read-only; {why})…", scan.root().path);
        }
    }
    if let Some(other) = scan.other_engine() {
        print_other_engine(other);
    }

    let cancel = scan.cancel_flag();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nStopping… (progress is saved; run the same `oneup scan` again to resume)");
            cancel.store(true, Relaxed);
        }
    });
    let progress = scan.progress();
    let started = Instant::now();
    let ticker = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.tick().await;
        loop {
            tick.tick().await;
            let secs = started.elapsed().as_secs_f64().max(1e-9);
            let entries = progress.entries.load(Relaxed);
            eprintln!(
                "[{:>6.0}s] folders {}  entries {} ({:.0}/s)  excluded {}  not downloaded {}  unreadable {}  links {}  mem {:.0} MiB",
                secs,
                progress.folders_listed.load(Relaxed),
                entries,
                entries as f64 / secs,
                progress.excluded.load(Relaxed),
                progress.unpopulated.load(Relaxed),
                progress.unreadable.load(Relaxed),
                progress.links.load(Relaxed),
                oneup_sys::metrics::memory().working_set as f64 / MIB,
            );
        }
    });

    // The scan is blocking file-system and SQLite work: keep it off the async runtime.
    let progress = scan.progress();
    let summary = tokio::task::spawn_blocking(move || scan.run()).await.context("scan task")??;
    ticker.abort();
    tracing::info!(
        list_s = progress.list_us.load(Relaxed) as f64 / 1e6,
        store_s = progress.store_us.load(Relaxed) as f64 / 1e6,
        "scan time split"
    );

    let st = &summary.stats;
    if summary.finished {
        println!("Scan complete.");
    } else {
        println!("Scan paused; run the same `oneup scan` command again to continue.");
    }
    println!("  elapsed           {:.1?}", summary.elapsed);
    println!("  files             {}  ({:.1} GiB)", st.files, st.file_bytes as f64 / GIB);
    if st.placeholders > 0 {
        println!(
            "    online-only     {}  ({:.1} GiB not on this PC; never downloaded by the scan)",
            st.online_only_files,
            st.online_only_bytes as f64 / GIB
        );
        println!("    always kept     {}  (\"Always keep on this device\")", st.pinned_files);
    }
    println!(
        "  folders           {}  (+{} excluded, contents not scanned)",
        st.folders - st.excluded_folders,
        st.excluded_folders
    );
    if st.unpopulated_folders > 0 {
        println!(
            "  online-only folders {}  (their file lists aren't on this PC; left alone so nothing gets downloaded)",
            st.unpopulated_folders
        );
    }
    if st.unreadable_folders > 0 {
        println!("  unreadable        {} folders (access denied or removed during the scan)", st.unreadable_folders);
    }
    if st.links > 0 {
        println!("  links             {}  (shortcuts to other places: recorded, not followed)", st.links);
    }
    if st.lossy_names > 0 {
        println!("  unusual names     {}  (not valid Unicode; can't be synced under that name)", st.lossy_names);
    }
    if summary.duplicates > 0 {
        println!(
            "  hard links        {}  (extra names of files already counted, or moved during the scan)",
            summary.duplicates
        );
    }
    let mem = oneup_sys::metrics::memory();
    println!("  peak memory       {:.1} MiB", mem.peak_working_set as f64 / MIB);
    Ok(())
}

/// `oneup observe`: replays the change journal since the last scan (or the
/// last observe) into the Local tree. Reads only metadata, like the scan.
async fn observe(cli: &Cli, profile: MemoryProfile) -> Result<()> {
    let preset = exclusion_choice(cli, None, profile)?;
    let store = open_store(cli, profile)?;
    let started = Instant::now();
    // Blocking file-system and SQLite work: keep it off the async runtime.
    let ch = tokio::task::spawn_blocking(move || -> Result<_> {
        let check_plaintext_writes = oneup_app::sync::observe_plaintext_placeholders(&store)?;
        let cfg = oneup_local::Config { check_plaintext_writes, ..oneup_local::Config::new(preset.rules()) };
        let mut obs = oneup_local::observe::Observer::open(store, cfg)?;
        Ok(obs.catch_up()?)
    })
    .await
    .context("observe task")??;
    println!("Local folder list is up to date.");
    println!("  elapsed           {:.1?}", started.elapsed());
    println!("  journal records   {}  (the whole drive's; most are about other folders)", ch.records);
    println!("  new               {}", ch.created);
    println!("  changed           {}  (content, attributes, name or place)", ch.updated);
    println!("  deleted           {}  ({} of them synced: recorded as deleted)", ch.deleted, ch.evidence);
    if ch.left > 0 {
        println!(
            "  moved away        {}  (out of the folder or into an excluded one; not treated as deleted)",
            ch.left
        );
    }
    if ch.unreadable > 0 {
        println!("  unreadable        {}  (left as they were)", ch.unreadable);
    }
    println!("  folders affected  {}", ch.dirty.len());
    Ok(())
}

/// Adapts `oneup-local`'s verifier to the planner's content check.
struct HashCheck(oneup_local::verify::Verifier);

impl oneup_plan::ContentCheck for HashCheck {
    fn check(&mut self, local: &oneup_store::LocalRow, expected: &[u8; 20]) -> oneup_plan::Verified {
        use oneup_local::verify::Checked;
        use oneup_plan::{Unchecked, Verified};
        match self.0.hash(local) {
            Checked::Hash(h) if &h == expected => Verified::Match,
            Checked::Hash(_) => Verified::Mismatch,
            Checked::NotOrdinary => Verified::Skipped(Unchecked::Placeholder),
            Checked::Changed => Verified::Skipped(Unchecked::ChangedSinceScan),
            Checked::Unreadable => Verified::Skipped(Unchecked::Unreadable),
        }
    }
}

/// "3.2 GiB", "12.0 MiB", "512 B".
fn size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", b / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// "5 min ago", "3 h ago", "2 days ago" for a Unix-milliseconds timestamp.
fn ago(ms: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let s = ((now - ms) / 1000).max(0);
    match s {
        0..120 => format!("{s} s ago"),
        120..7_200 => format!("{} min ago", s / 60),
        7_200..172_800 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

/// `oneup plan`: compares the last folder scan with the OneDrive mirror and
/// prints what a first sync would do. Writes nothing anywhere.
async fn plan(cli: &Cli, args: &PlanArgs) -> Result<()> {
    use oneup_plan::{Category, Error as PlanError, Unchecked};
    if !db_path(cli)?.exists() {
        println!("Nothing to compare yet: run `oneup mirror` and `oneup scan <folder>` first.");
        return Ok(());
    }
    let store = open_store(cli, args.profile.memory_profile)?;
    let basis = match store.read(|o| Ok(oneup_plan::basis(o)))? {
        Ok(b) => b,
        Err(PlanError::NotReady(m)) => bail!("{m}"),
        Err(e) => return Err(e.into()),
    };
    println!(
        "Comparing {} (scanned {}) with the top folder of your OneDrive (mirror as of {}).",
        basis.local_path,
        ago(basis.scanned_at_ms),
        ago(basis.mirror_at_ms)
    );
    println!("This only reports; nothing is changed on this PC or in OneDrive.");
    if let Some(p) = &basis.other_engine {
        println!("Note: this folder is synced by {p}. The report shows what switching to OneUpDrive would involve.");
    }
    if args.verify {
        if let Some(p) = &basis.other_engine {
            bail!(
                "--verify isn't possible here: {p} manages this folder, so its files are cloud files, and reading \
                 them could make {p} download them. Run `oneup plan` without --verify; content checks become \
                 possible once the folder is no longer managed by {p}."
            );
        }
        println!("Reading same-size files to compare their contents (cloud placeholders are skipped)…");
    }

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress = Arc::new(oneup_plan::Progress::default());
    {
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("\nStopping…");
                cancel.store(true, Relaxed);
            }
        });
    }
    let ticker = {
        let progress = Arc::clone(&progress);
        let started = Instant::now();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.tick().await;
            loop {
                tick.tick().await;
                eprintln!(
                    "[{:>6.0}s] folders {}  files compared by content {} ({})",
                    started.elapsed().as_secs_f64(),
                    progress.folders.load(Relaxed),
                    progress.hashed_files.load(Relaxed),
                    size(progress.hashed_bytes.load(Relaxed)),
                );
            }
        })
    };

    // Store reads and (with --verify) file reads are blocking work.
    let (verify, examples, buffer) = (args.verify, args.examples, args.profile.memory_profile.hash_buffer());
    let (cancel2, progress2) = (Arc::clone(&cancel), Arc::clone(&progress));
    let outcome = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut check = match verify {
            true => {
                let root = store.read(|o| o.local_root())?.context("the folder scan disappeared")?;
                Some(HashCheck(oneup_local::verify::Verifier::open(&root, buffer)?))
            }
            false => None,
        };
        let check = check.as_mut().map(|c| c as &mut dyn oneup_plan::ContentCheck);
        Ok(store.read(|o| Ok(oneup_plan::observe(o, examples, check, &progress2, &cancel2)))?)
    })
    .await
    .context("plan task")??;
    ticker.abort();
    let (_, report) = match outcome {
        Ok(r) => r,
        Err(PlanError::Cancelled) => bail!("stopped before the comparison finished; nothing was reported"),
        Err(e) => return Err(e.into()),
    };

    // Category order in the report is the enum's order; group it for reading.
    let group = |c: Category| match c {
        Category::Identical
        | Category::SameSize(_)
        | Category::FolderInBoth
        | Category::OnlineOnly
        | Category::OnlineOnlyChanged => 0,
        Category::Download | Category::Upload => 1,
        Category::Conflict(_) | Category::Parked(_) => 2,
        Category::Excluded | Category::Package | Category::NotSynced(_) => 3,
    };
    let titles = ["Already in sync", "Would be transferred", "Needs your attention", "Left out"];
    for (g, title) in titles.iter().enumerate() {
        let rows: Vec<_> = report.tallies.iter().filter(|(c, _)| group(**c) == g).collect();
        if rows.is_empty() {
            continue;
        }
        println!("\n{title}:");
        for (c, t) in rows {
            let mut counts = Vec::new();
            if t.files > 0 {
                counts.push(format!("{} files, {}", t.files, size(t.bytes)));
            }
            if t.folders > 0 {
                counts.push(format!("{} folders", t.folders));
            }
            println!("  {}: {}", c.label(), counts.join("; "));
            for p in report.examples.get(c).into_iter().flatten() {
                println!("      e.g. {p}");
            }
        }
    }
    if report.hashed_files > 0 {
        println!("\nCompared the contents of {} files ({}).", report.hashed_files, size(report.hashed_bytes));
    }
    let unread = report.tally(Category::SameSize(Unchecked::NotRequested)).files;
    match (&basis.other_engine, unread) {
        (_, 0) => {}
        (None, _) => {
            println!("\nRun `oneup plan --verify` to compare the contents of same-size files (reads them from disk).")
        }
        // Ordinary files inside another app's folder are usually ones it
        // hasn't taken over yet (e.g. still waiting to upload them).
        (Some(p), n) => println!(
            "\n{n} same-size files here aren't {p}'s cloud files yet (often: still waiting for {p} to process \
             them). Their contents can be compared once {p} no longer manages this folder."
        ),
    }
    Ok(())
}

/// Explains, in plain words, that another sync app owns (part of) the folder.
fn print_other_engine(other: &oneup_local::coexist::OtherEngine) {
    use oneup_local::coexist::OtherEngine;
    let what = match other {
        OtherEngine::Inside { provider } => format!("This folder is synced by {provider}."),
        OtherEngine::Contains { provider, folder } => {
            format!("This folder contains {}, which is synced by {provider}.", folder.display())
        }
    };
    println!(
        "  Note: {what} Scanning only reads it, which is safe. OneUpDrive will not sync a folder\n  \
         \x20     that another sync app manages; see the migration guide before switching."
    );
}

/// Builds the first enumeration's hint from the sources that match the
/// current exclusion rules, and tells the user which ones are used.
fn enumeration_hint(store: &Store, fingerprint: &str, previous_excluded: Vec<String>) -> Result<Option<SplitHint>> {
    let mut hint = SplitHint::default();
    let mut used = Vec::new();
    if let Some(root) = store.read(|o| o.local_root())? {
        if root.finished_at_ms.is_none() {
            println!("The last folder scan is unfinished; not using it to speed up the mirror.");
        } else if root.rules != fingerprint {
            println!("The last folder scan used different exclusions; not using it to speed up the mirror.");
        } else {
            let paths = store.read(|o| o.local_excluded_paths())?;
            used.push(format!("{} excluded folders from the scan of {}", paths.len(), root.path));
            hint.add(paths);
        }
    }
    if !previous_excluded.is_empty() {
        used.push(format!("{} from the previous mirror", previous_excluded.len()));
        hint.add(previous_excluded);
    }
    if hint.is_empty() {
        return Ok(None);
    }
    println!(
        "Using {} to skip junk: the {} folders leading to them are listed, everything else is fetched in one go \
         (--no-hints to turn off).",
        used.join(" and "),
        hint.folders_to_list()
    );
    if hint.is_truncated() {
        println!("  (Too many to remember all of them; the rest are handled the usual way.)");
    }
    Ok(Some(hint))
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Starting => "starting",
        Phase::Enumerating => "enumerating",
        Phase::ResolvingOrphans => "placing orphans",
        Phase::CatchingUp => "catching up",
        Phase::Verifying => "verifying",
        Phase::Done => "done",
    }
}

fn status(cli: &Cli, profile: MemoryProfile) -> Result<()> {
    if !db_path(cli)?.exists() {
        println!("No local mirror yet. Run `oneup login`, then `oneup mirror`.");
        return Ok(());
    }
    let store = open_store(cli, profile)?;
    let (st, cursor, rules) = store.read(|o| Ok((o.stats()?, o.cursor()?, o.meta_get("rules")?)))?;
    println!("Local mirror: {}", db_path(cli)?.display());
    println!("  files             {}  ({:.1} GiB)", st.files, st.file_bytes as f64 / (1u64 << 30) as f64);
    println!(
        "  folders           {}  (+{} excluded, {} pruned inside them)",
        st.folders, st.excluded_folders, st.pruned_folders
    );
    println!("  packages          {}", st.packages);
    if st.units_pending > 0 || st.orphans > 0 {
        println!(
            "  unfinished        {} units pending, {} entries waiting for parents (run `oneup mirror`)",
            st.units_pending, st.orphans
        );
    }
    match cursor {
        None => println!("  state             not started"),
        Some(c) => {
            let age_s = (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
                - c.taken_at_ms)
                / 1000;
            let state = match c.state {
                oneup_store::CursorState::Current => "up to date",
                oneup_store::CursorState::Pending => "initial mirror in progress",
            };
            println!("  state             {state} (last sync position {age_s} s ago)");
        }
    }
    println!("  exclusions        {}", rules.unwrap_or_else(|| "(none recorded)".into()));
    println!("  database          {:.1} MiB", st.db_bytes as f64 / 1_048_576.0);

    let (root, local) = store.read(|o| Ok((o.local_root()?, o.local_stats()?)))?;
    match root {
        None => println!("\nNo folder scanned yet (`oneup scan <folder>`)."),
        Some(r) => {
            println!("\nLast folder scan: {}", r.path);
            println!(
                "  state             {}",
                if r.finished_at_ms.is_some() { "complete" } else { "unfinished (run `oneup scan` again to resume)" }
            );
            println!("  files             {}  ({:.1} GiB)", local.files, local.file_bytes as f64 / GIB);
            println!(
                "  folders           {}  (+{} excluded)",
                local.folders - local.excluded_folders,
                local.excluded_folders
            );
            if let Some(p) = r.sync_root_provider {
                println!("  synced by         {p} (OneUpDrive won't manage this folder while that's the case)");
            }
        }
    }
    Ok(())
}

fn diagnose(cli: &Cli, top: usize, profile: MemoryProfile) -> Result<()> {
    let store = open_store(cli, profile)?;
    let (units, (list_total, delta_total), st) =
        store.read(|o| Ok((o.heaviest_units(top)?, o.unit_totals()?, o.stats()?)))?;
    let kept = st.files + st.folders + st.packages + st.excluded_folders;
    let downloaded = list_total + delta_total;
    println!("Initial enumeration downloads (from the last full mirror):");
    println!("  listing units     {list_total} entries");
    println!("  delta units       {delta_total} entries");
    println!(
        "  kept              {kept} ({:.0}% of downloads; the rest was junk dropped after download)",
        100.0 * kept as f64 / downloaded.max(1) as f64
    );
    println!("\nHeaviest units:");
    println!("  {:>9}  {:<5} {:>5}  path", "entries", "kind", "depth");
    for u in units {
        let kind = match u.kind {
            oneup_store::UnitKind::List => "list",
            oneup_store::UnitKind::Delta => "delta",
        };
        println!("  {:>9}  {:<5} {:>5}  {}", u.items, kind, u.depth, u.path);
    }
    Ok(())
}

fn verify(cli: &Cli, profile: MemoryProfile) -> Result<()> {
    let store = open_store(cli, profile)?;
    // The search index on its own line: its problems never stop syncing.
    match store.read(|o| o.search_state())? {
        oneup_store::IndexState::Building => println!("Search index: being built (by the agent, or the first search)."),
        oneup_store::IndexState::Broken => {
            println!("Search index: to be built again (by the agent at its next start, or the first search).")
        }
        oneup_store::IndexState::Ready => match store.read(|o| o.search_problems())?.as_slice() {
            [] => println!("Search index: complete."),
            found => println!("Search index: {}.", found.join("; ")),
        },
    }
    let problems = store.read(|o| o.check_invariants())?;
    if problems.is_empty() {
        println!("Mirror and folder scan are consistent.");
        Ok(())
    } else {
        for p in &problems {
            println!("  problem: {p}");
        }
        bail!(
            "{} consistency problem(s); `oneup mirror --rebuild` rebuilds the mirror, and running `oneup scan` \
             again rebuilds a folder scan (problems marked \"local:\")",
            problems.len()
        )
    }
}

#[cfg(test)]
mod rules_args_tests {
    use clap::Parser;

    fn parses(args: &[&str]) -> bool {
        super::Cli::try_parse_from(std::iter::once("oneup").chain(args.iter().copied())).is_ok()
    }

    #[test]
    fn vaults_never_offer_to_save_keys_for_automatic_unlocking() {
        assert!(parses(&["vault", "new", "/Private", r"C:\Vault"]));
        assert!(parses(&["vault", "add", "/Private", r"C:\Vault"]));
        assert!(parses(&["vault", "unlock", "Private"]));
        assert!(parses(&["vault", "hello", "Private", "on"]));
        assert!(!parses(&["vault", "new", "/Private", r"C:\Vault", "--remember"]));
        assert!(!parses(&["vault", "add", "/Private", r"C:\Vault", "--remember"]));
        assert!(!parses(&["vault", "unlock", "Private", "--remember"]));
    }

    /// Options of `oneup rules` that do different things can't be combined:
    /// one of them would be ignored. `--yes` only goes with --exclude-path.
    #[test]
    fn rules_options_that_would_be_ignored_are_refused() {
        assert!(parses(&["rules", "--exclude-path", "x", "--yes"]));
        assert!(parses(&["rules", "--cloud", "prune", "--add", "*.iso"]));
        assert!(!parses(&["rules", "--cloud", "prune", "--exclude-path", "x", "--yes"]));
        assert!(!parses(&["rules", "--suggest", "--add", "*.iso"]));
        assert!(!parses(&["rules", "--suggest", "--exclude-path", "x"]));
        assert!(!parses(&["rules", "--include-path", "x", "--remove", "y"]));
        assert!(!parses(&["rules", "--include-path", "x", "--exclude-path", "y"]));
        assert!(!parses(&["rules", "--yes"]), "--yes needs --exclude-path");
        assert!(!parses(&["rules", "--include-path", "x", "--yes"]));
        assert!(parses(&["rules", "--pin", "*.psd", "--yes"]) && parses(&["rules", "--unpin", "!x", "--yes"]));
        assert!(!parses(&["rules", "--pin", "*.psd", "--exclude-path", "x"]));
        assert!(!parses(&["rules", "--allow-downloads", "--suggest"]));
    }
}
