# AGENTS.md — Guidance for AI coding agents

Read this before changing anything. This file holds the rules for working in the repo; [`docs/architecture/`](docs/architecture/overview.md) describes the design.

**Local rules:** if `AGENTS.local.md` exists next to this file, read it now. It holds the maintainer's rules for their own setup and adds to these. If it doesn't exist, you're working from a public clone: these docs and the code are all there is.

## What this project is
OneUpDrive is a Rust replacement for the Windows OneDrive desktop sync client. It covers **OneDrive Personal only**, using Microsoft Graph as the storage API. It runs as a headless user-session agent (`oneupd`) plus a CLI (`oneup`) and an optional native tray.

## Prime directive: never lose user data
Before any change that touches the filesystem, the network, the planner, the executor or the state store:
1. Re-read [`docs/architecture/data-safety.md`](docs/architecture/data-safety.md). Those invariants are **hard requirements**, not guidelines.
2. Destructive effects on **user content** (anything in a sync root or in OneDrive: delete, overwrite, move, truncate, dehydrate, remote delete/replace) must go through the `effects` layer behind safety-gate tokens. **Never** add a direct `std::fs::remove_*`, `rename` over an existing file, or Graph `DELETE`/`PUT`-replace for user content anywhere else. OneUpDrive's *own* files in its data directory (state DB, token file, logs) are exempt, but still write them atomically.
3. Deletions require *explicit evidence* (a USN delete record or a delta `deleted` facet). Never infer a deletion from absence without going through the safety gate.
4. Every remote mutation uses `If-Match` eTag preconditions. Every local mutation opens the item by file ID and re-checks size + mtime (files) on that handle immediately before acting.
5. If you can't prove a change is safe, add a test that proves it or don't make the change. Ask the maintainer.
6. Tests and spikes must operate **only** on temp directories or dedicated test accounts. Never point code at a real user's OneDrive folder or real account data. The one exception: a read-only diagnostic of a *copy* of a database, with the maintainer's explicit consent.

### Files On-Demand (Cloud Files API) rules: learned the hard way
* **Never** call plain `CfDehydratePlaceholder`. Use the exclusive-handle → verify → `CfUpdatePlaceholder(DEHYDRATE | VERIFY_IN_SYNC)` sequence (data-safety invariant 11). The one variant: a vault's decrypted copy, verified by its keyed hash, overwritten with zeros through that same handle, then freed with `MARK_IN_SYNC` (invariants 19–20).
* Windows does not track writes made by processes running the provider's executable. Never write user content into the sync root from `oneupd` except via Cloud Files transfer operations, and keep the CLI/tray as separate executables.
* `FETCH_DATA` must check the placeholder's identity/version and size against the cloud before transferring a single byte.
* Tests that simulate "a user app edited a file" must use a **different executable** (e.g. `cmd.exe`), not a child of the test binary.
* Unprivileged USN records have **no names**. Resolve paths from the DB or by file ID.
* **Windows disguises placeholders by default** for our executables (reparse attribute and tag hidden in listings *and* on handles). Call `oneup_cfapi::expose_placeholders()` before any code that classifies files.
* **Never ask Restart Manager about an online-only file** (`oneup_sys::in_use`): it downloads the whole file, even from our own process (measured). Check the attributes first, without data access.
* **Never read the contents of another provider's placeholder**, hydrated or not. `FILE_FLAG_OPEN_NO_RECALL` does *not* stop a Cloud Files download (measured). Check attributes and reparse tag on the open handle and read ordinary files only (`oneup-local::verify` does this). Listing an unpopulated placeholder *folder* also triggers a fetch; the scanner skips them.

## Performance & resource rules
* Cost must scale with **changes**, not total item count. No periodic full-tree scans in steady state.
* Don't hold the whole tree in memory. Use the indexed SQLite state store; caches must be bounded and sized by the memory profile.
* No busy loops or short polling timers. Block on the USN journal, sockets or channels.
* Target workloads have **millions** of items (real machines have 3M or more). Think about how any new code behaves at 3M items.
* Store 128-bit file IDs (ReFS/Dev Drive), never assume 64-bit.

## User control
Any new background behaviour must be pausable, prioritisable, explainable (`oneup explain`/activity log) and covered by config + CLI. Defaults are conservative.

## Code conventions
* Rust stable, edition 2024, Cargo workspace. `crates/*` are libraries and `bins/*` are executables. Spike code stays outside the workspace; production code never depends on it.
* Run `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` before finishing.
* `unsafe` is allowed only in thin FFI wrappers (`oneup-ntfs`, `oneup-cfapi`, `oneup-sys`, and `oneup-shellext`, the Explorer COM extension), each block with a `// SAFETY:` comment. Keep the safe API above it small.
* Errors: `thiserror` in libraries, `anyhow` only in binaries and spikes. No `unwrap()`/`expect()` on runtime data in library code.
* Logging via `tracing`. **Never log file contents, tokens or keys.** Paths only at `debug` level or below (they can be personal).
* Planner and safety gate must stay **pure** (no I/O) so they can run under deterministic simulation.
* Prefer small, well-named modules; match surrounding style; comment the *why*, not the *what*.

## Interface copy
Labels, buttons, statuses and CLI messages: short, direct, plain.
* Name the action or setting by what it does: "Update shortcuts to use OneUpDrive folder", "Timeout highly active files". Avoid vague phrases ("Files that keep changing", "Wait until they're left alone").
* Buttons are one verb: **Search**, **Update**, **Undo**. Statuses are terse: "Nothing found."
* Don't explain what the user can infer (that a backup is kept, that Undo undoes). If a note restates the button, delete it.
* Precise terms beat gentle ones: "Timeout (seconds)", not "Quiet for".
* No hedging, no chatty clauses, no "but can…" or "left as they were"; say "skipped".

## Dependencies & licensing
* License: MIT. New dependencies must be compatible (MIT, Apache-2.0, BSD, ISC, Zlib, Unicode, CDLA-Permissive-2.0: the list in `packaging/about.toml`); after changing dependencies, regenerate `THIRD-PARTY-NOTICES.txt` (command in `CONTRIBUTING.md`). **No GPL/AGPL/LGPL code**. In particular, do not copy from Cryptomator (AGPL/GPL) or abraunegg/onedrive (GPL). Implement from public specs. rclone (MIT) may be consulted, with attribution.
* Crypto: RustCrypto crates only. No hand-rolled primitives. `zeroize` all key material.
* Use `rustls`, not OpenSSL.

## Microsoft APIs
* Use documented Microsoft Graph endpoints. Undocumented/private endpoints are research only: opt-in, behind a feature flag, with Graph as the fallback.
* Honour `Retry-After` and throttling. Never hammer the service.
* Never commit client secrets, tokens or personal account identifiers. The app is a public client (no secret). The client ID is configured locally (see `CONTRIBUTING.md`).

## Commits and pull requests
* Commit messages, PR titles and descriptions, and issue comments are public. **Never mention the machine the work was done on or its local install** in them: no local paths, drive letters, user or machine names, hardware, installed software, worktree or data-folder locations, or anything about someone's own files and accounts.
* Describe the change and its evidence in general terms: "measured on a volume with 3M items", not where or on whose machine.

## Documentation duties
* User-facing behaviour change ⇒ update `docs/user-guide/`, written for non-developers.
* Architectural decision ⇒ update `docs/architecture/`. Architecture pages describe the design as it is now: no dates, phase numbers, version numbers or build history, and nothing personal about anyone's PC or data. History belongs in git. The same goes for code comments: say what was measured and why it matters, never when or on whose machine.
* Spike or research result ⇒ carry the conclusion (not the story) into `docs/architecture/`.
* `CONTRIBUTING.md` keeps what an outside contributor needs.

## Platform notes
* Windows 10 1809+ / Windows 11, x86_64 (ARM64 later). The dev shell may be PowerShell or Git Bash.
* The agent runs **unelevated** in the user session. Anything needing admin is an optional separate service and must be justified in docs.
* The official OneDrive client must not sync the same folder. Code must detect an existing OneDrive sync root and refuse to manage it.
