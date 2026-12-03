//! What the `oneup` command-line tool and the `oneupd` background agent
//! share: opening a data folder, the test-account guard, sync rounds, the
//! version store's settings, and the agent's control state. Two executables
//! rather than one because Windows ignores changes the Cloud Files
//! provider's own executable makes (`data-safety.md` invariant 12): user-facing
//! tools must stay separate from the agent.

pub mod accounts;
#[cfg(windows)]
pub mod appleftovers;
pub mod apps;
pub mod autopause;
pub mod backoff;
pub mod busy;
pub mod carryover;
pub mod cloudbin;
pub mod config;
pub mod conflicts;
pub mod control;
#[cfg(windows)]
pub mod databases;
#[cfg(windows)]
pub mod datafolders;
pub mod duplicates;
pub mod events;
pub mod filetree;
pub mod flow;
#[cfg(windows)]
pub mod hooks;
#[cfg(windows)]
pub mod identity;
pub mod initial;
#[cfg(windows)]
pub mod install;
#[cfg(windows)]
pub mod item;
pub mod l10n;
pub mod launch;
pub mod link;
pub mod memory_view;
pub mod moveover;
pub mod netusage;
pub mod network;
#[cfg(windows)]
pub mod officeint;
pub mod officeopen;
pub mod ondemand;
pub mod org_pilot;
pub mod org_profile;
pub mod org_read;
pub mod org_view;
pub mod organization;
pub mod ownfile;
pub mod pace;
pub mod pairs;
pub mod pinrules;
pub mod priority;
pub mod problem;
#[cfg(windows)]
pub mod problems;
pub mod prune;
#[cfg(windows)]
pub mod recyclebin;
pub mod repair_names;
pub mod resolve;
pub mod restores;
pub mod rewind;
pub mod rulefiles;
pub mod safetywindow;
pub mod search;
#[cfg(windows)]
pub mod settings_vault;
pub mod settingsapi;
pub mod setup;
pub mod setup_preview;
pub mod shared_settings;
pub mod sharing;
#[cfg(windows)]
pub mod shellstatus;
pub mod shortcuts;
pub mod space;
pub mod stoplist;
pub mod suggest;
pub mod sync;
#[cfg(windows)]
pub mod syncroot;
pub mod test_account;
#[cfg(windows)]
pub mod tray;
pub mod unsynced;
pub mod updates;
pub mod vaultlock;
pub mod vaultpair;
pub mod versions;
