//! The settings window's keyboard behaviour, run for real: the page (with a
//! made-up host answering its calls) in headless Edge, driven by key events,
//! checking where focus goes. `settings_a11y.rs` reads the page as text;
//! this catches what that can't, like the tree losing focus when it redraws.
//!
//! Needs Microsoft Edge (on every Windows 10 and 11 PC and on GitHub's
//! Windows runners); skipped, saying so, where it isn't found or can't run,
//! unless `ONEUP_REQUIRE_EDGE` is set (CI sets it). `ONEUP_EDGE` names
//! another msedge.exe or chrome.exe.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("../src/settings_ui.html");

/// Answers the page's calls with a small made-up account: two synced
/// folders, a tree of four items (one folder with one item inside), and a
/// program in the Apps table.
const HOST: &str = r##"<script>
window.ERRS = [];
window.addEventListener("error", e => ERRS.push(e.message + " @" + e.lineno));
window.addEventListener("unhandledrejection", e => ERRS.push(String(e.reason && e.reason.message || e.reason)));
const HOST_LISTENERS = [];
const HOST_CALLS = [];
const HOST_ANSWERS = {
  status: null, stopped: null,
  peer_state: {send: {}, receive: {}}, sharing_list: {items: [], next: null},
  setup_items: a => ({items: a.side === "r" ? [{key:"r:old",path:"/cloud.txt",folder:false,selected:true}]
    : [{key:"l:1",path:"/local.txt",folder:false,selected:false}],next:null}),
  setup_select: null,
  shared_settings_preview: {code:"reviewed-settings",enabled:false,
    local:{scope:"/",rules:{presets:[],exclude:[]},sync:{interval_minutes:0,keep_push:false},databases:{wait:true,presets:[],patterns:[]}},
    cloud:{scope:"/",rules:{presets:["dev"],exclude:["build/"]},sync:{interval_minutes:15,keep_push:true},databases:{wait:true,presets:[],patterns:[]}}},
  shared_settings_import: null, shared_settings_publish:null, shared_settings_disable:null,
  setup_preview: {token: "abc", text: "First page\n", next: 11},
  setup_preview_page: a => a.offset === 11 ? {token: "abc", text: "Last page\n", next: null}
    : {token: "abc", text: "First page\n", next: 11},
  snapshot: a => a && a.root ? {rules: {presets: [], exclude: [], paused: [], cloud: "pull"}, priority: {first: [], last: []},
      databases: {wait: true, presets: [], patterns: [], keep_syncing: []},
      space: {free_unused_days: 0, low_disk_percent: 10, free_when_low: false}} :
    {pair: {local: "C:\\Sync"}, agent: {memory: "balanced"}, versions: {}, safety: {max_changes: 200, max_percent: 10, content_guard: 20},
      updates: {auto: true, channel: "stable"}, onedrive_app: {folders: [], top_files: false}, office_opener: {registered: false, defaults: []},
      search: {onedrive: false, hotkey: ""}, setup: {allowed: true}, tuning: [], version: "0.0.0", data_dir: "C:\\Data",
      autostart: false, signed_in: true,
      sync: {interval_minutes: 15, keep_push: false},
      network: {this: {id: "{11111111-2222-3333-4444-555555555555}", name: "Home Wi-Fi", metered: false, connectivity: "internet"},
        own: {transfer: "small", small_mb: 5, upload_kib: null, download_kib: null, interval_minutes: null, keep_push: "on", budget_mb: null},
        metered: {transfer: "paused", small_mb: null, upload_kib: null, download_kib: null, interval_minutes: null, keep_push: null, budget_mb: 2000},
        small_mb_default: 10}},
  roots: [{id: "main", kind: "main", local: "C:\\Sync", remote: "/", on_demand: true, running: true},
          {id: "pair:Photos", kind: "pair", name: "Photos", local: "D:\\Photos", remote: "/Photos", running: true}],
  tree: a => ({more: 0, items: a.rel === "" ? [
      {name: "Docs", folder: true, state: "synced", local_id: 1, remote_id: "r1", here: true, cloud: true, path: "C:\\Sync\\Docs"},
      {name: "Music", folder: true, state: "synced", partial: true, local_id: 2, remote_id: "r2", here: true, cloud: true, path: "C:\\Sync\\Music"},
      {name: "a.txt", folder: false, state: "left_out", why: {kind: "own", rule: "/a.txt"}, size: 10, here: true, path: "C:\\Sync\\a.txt"},
      {name: "big.iso", folder: false, state: "synced", size: 4500000000, here: true, cloud: true, path: "C:\\Sync\\big.iso"}]
    : [{name: "inner.doc", folder: false, state: "synced", size: 1830, here: true, cloud: true, path: "C:\\Sync\\Docs\\inner.doc"}]}),
  tree_sizes: {local: {}, remote: {}}, tree_order: "normal", activity: [], kept: [], problems: {problems: []},
  shortcuts: {found: [], last_fix: null}, tree_preview: {mode: "pull", token: "t", here: {files: 1, bytes: 10}},
  apps: {series: [{name: "Word", counts: [1, 2, 0]}], apps: [{name: "Word", exe: "winword.exe", changed: 3, opened: 1, bytes: 1830}],
    start_ms: 0, hourly: false},
  app_files: [], rule_suggestions: {largest: [], busiest: []}, rule_files: [],
  // Recovery: a rewind of 600 changes (two pages), one deleted item.
  rewind_state: {since_ms: 1, job: null, code: null},
  rewind_preview: a => ({folder: "/Docs", at_ms: 5000, code: "0123456789abcdef", started: false, skipped: [],
    changes: Array.from({length: 600}, (_, i) => ({kind: "Revert", folder: false, then: "/Docs/f" + i, now: "/Docs/f" + i,
      size: 10, source: "Versions"}))}),
  rewind_start: a => ({...HOST_ANSWERS.rewind_preview(a), started: true}),
  // The folder changed before the approval: another list comes back.
  rewind_approve: a => ({...HOST_ANSWERS.rewind_preview(a), code: "fedcba9876543210", approved: false, changed: true}),
  unsynced: {items: ["/1.", "/bad?.txt"].map(path => ({path, kind: "invalid_name", why: "Name not allowed",
    detail: "OneDrive doesn't allow this name; rename it", subject: "l:" + path, here: true,
    choices: [{code: "rename", label: "Rename", bulk: false}, {code: "repair-names", label: "Repair", bulk: true}]}))},
  unsynced_preview: {items: 2, tops: ["/1.", "/bad?.txt"], renames: [{path: "/1.", name: "1"}, {path: "/bad?.txt", name: "bad_.txt"}],
    refused: ["/busy.: an answer is already queued"], code: "repair-preview-code"},
  unsynced_resolve: "Queued: repair names for 2 items.",
  rewind_cancel: "", conflicts: [],
  cloud_bin: [{seq: 7, at_ms: 5000, path: "/Docs/gone.txt", folder: false, size: 3, restorable: true}],
  cloud_bin_restore: "/Docs/gone.txt",
  vault_default_folder: a => "C:\\Users\\Test\\" + (a.remote.split(/[\\/]/).filter(Boolean).pop() || "Private") + " Vault",
  cloud_folders: a => a.parent === "private" ? {parent:"private", folders:[], next:null}
    : {parent:"drive", folders:[{id:"private",name:"Private"}], next:null},
  item_history: a => a.before ? [{seq: 1, at_ms: 1000, outcome: "done", action: "upload", path: "/Docs/old.txt", detail: "Older edit"}]
    : Array.from({length: 100}, (_, i) => ({seq: 101-i, at_ms: 5000, outcome: "done", action: "upload", path: "/Docs/a.txt", detail: "Saved edit"})),
  item_versions: {versions: [{id: "v1", modified_ms: 2000, size: 3, current: false}]},
};
window.chrome = {webview: {
  postMessage(text) {
    const m = JSON.parse(text);
    HOST_CALLS.push(m);
    let v = HOST_ANSWERS[m.op];
    if (typeof v === "function") v = v(m.args);
    if (v === undefined) v = {};
    Promise.resolve(v).then(answer => setTimeout(() => HOST_LISTENERS.forEach(f => f({data:
      answer instanceof Error ? {id: m.id, error: answer.message} : {id: m.id, ok: answer}})), 1));
  },
  addEventListener(type, f) { HOST_LISTENERS.push(f); }
}};
</script>
"##;

/// Presses keys and records what happened, then writes the checks into
/// `<pre id="result">` as JSON: `[[name, passed, what was seen], …]`.
const DRIVER: &str = r##"<script>
(async () => {
  const out = [];
  const pre = document.createElement("pre");
  pre.id = "result";
  pre.hidden = true;
  document.body.append(pre);
  const report = () => pre.textContent = JSON.stringify(out.concat([["no script errors", !ERRS.length, ERRS.join("; ")]]));
  const check = (name, ok, seen) => { out.push([name, !!ok, String(seen)]); report(); };
  const sleep = ms => new Promise(r => setTimeout(r, ms));
  const key = (k, extra = {}) => document.activeElement.dispatchEvent(new KeyboardEvent("keydown", {key: k, bubbles: true, cancelable: true, ...extra}));
  const at = () => { const a = document.activeElement; return a && a.dataset && a.dataset.rel != null ? a.dataset.rel : a ? a.tagName + "#" + a.id : "none"; };
  const row = rel => document.querySelector(`#tree [data-rel="${rel}"]`);
  try {
    await sleep(600);
    // Notifications have independent spacing and only reviewed incidents can be dismissed.
    const savedProblems = HOST_ANSWERS.problems;
    HOST_ANSWERS.problems = {problems: [
      {kind:"live_database", title:"Database waiting: /" + "long-path/".repeat(30), detail:"Database has pending changes.", action:"Close the program."},
      {kind:"edit_not_found", title:"Review cloud version history", detail:"An overlapping cloud edit could not be checked.", action:"Review versions, then dismiss.", data_dir:"C:\\Data", dismiss_code:"incident-1"}
    ]};
    show("lists"); await loadAttention();
    const noticeGroup = document.querySelector("#attn");
    const activityTabs = document.querySelector("#ls-tabs");
    check("Activity starts with one collapsed notice summary", !noticeGroup.open &&
      noticeGroup.querySelector("summary").textContent === "2 sync notices" &&
      activityTabs.getBoundingClientRect().top - noticeGroup.getBoundingClientRect().bottom >= 15, noticeGroup.textContent);
    noticeGroup.querySelector("summary").click();
    const notices = noticeGroup.querySelectorAll("#attn-list > .row");
    check("long notification paths stay inside their card", notices[0].querySelector(".label").scrollWidth <= notices[0].querySelector(".label").clientWidth + 1, notices[0].scrollWidth);
    check("only version-review notices have Dismiss", document.querySelectorAll("#attn .btn").length === 1 &&
      notices[0].matches("button") && notices[1].querySelector(".btn").textContent === "Dismiss", noticeGroup.textContent);
    HOST_ANSWERS.dismiss_problem = () => { HOST_ANSWERS.problems = {problems: [HOST_ANSWERS.problems.problems[0]]}; return null; };
    document.querySelector("#attn .btn").click(); await sleep(100);
    const dismissal = HOST_CALLS.filter(m => m.op === "dismiss_problem").pop();
    check("Dismiss acknowledges exactly this incident and leaves active waits", dismissal?.args.code === "incident-1" && dismissal.args.data_dir === "C:\\Data" && document.querySelectorAll("#attn-list > .row").length === 1, JSON.stringify(dismissal));
    const pendingCopy = {path:"/notes.md", copy_path:"/notes (conflict 1).md", pending:true,
      original:{size:10}, copy:{size:11,local:"fe12"}, original_ms:1000, copy_ms:2000};
    HOST_ANSWERS.problems = {problems: [
      {kind:"unsynced", root:"pair:Photos", title:"Sync failure", detail:"Review items."},
      {kind:"conflict", root:"pair:Photos", path:pendingCopy.copy_path, title:"Changed on both sides", detail:"Both kept."},
      {kind:"paused", root:"pair:Photos", title:"Paused", detail:"Changes wait."}
    ]};
    await loadAttention();
    document.querySelectorAll("#attn-list button")[2].click(); await sleep(100);
    const resumedPair = HOST_CALLS.filter(m => m.op === "control").at(-1)?.args;
    check("Resume acts on the notice's own folder", resumedPair?.root === "pair:Photos" &&
      resumedPair.call === "resume", JSON.stringify(resumedPair));
    const normalFailures = HOST_ANSWERS.unsynced;
    HOST_ANSWERS.unsynced = {items:[{path:pendingCopy.copy_path, kind:"conflict", choices:[], here:true}]};
    document.querySelector("#ls-filter").value = "old filter";
    document.querySelector("#attn-list button").click(); await sleep(100);
    check("failure notice opens the right list and root without stale filters", L.tab === "unsynced" &&
      document.querySelector("#ls-root").value === "pair:Photos" && !document.querySelector("#ls-filter").value &&
      HOST_CALLS.filter(m => m.op === "unsynced").at(-1)?.args.root === "pair:Photos", L.tab);
    check("blocked conflict uploads offer review", document.querySelector("#ls-table tbody button")?.textContent === "Review" &&
      document.querySelector("#ls-table tbody").textContent.includes("Waiting for upload"), document.querySelector("#ls-table tbody").textContent);
    HOST_ANSWERS.unsynced = normalFailures;
    HOST_ANSWERS.conflicts = [...Array.from({length:25}, (_, i) => ({
      path:"/a"+i, copy_path:"/b"+i, original:{size:1}, copy:{size:2}, original_ms:1000, copy_ms:2000
    })), pendingCopy];
    noticeGroup.open = true;
    document.querySelectorAll("#attn-list button")[1].click(); await sleep(100);
    const retryCopy = document.querySelector("#cf-table tbody button");
    check("conflict notice selects the copy on a later page in its own root", retryCopy?.textContent === "Retry" &&
      document.activeElement === retryCopy && document.querySelector("#cf-root").value === "pair:Photos" &&
      HOST_CALLS.filter(m => m.op === "conflicts").at(-1)?.args.root === "pair:Photos", at());
    retryCopy.click(); await sleep(100);
    const retried = HOST_CALLS.filter(m => m.op === "conflict_retry").at(-1)?.args;
    check("retry identifies the local copy", retried?.local === "fe12" && retried.path === pendingCopy.copy_path &&
      retried.root === "pair:Photos", JSON.stringify(retried));
    const previousConfirm = window.confirm;
    window.confirm = () => true;
    document.querySelector("#cf-batch button").click(); await sleep(100);
    window.confirm = previousConfirm;
    const reviewed = HOST_CALLS.filter(m => m.op === "conflict_keep_batch").at(-1)?.args;
    check("bulk answers exclude pending uploads", reviewed?.root === "pair:Photos" && reviewed.conflicts.length === 25 &&
      !reviewed.conflicts.some(c => c.pending), JSON.stringify(reviewed));
    HOST_ANSWERS.conflicts = [];
    openConflicts("main"); await sleep(100);
    selectRecovery("kept");
    viewRecoveryActivity();
    HOST_ANSWERS.problems = {problems: []};
    document.querySelector("#ls-refresh").click(); await sleep(100);
    check("Activity Refresh also refreshes notifications", document.querySelector("#attn").hidden, document.querySelector("#attn").textContent);
    let oldAttention;
    HOST_ANSWERS.problems = () => new Promise(resolve => oldAttention = resolve);
    const pendingAttention = loadAttention();
    HOST_ANSWERS.problems = {problems: []};
    await loadAttention();
    oldAttention({problems: [{title:"Old notice", detail:"Dismissed", action:"Review"}]});
    await pendingAttention;
    check("a stale reply cannot resurrect a dismissed notification", document.querySelector("#attn").hidden && !document.querySelector("#attn-list").children.length, document.querySelector("#attn").textContent);
    HOST_ANSWERS.problems = savedProblems;
    show("files"); await sleep(200);
    const tree = document.querySelector("#tree");
    check("the tree has its rows", tree.querySelectorAll("[role=treeitem][data-rel]").length === 4, tree.querySelectorAll("[data-rel]").length);
    check("one tab stop in the tree", tree.querySelectorAll("[tabindex='0']").length === 1, tree.querySelectorAll("[tabindex='0']").length);
    tree.querySelector("[tabindex='0']").focus();
    await sleep(50);
    check("focusing a row keeps focus on it (it redraws)", at() === "Docs", at());
    check("the focused row is selected", row("Docs") && row("Docs").getAttribute("aria-selected") === "true", at());
    key("ArrowRight"); await sleep(300);
    check("Right opens a folder and keeps focus", at() === "Docs" && row("Docs").getAttribute("aria-expanded") === "true", at());
    key("ArrowDown"); await sleep(100);
    check("Down goes into the folder", at() === "Docs/inner.doc", at());
    check("selection follows focus", row("Docs/inner.doc").getAttribute("aria-selected") === "true" && tree.querySelectorAll("[aria-selected=true]").length === 1, at());
    key("ArrowLeft"); await sleep(100);
    check("Left goes to the parent", at() === "Docs", at());
    key("End"); await sleep(100);
    check("End goes to the last item", at() === "big.iso", at());
    key("Home"); await sleep(100);
    check("Home goes to the first item", at() === "Docs", at());
    key("a"); await sleep(100);
    check("a letter goes to the next item starting with it", at() === "a.txt", at());
    check("the box is the item's checked state", row("a.txt").getAttribute("aria-checked") === "false" && row("Music").getAttribute("aria-checked") === "mixed", row("Music").getAttribute("aria-checked"));

    // Space on a synced item: the exclude preview, and focus back after.
    row("Docs").focus(); await sleep(50);
    key(" "); await sleep(300);
    const dlg = document.querySelector("#dlg-exclude");
    check("Space opens the exclude preview", dlg.open && dlg.contains(document.activeElement), at());
    // The tree redraws meanwhile (sync went on): focus goes to the item's new row.
    renderTree();
    dlg.close(); await sleep(100);
    check("closing the dialog gives focus back to the row, even redrawn", at() === "Docs", at());

    // The right-click menu from the keyboard.
    key("ContextMenu"); await sleep(150);
    const ctx = document.querySelector("#ctx");
    const items = [...ctx.querySelectorAll("button")];
    check("the menu key opens the menu on its first item", ctx.matches(":popover-open") && document.activeElement === items[0], at());
    key("ArrowDown"); await sleep(50);
    check("Down moves in the menu", document.activeElement === items[1], document.activeElement.textContent);
    key("End"); await sleep(50);
    check("End goes to the menu's last item", document.activeElement === items[items.length - 1], document.activeElement.textContent);
    key("ArrowDown"); await sleep(50);
    check("Down from the last item wraps to the first", document.activeElement === items[0], document.activeElement.textContent);
    renderTree();
    ctx.hidePopover(); await sleep(150);
    check("closing the menu gives focus back to the row", at() === "Docs", at());

    // History opens from a folder's menu, pages activity and scopes local copies.
    HOST_ANSWERS.kept = [
      {id: "local1", origin: "Docs/kept.txt", name: "kept.txt", at_ms: 3000, bytes: 4},
      {id: "local2", origin: "Docs2/unrelated.txt", name: "unrelated.txt", at_ms: 3000, bytes: 4}];
    key("ContextMenu"); await sleep(100);
    [...ctx.querySelectorAll("button")].find(b => b.textContent === "View history").click();
    await sleep(300);
    const history = [...document.querySelectorAll("#details details")].find(d => d.querySelector("summary").textContent === "History");
    check("View history opens the history panel", history && history.open, history && history.textContent);
    check("history shows local copies and recorded cloud deletions", history.textContent.includes("kept.txt") && history.textContent.includes("gone.txt") && !history.textContent.includes("unrelated.txt"), history.textContent);
    const historyMore = [...history.querySelectorAll("button")].find(b => b.textContent === "Show more");
    historyMore.click(); await sleep(150);
    check("history can page back to older activity", history.textContent.includes("Older edit") && historyMore.hidden, history.textContent);
    check("history matching respects folder boundaries", historyMatches("Docs/a", {rel: "Docs", folder: true}) && !historyMatches("Docs2/a", {rel: "Docs", folder: true}) && !historyMatches("Docs/a", {rel: "Docs", folder: false}), "");
    const fileHistory = document.createElement("div");
    await historyInto(fileHistory, {rel: "Docs/inner.doc", path: "C:\\Sync\\Docs\\inner.doc", folder: false, cloud: true});
    await sleep(150);
    check("file history offers cloud version restore", fileHistory.textContent.includes("OneDrive versions") && [...fileHistory.querySelectorAll("button")].some(b => b.textContent === "Restore"), fileHistory.textContent);

    // The folder tabs: one tab stop; the arrows move and choose.
    const tabs = () => [...document.querySelectorAll("#roots [role=tab]")];
    check("one tab stop among the folder tabs", tabs().filter(t => t.tabIndex === 0).length === 1, tabs().map(t => t.tabIndex));
    tabs().find(t => t.tabIndex === 0).focus();
    key("ArrowRight"); await sleep(400);
    check("Right chooses the next folder and keeps focus on it",
      document.activeElement.getAttribute("aria-selected") === "true" && document.activeElement.textContent.includes("Photos")
        && tabs().filter(t => t.tabIndex === 0).length === 1, document.activeElement.textContent);
    key("Home"); await sleep(400);
    check("Home chooses the first folder", document.activeElement.textContent.includes("Main folder") && document.activeElement.getAttribute("aria-selected") === "true", document.activeElement.textContent);

    // The views.
    const views = [...document.querySelectorAll(".views [role=tab]")];
    views.find(v => v.tabIndex === 0).focus();
    key("ArrowRight"); await sleep(300);
    check("Right chooses Exclude", document.activeElement.dataset.view === "out" && document.activeElement.getAttribute("aria-selected") === "true", document.activeElement.dataset.view);
    check("the list isn't called a tree when it isn't one", tree.getAttribute("role") === "region", tree.getAttribute("role"));
    key("ArrowLeft"); await sleep(300);
    check("Left goes back to All files", document.activeElement.dataset.view === "all" && tree.getAttribute("role") === "tree", document.activeElement.dataset.view);

    const filesNav = document.querySelector('nav [data-page="files"]');
    filesNav.focus();
    key("ArrowDown");
    check("sidebar arrows move focus without switching pages", document.activeElement.dataset.page === "apps" &&
      document.querySelector(".page.on").id === "files", at());
    key("End");
    check("sidebar End reaches Settings", document.activeElement.id === "nav-open-settings", at());
    key("Home");
    check("sidebar Home returns to Files", document.activeElement === filesNav, at());
    key("F6");
    check("F6 takes focus to the current page heading", document.activeElement === document.querySelector("#files h2"), at());
    key("F6", {shiftKey: true});
    check("Shift+F6 returns to the current page in the sidebar", document.activeElement === filesNav, at());

    // Search uses the selected Files scope and fills the space of the details panel.
    const searchBox = document.querySelector("#q");
    const detailsToggle = document.querySelector("#details-toggle");
    const searchBounds = document.querySelector("#search-tools").getBoundingClientRect();
    const explorerBounds = document.querySelector("#files-pane .browser").getBoundingClientRect();
    const toolbarBounds = document.querySelector("#files-toolbar").getBoundingClientRect();
    check("search aligns with the explorer below the view tabs", searchBounds.top >= toolbarBounds.bottom &&
      searchBounds.bottom <= explorerBounds.top && searchBounds.left === explorerBounds.left &&
      searchBounds.right === explorerBounds.right, [searchBounds.left, searchBounds.right, explorerBounds.left, explorerBounds.right]);
    check("Details fills the height of the navigation row", detailsToggle.getBoundingClientRect().height === toolbarBounds.height,
      detailsToggle.getBoundingClientRect().height);
    detailsToggle.click();
    check("Details can be hidden while browsing", document.querySelector("#details").hidden, "");
    detailsToggle.click();
    document.querySelector('.views [data-view="out"]').focus();
    document.activeElement.click();
    key("f", {ctrlKey: true});
    check("Ctrl+F opens Files search from another Files view", document.activeElement === searchBox &&
      document.querySelector('.views [data-view="all"]').getAttribute("aria-selected") === "true", at());
    HOST_ANSWERS.tree_find = {items:[
      {rel:"Docs/inner.doc",folder:false,local:"C:\\Sync\\Docs\\inner.doc"},
      {rel:"big.iso",folder:false,local:"C:\\Sync\\big.iso"},
      {rel:"Docs",folder:true,local:"C:\\Sync\\Docs"},
      {rel:"cloud.pdf",folder:false,remote:"online-id"}
    ],more:false};
    searchBox.value = "inner";
    searchBox.dispatchEvent(new Event("input")); await sleep(350);
    check("Files search finds items in the selected folder", tree.textContent.includes("inner.doc") &&
      document.querySelector("#details").hidden && HOST_CALLS.filter(m => m.op === "tree_find").at(-1)?.args.root === "main", tree.textContent);
    key("ArrowDown");
    check("Down from search focuses the result's Open button", document.activeElement.matches("button.search-result-name") &&
      document.activeElement.textContent === "inner.doc", at());
    const opensBefore = HOST_CALLS.filter(m => m.op === "open_path").length;
    document.activeElement.click();
    const searchRows = tree.querySelectorAll("[data-search-result]");
    searchRows[2].querySelector("small").click();
    searchRows[3].querySelector(".search-result-name").click();
    const opened = HOST_CALLS.filter(m => m.op === "open_path").slice(opensBefore).map(m => m.args.path);
    check("Activating search opens a file and a folder directly", opened.join("|") === "C:\\Sync\\Docs\\inner.doc|C:\\Sync\\Docs", opened);
    const cloudOpen = HOST_CALLS.filter(m => m.op === "open_in_onedrive").at(-1);
    check("A scoped cloud-only result opens in its own OneDrive", cloudOpen?.args.id === "online-id" &&
      cloudOpen.args.root === "main", JSON.stringify(cloudOpen));
    key("ArrowDown");
    check("Down moves to the next result", document.activeElement.closest(".fl")?.textContent.includes("big.iso"), at());
    renderFound();
    check("redrawing results preserves focus on the same item", document.activeElement.closest(".fl")?.textContent.includes("big.iso"), at());
    key("Escape");
    check("Escape from results returns to the search field with its query", document.activeElement === searchBox &&
      searchBox.value === "inner", at());
    tree.querySelector("[data-search-result] button.btn").click(); await sleep(100);
    check("Show selects the file in the Files tree without opening it", at() === "Docs/inner.doc" &&
      HOST_CALLS.filter(m => m.op === "open_path").length === opensBefore + 2, at());
    searchBox.value = "inner";
    const filterToggle = document.querySelector("#search-filters-toggle");
    const filters = document.querySelector("#search-filters");
    filterToggle.focus(); filterToggle.click(); await sleep(50);
    const filterBounds = filters.getBoundingClientRect();
    check("search filters open next to the field with the scope focused", filters.matches(":popover-open") &&
      document.activeElement.id === "search-scope" && filterBounds.left >= 0 && filterBounds.right <= innerWidth, at());
    const searchType = document.querySelector("#search-kind");
    searchType.value = "files";
    searchType.dispatchEvent(new Event("change"));
    const searchMatch = document.querySelector("#search-match");
    searchMatch.value = "regex";
    searchMatch.dispatchEvent(new Event("change"));
    check("the filters button marks active options", filterToggle.hasAttribute("data-active"), "");
    filters.hidePopover();
    searchBox.focus(); key("Enter"); await sleep(100);
    const patternCall = HOST_CALLS.filter(m => m.op === "tree_find").at(-1);
    check("Files submits the regex and type filter together", patternCall?.args.mode === "regex" && patternCall.args.folder === false, JSON.stringify(patternCall));
    key("Escape");
    check("Escape restores the tree and details", tree.getAttribute("role") === "tree" && !document.querySelector("#details").hidden, tree.getAttribute("role"));
    searchMatch.value = "text";
    searchMatch.dispatchEvent(new Event("change"));
    searchType.value = "";
    startAt("find", "");
    check("Search shortcut focuses Files in OneDrive scope", document.activeElement === searchBox &&
      document.querySelector("#search-scope").value === "drive" && searchBox.placeholder === "Search OneDrive" && !document.querySelector('nav [data-page="find"]'), at());
    searchMatch.value = "words";
    searchMatch.dispatchEvent(new Event("change"));
    searchBox.value = "q2 24";
    searchBox.dispatchEvent(new Event("input")); await sleep(300);
    check("OneDrive word matching asks for an indexable word", document.querySelector("#fd-sum").textContent.includes("at least 3 characters") &&
      !HOST_CALLS.some(m => m.op === "search" && m.args.q === "q2 24"), document.querySelector("#fd-sum").textContent);
    HOST_ANSWERS.search = {items:[{id:"report", name:"Budget-24.pdf", path:"/Budget-24.pdf", placement:"not synced"}]};
    const insideFiles = document.querySelector("#fd-onedrive");
    const insideSetting = insideFiles.checked;
    insideFiles.checked = true;
    searchBox.value = "pdf budget 24";
    searchBox.dispatchEvent(new Event("input")); await sleep(350);
    const wordsCall = HOST_CALLS.filter(m => m.op === "search").at(-1);
    check("All words searches names as you type", wordsCall?.args.mode === "words" && tree.textContent.includes("Budget-24.pdf"), tree.textContent);
    key("Enter"); await sleep(100);
    check("All words stays local on Enter even with content search enabled", document.querySelector("#fd-go").hidden &&
      !HOST_CALLS.some(m => m.op === "search_onedrive" && m.args.q === "pdf budget 24"), "");
    insideFiles.checked = insideSetting;
    key("Escape");
    searchMatch.value = "text";
    searchMatch.dispatchEvent(new Event("change"));
    document.querySelector("#search-scope").value = "root";
    document.querySelector("#search-scope").dispatchEvent(new Event("change"));
    await sleep(300);

    // Folder scope, path words, filters, paging, suggestions, and presets.
    HOST_ANSWERS.search_browse = a => a.suggest_only ? {items:[], more:false, suggestion:"invoice"} : {
      items:a.limit > 50 ? [{rel:"Docs/invoice.pdf"},{rel:"Docs/receipt.pdf"}] : [{rel:"Docs/invoice.pdf"}],
      more:a.limit === 50
    };
    row("Docs").dispatchEvent(new MouseEvent("contextmenu", {bubbles:true, cancelable:true, clientX:200, clientY:100}));
    [...document.querySelectorAll("#ctx button")].find(b => b.textContent === "Search within this folder").click();
    check("Search within a folder shows the selected path and focuses input",
      !document.querySelector("#search-folder").hidden && document.querySelector("#search-folder-path").textContent.includes("Docs")
      && document.activeElement === searchBox, at());
    searchMatch.value = "paths";
    document.querySelector("#search-extension").value = "pdf";
    document.querySelector("#search-after").value = "2026-10-01";
    document.querySelector("#search-min-size").value = "2";
    document.querySelector("#search-availability").value = "offline";
    document.querySelector("#search-sort").value = "newest";
    searchBox.value = "docs invoice";
    searchBox.dispatchEvent(new Event("input"));
    await sleep(300);
    check("Advanced search waits for submit", !HOST_CALLS.some(m => m.op === "search_browse" && m.args.q === "docs invoice"), "");
    key("Enter"); await sleep(100);
    const browseCall = HOST_CALLS.filter(m => m.op === "search_browse").at(-1)?.args;
    check("Advanced search sends folder ID, path words, filters, and sort",
      browseCall?.scope.local_id === "1" && browseCall.scope.rel === "Docs" && browseCall.paths && browseCall.mode === "words"
      && browseCall.filters.extension === "pdf" && browseCall.filters.min_bytes === 2000000 && browseCall.filters.after_ms > 0
      && browseCall.filters.availability === "offline" && browseCall.filters.sort === "newest"
      && tree.textContent.includes("invoice.pdf"), JSON.stringify(browseCall));
    document.querySelector("#search-more").focus();
    document.activeElement.click(); await sleep(100);
    check("Load more keeps previous results and adds the next page", tree.textContent.includes("receipt.pdf")
      && tree.textContent.includes("invoice.pdf") && !document.querySelector("#search-more"), tree.textContent);

    let savedQueries = [];
    HOST_ANSWERS.search_saved = () => savedQueries;
    HOST_ANSWERS.search_save = a => {
      savedQueries = savedQueries.filter(item => item.name !== a.name);
      if (a.form) savedQueries.push(a);
      return savedQueries;
    };
    filterToggle.click();
    document.querySelector("#search-saved").open = true; await sleep(100);
    document.querySelector("#search-save-name").value = "Project PDFs";
    document.querySelector("#search-preset-save").click(); await sleep(100);
    check("Saved search stores text, sort, and folder", savedQueries[0]?.form.q === "docs invoice"
      && savedQueries[0].form.scope.rel === "Docs" && savedQueries[0].form.sort === "newest", JSON.stringify(savedQueries));
    searchBox.value = "other";
    document.querySelector("#search-preset-run").click(); await sleep(100);
    check("Running a saved search restores its inputs and results", searchBox.value === "docs invoice"
      && tree.textContent.includes("invoice.pdf"), tree.textContent);
    filterToggle.click();
    document.querySelector("#search-preset-delete").click(); await sleep(100);
    check("A saved search can be removed", savedQueries.length === 0 && document.querySelector("#search-preset-run").disabled, "");
    filters.hidePopover();
    for (const id of ["search-extension","search-after","search-min-size"]) document.getElementById(id).value = "";
    searchMatch.value = "text";
    document.querySelector("#search-availability").value = "any";
    document.querySelector("#search-sort").value = "relevance";
    searchBox.value = "";
    document.querySelector("#search-folder-clear").click();
    HOST_ANSWERS.tree_find = a => ({items: a.q === "invoice" ? [{rel:"Docs/invoice.pdf"}] : [], more:false});
    searchBox.value = "invioce";
    key("Enter"); await sleep(100);
    [...tree.querySelectorAll("button")].find(b => b.textContent === "Try invoice").click(); await sleep(100);
    check("A spelling suggestion reruns the corrected query", searchBox.value === "invoice" && tree.textContent.includes("invoice.pdf"), tree.textContent);
    key("Escape");

    // Drive and network share catalogs have independent controls and scopes.
    check("Setup leaves local drive indexing off and passes the choice", !document.querySelector("#setup-drive-index").checked &&
      setupArgs().local_drives === false, "");
    document.querySelector("#setup-drive-index").checked = true;
    check("Setup can opt in to local drive indexing", setupArgs().local_drives === true, "");
    document.querySelector("#setup-drive-index").checked = false;
    check("Setup leaves network share indexing off", !document.querySelector("#setup-share-index").checked &&
      setupArgs().network_shares === false, "");
    document.querySelector("#setup-share-index").checked = true;
    check("Setup can opt in to network share indexing", setupArgs().network_shares === true, "");
    document.querySelector("#setup-share-index").checked = false;
    const snapshotBeforeIndex = HOST_ANSWERS.snapshot;
    const saveBeforeIndex = HOST_ANSWERS.save;
    let indexSettings = {local_drives:false, network_shares:false, index_paused:false};
    HOST_ANSWERS.snapshot = a => {
      const s = snapshotBeforeIndex(a);
      return s.search ? {...s, search:{...s.search, ...indexSettings}} : s;
    };
    HOST_ANSWERS.save = a => {
      if (a.section === "search") Object.assign(indexSettings, a.value);
      return null;
    };
    HOST_ANSWERS.drive_index_status = () => ({enabled:indexSettings.local_drives, paused:indexSettings.index_paused,
      drives:[{drive:"C:\\",status:"Ready"}]});
    show("general"); await sleep(80);
    document.querySelector("#fd-local-drives").click(); await sleep(140);
    check("General enables the local index and shows per-drive status", indexSettings.local_drives &&
      document.querySelector("#fd-index-status").textContent.includes("Ready"), document.querySelector("#fd-index-status").textContent);
    document.querySelector("#fd-index-paused").click(); await sleep(140);
    check("General can pause indexing", indexSettings.index_paused &&
      document.querySelector("#fd-index-status").textContent.includes("paused"), document.querySelector("#fd-index-status").textContent);
    document.querySelector("#fd-index-paused").click(); await sleep(140);
    document.querySelector("#fd-network-shares").click(); await sleep(140);
    check("General can enable network share indexing", indexSettings.network_shares, "");
    show("files");
    const diskHit = {id:"local-hit",name:"catalog.pdf",path:"C:/data/catalog.pdf",local:"C:\\data\\catalog.pdf",placement:"here"};
    HOST_ANSWERS.search_drives = {items:[diskHit], ready:1, more:false};
    HOST_ANSWERS.search_shares = {items:[{...diskHit,id:"network-hit",path:"Z:/catalog.pdf",local:"Z:\\catalog.pdf",
      placement:"on network share"}],ready:1,more:false};
    HOST_ANSWERS.search_everywhere = {items:[diskHit, {id:"shared-hit",name:"catalog shared.pdf",path:"/catalog shared.pdf",
      pair:"pair:Photos",placement:"not synced"}],ready:1,more:false};
    for (const [scope, op] of [["pc", "search_drives"],["shares","search_shares"],["everywhere","search_everywhere"]]) {
      const scopeBox = document.querySelector("#search-scope");
      check(scope + " is offered after enabling the index", !scopeBox.querySelector("option[value=" + scope + "]").hidden, "");
      scopeBox.value = scope;
      searchBox.value = "catalog";
      searchBox.dispatchEvent(new Event("input")); await sleep(300);
      check(scope + " searches without the selected sync root", tree.textContent.includes("catalog.pdf") &&
        HOST_CALLS.filter(m => m.op === op).at(-1)?.args.root === null, tree.textContent);
      if (scope === "shares") {
        [...tree.querySelectorAll(".search-result-name")].find(b => b.textContent === "catalog.pdf").click();
        check("A network result opens through its mapped drive", HOST_CALLS.filter(m => m.op === "open_path").at(-1)?.args.path === "Z:\\catalog.pdf", "");
      }
    }
    [...tree.querySelectorAll(".search-result-name")].find(b => b.textContent === "catalog shared.pdf").click();
    check("Everywhere opens a shared result in its own pair", HOST_CALLS.filter(m => m.op === "open_in_onedrive").at(-1)?.args.root === "pair:Photos", "");
    HOST_ANSWERS.snapshot = snapshotBeforeIndex;
    HOST_ANSWERS.save = saveBeforeIndex;
    await load();
    document.querySelector("#search-scope").value = "root";
    searchBox.focus(); key("Escape");

    // Memory view reads one scope and opens locations without opening files.
    const diskFile = {id:"11", name:"clip.mp4", bytes:800, location:"C:\\Sync\\Videos\\clip.mp4"};
    const diskFolder = {id:"10", name:"Videos", bytes:900, folder:true, expandable:true,
      location:"C:\\Sync\\Videos", preview:{bytes:900, other:100, items:[diskFile]}};
    HOST_ANSWERS.memory_view = a => a.on_disk
      ? a.folder ? diskFolder.preview : {bytes:1200, other:0, items:[diskFolder,
          {id:"12", name:"notes.txt", bytes:300, location:"C:\\Sync\\notes.txt"}]}
      : {bytes:5000, other:0, items:[{id:"drive-file", name:"cloud-only.bin", bytes:5000, location:"cloud-root"}]};
    const mainTab = tabs()[0], map = document.querySelector("#memory-map");
    mainTab.dispatchEvent(new MouseEvent("contextmenu", {bubbles:true, cancelable:true, clientX:200, clientY:100}));
    check("Main folder context menu offers Memory view", document.activeElement.textContent === "Memory view", at());
    document.activeElement.click(); await sleep(140);
    check("Memory view replaces both panes and starts on disk", !document.querySelector("#memory-view").hidden &&
      document.querySelector("#files-pane").getBoundingClientRect().width === 0 &&
      document.querySelector('#memory-scope [data-scope="disk"]').getAttribute("aria-pressed") === "true", map.textContent);
    const area = id => {
      const rect = map.querySelector('[data-memory-key="item:' + id + '"]').parentElement.getBoundingClientRect();
      return rect.width * rect.height;
    };
    const ratio = area("10") / area("12");
    check("folder tiles are sized by bytes", Math.abs(ratio - 3) < .07, ratio);
    check("large folders show nested file tiles", !!map.querySelector('.memory-children [data-memory-key="item:11"]'), map.textContent);
    map.querySelector('[data-memory-key="item:11"]').click(); await sleep(30);
    check("an on-disk tile reveals the file in Explorer", HOST_CALLS.filter(m => m.op === "reveal").at(-1)?.args.path === diskFile.location, "");
    map.querySelector('[data-memory-key="folder:10"]').click(); await sleep(50);
    check("folder zoom requests its own map", HOST_CALLS.filter(m => m.op === "memory_view").at(-1)?.args.folder === "10" &&
      document.querySelector("#memory-path").textContent.includes("Videos"), map.textContent);
    document.querySelector('#memory-scope [data-scope="drive"]').click(); await sleep(50);
    const driveRequest = HOST_CALLS.filter(m => m.op === "memory_view").at(-1);
    check("Whole drive switches scope and returns to its root", driveRequest?.args.on_disk === false &&
      driveRequest.args.folder === null && map.textContent.includes("cloud-only.bin"), map.textContent);
    map.querySelector(".memory-open").click(); await sleep(30);
    check("OneDrive file tiles open the containing folder", HOST_CALLS.filter(m => m.op === "open_in_onedrive").at(-1)?.args.id === "cloud-root", "");
    document.querySelector("#memory-back").click();
    check("Memory view Back restores Files and its focus", document.querySelector("#memory-view").hidden &&
      document.querySelector("#files-pane").getBoundingClientRect().width > 0 && document.activeElement === mainTab, at());
    key("F10", {shiftKey:true});
    check("keyboard opens the main folder context menu", document.activeElement.textContent === "Memory view", at());
    document.querySelector("#ctx").hidePopover();
    await sleep(50);
    // The button beside Add opens the same map, and Back gives focus to it.
    const memoryButton = document.querySelector("#memory-open");
    check("Files offers a visible Memory view button with a main folder", !memoryButton.hidden && memoryButton.textContent === "Memory view", memoryButton.hidden);
    memoryButton.focus(); memoryButton.click(); await sleep(140);
    check("the Memory view button opens the map and hides itself", !document.querySelector("#memory-view").hidden &&
      memoryButton.getBoundingClientRect().width === 0 && document.activeElement.id === "memory-back", at());
    document.querySelector("#memory-back").click();
    check("Back from the button gives focus to the button", document.querySelector("#memory-view").hidden && document.activeElement === memoryButton, at());

    showStatus({ activity: "Idle", paused: {}, last: {at_ms: Date.now(), done: 3} });
    check("the status tile's second line says when it last synced", document.querySelector("#st-sub").textContent.startsWith("Last sync ")
      && document.querySelector("#agent").closest("nav") !== null, document.querySelector("#st-sub").textContent);
    showStatus({ activity: "Syncing", paused: {}, problem: {kind: "network", title: "Can't reach OneDrive", detail: "", action: "", since_ms: 1, attempts: 1, technical: ""} });
    check("a problem takes the status tile's second line", document.querySelector("#st-sub").textContent === "Can't reach OneDrive", document.querySelector("#st-sub").textContent);
    showStatus({ activity: "Retrying", paused: {} });
    check("routine retries read as catching up", document.querySelector("#st-btn").textContent.includes("Catching up"), "");
    showStatus(null);

    // The status menu, opened by its button.
    document.querySelector("#st-btn").focus();
    document.querySelector("#st-btn").click(); await sleep(150);
    const st = [...document.querySelectorAll("#st-menu button")];
    check("the status menu opens on its first item", document.querySelector("#st-menu").matches(":popover-open") && document.activeElement === st[0], at());
    key("ArrowUp"); await sleep(50);
    check("Up from the first item wraps to the last", document.activeElement === st[st.length - 1], document.activeElement.textContent);
    document.querySelector("#st-menu").hidePopover(); await sleep(150);
    check("closing it gives focus back to its button", document.activeElement.id === "st-btn", at());

    // A waiting safety stop: Review opens its list; where to decide follows
    // the icon in the taskbar corner, by kind, and the window approves none.
    const stopStatus = (stops, overflow = null) => ({activity: "WaitingForYou", paused: {local: false, remote: false},
      safety_stops: stops, overflow, version: "0.0.0"});
    const stopOf = (kind, code) => ({kind, code, side: "local", count: 3, at_least: false, recent: 0, synced_items: 50});
    const menuItems = () => [...document.querySelectorAll("#st-actions button")].map(b => b.textContent);
    const stDetail = () => document.querySelector("#st-detail").textContent;
    HOST_ANSWERS.stops = a => [{code: "c1", header: "3 files on this PC no longer look like their type.",
      rows: [{action: "upload", path: "/Docs/a.docx", to: null, note: ""}], matching: 1, unwritten: 0}];
    snap.agent.tray_icon = true;
    showStatus(stopStatus([stopOf("content", "c1")]));
    check("a waiting stop offers Review first", menuItems()[0] === "Review", menuItems());
    check("with the icon, decisions point to its menu", stDetail().includes("Decide from the icon's menu."), stDetail());
    const callsBeforeReview = HOST_CALLS.length;
    document.querySelector("#st-btn").click(); await sleep(100);
    document.querySelector("#st-actions button").click(); await sleep(300);
    check("Review opens Activity on Safety stops", document.querySelector("#lists").classList.contains("on")
      && document.querySelector('#ls-tabs [data-tab="stops"]').getAttribute("aria-pressed") === "true"
      && !document.querySelector("#st-menu").matches(":popover-open"), document.querySelector(".page.on").id);
    check("Review only reads", HOST_CALLS.slice(callsBeforeReview).every(m => m.op !== "control"), JSON.stringify(HOST_CALLS.slice(callsBeforeReview).map(m => m.op)));
    const lsSum = () => document.querySelector("#ls-sum").textContent;
    check("with the icon, the list points to its menu", lsSum().includes("Decide from the icon's menu."), lsSum());
    // The icon turned off: the status and the list say how without it.
    document.querySelector('[data-agent="tray_icon"]').checked = false;
    document.querySelector('[data-agent="tray_icon"]').dispatchEvent(new Event("change")); await sleep(200);
    check("turning the icon off updates the status menu", !stDetail().includes("icon's menu") && stDetail().includes("Some edited files look encrypted."), stDetail());
    const contentSays = lsSum();
    check("without the icon, a content stop says check and rewind before approving", !contentSays.includes("icon's menu")
      && contentSays.indexOf("Rewind puts their folder back") >= 0
      && contentSays.indexOf("Rewind puts their folder back") < contentSays.indexOf("oneup approve c1")
      && contentSays.includes("Only if you changed them yourself"), contentSays);
    for (const [kind, says] of [["mass", "If you meant these changes: oneup approve c1"], ["removal", "on the Files page, Duplicates."],
        ["rewind", "Approve the rewind on the Recovery page."]]) {
      showStatus(stopStatus([stopOf(kind, "c1")]));
      await loadList(false);
      check("without the icon, a " + kind + " stop says how to answer it", lsSum().includes(says) && !lsSum().includes("icon's menu")
        && (kind === "mass" || !lsSum().includes("oneup approve")), lsSum());
    }
    // Kind not known yet: the content guard's header still says check first; nothing else offers approving.
    showStatus(stopStatus([]));
    await loadList(false);
    check("a stop whose kind isn't known yet never offers approving blindly", lsSum().includes("Rewind puts their folder back")
      && lsSum().indexOf("Rewind puts their folder back") < lsSum().indexOf("oneup approve c1"), lsSum());
    HOST_ANSWERS.stops = [{code: "u1", header: "Something waits.", rows: [], matching: 0, unwritten: 0}];
    await loadList(false);
    check("an unknown stop without a header to go by offers no approval", !lsSum().includes("oneup approve"), lsSum());
    showStatus(stopStatus([], {count: 2, bytes: 10, room: 0, code: "o1", waiting: true}));
    check("without the icon, removed files that don't fit name the commands", stDetail().includes("oneup keep o1") && stDetail().includes("oneup discard o1")
      && !menuItems().includes("Review"), stDetail());
    snap.agent.tray_icon = true;
    document.querySelector('[data-agent="tray_icon"]').checked = true;
    showStatus(null);
    show("files"); await sleep(200);

    // Settings, at the foot of the list: its pages replace the list, and Back returns.
    const before = document.querySelector(".page.on").id;
    const gear = document.querySelector("#nav-open-settings");
    gear.focus(); gear.click(); await sleep(100);
    check("Settings shows the settings pages", document.querySelector("#nav-app").hidden
      && !document.querySelector("#nav-settings").hidden && document.querySelector("#general").classList.contains("on"), "");
    check("focus goes to Back", document.activeElement.id === "nav-back", at());
    document.activeElement.click(); await sleep(100);
    check("Back returns to the page before", !document.querySelector("#nav-app").hidden
      && document.querySelector(".page.on").id === before, document.querySelector(".page.on").id);
    check("focus goes back to Settings", document.activeElement.id === "nav-open-settings", at());

    // Bulk repair is a before/after preview, never a silent rename.
    document.querySelector('nav [data-page="lists"]').click(); await sleep(200);
    document.querySelector('[data-tab="unsynced"]').click(); await sleep(300);
    const repairButton = () => [...document.querySelectorAll("#lists button")].find(b => b.textContent === "Repair names");
    check("invalid names offer bulk repair", !!repairButton(), document.querySelector("#lists").textContent);
    repairButton().click(); await sleep(200);
    const repairDialog = document.querySelector("#dlg-resolve");
    check("repair shows every proposed new name", repairDialog.open && document.querySelectorAll("#rs-repairs tbody tr").length === 2
      && document.querySelector("#rs-repairs").textContent.includes("bad_.txt"), repairDialog.textContent);
    check("repair shows skipped items", document.querySelector("#rs-facts").textContent.includes("/busy."), repairDialog.textContent);
    check("preview doesn't queue anything", !HOST_CALLS.some(m => m.op === "unsynced_resolve"), "");
    repairDialog.querySelector('[value="cancel"]').click(); await sleep(100);
    check("cancel doesn't queue anything", !HOST_CALLS.some(m => m.op === "unsynced_resolve"), "");
    repairButton().click(); await sleep(200);
    document.querySelector("#rs-go").click(); await sleep(300);
    const queuedRepair = HOST_CALLS.find(m => m.op === "unsynced_resolve");
    check("repair confirms exactly the previewed batch", queuedRepair && queuedRepair.args.choice === "repair-names"
      && queuedRepair.args.all && queuedRepair.args.expect === "repair-preview-code", JSON.stringify(queuedRepair));
    check("repair closes after queueing", !repairDialog.open, repairDialog.open);

    // Apps: a program opens its files from the keyboard, and keeps focus across reloads.
    document.querySelector('nav [data-page="apps"]').click(); await sleep(400);
    const prog = document.querySelector("#apps-table .cell-btn");
    check("a program is a button", prog && prog.getAttribute("aria-expanded") === "false", prog && prog.outerHTML);
    prog.focus(); prog.click(); await sleep(300);
    check("it opens its files", document.querySelector("#apps-table .cell-btn").getAttribute("aria-expanded") === "true", "");
    await loadApps(true); await sleep(100);
    check("a reload keeps focus on it", document.activeElement.classList.contains("cell-btn"), at());

    // Network: the sync interval, this network's settings and the metered
    // ones are filled in and reachable from the keyboard.
    document.querySelector('nav [data-page="network"]').click(); await sleep(300);
    check("the sync interval is shown", document.querySelector('[data-sync="interval_minutes"]').value === "15",
      document.querySelector('[data-sync="interval_minutes"]').value);
    check("this network is named", document.querySelector("#net-name").textContent === "Home Wi-Fi", document.querySelector("#net-name").textContent);
    check("its own settings are shown", document.querySelector('[data-net-this="transfer"]').value === "small"
      && document.querySelector('[data-net-this="keep_push"]').value === "on" && !document.querySelector("#net-forget").hidden,
      document.querySelector('[data-net-this="transfer"]').value);
    check("the metered ones too", document.querySelector('[data-net-metered="transfer"]').value === "paused"
      && document.querySelector('[data-net-metered="budget_mb"]').value === "2000", document.querySelector('[data-net-metered="budget_mb"]').value);
    // This network and Metered connections start folded; each opens from its heading.
    for (const id of ["#net-this", "#net-metered"]) {
      const d = document.querySelector(id), sum = d.querySelector("summary");
      check(id + " starts folded", !d.open, "");
      sum.focus();
      check(id + "'s heading takes focus", document.activeElement === sum, at());
      sum.click(); await sleep(50);
      check(id + " opens", d.open, "");
    }
    for (const sel of ['[data-sync="interval_minutes"]', '[data-net-this="transfer"]', '[data-net-metered="upload_kib"]']) {
      const e = document.querySelector(sel);
      e.focus();
      check(sel + " takes focus", document.activeElement === e, at());
    }
    check("Work offline waits for the agent to run", document.querySelector("#net-offline").disabled, "");
    // Sharing remembers each tab and retains the continuation it showed.
    let sharingReads = 0;
    let sharingAccount = "fixture-account-a";
    HOST_ANSWERS.sharing_account = () => sharingAccount;
    HOST_ANSWERS.sharing_list = a => {
      sharingReads++;
      return {items:[{path: a.after ? "/second.txt" : "/first.txt", error:"", links:[{
        kind:"Anyone with the link", access:"Can view", who:[], id:"link", code:"fixture-code"
      }]}], next: a.after ? null : "next", checked: 1};
    };
    HOST_ANSWERS.sharing_with_me = {items:[], more:false};
    show("shared"); await sleep(100);
    document.querySelector('#sg-tabs [data-tab="with"]').click(); await sleep(100);
    document.querySelector('#sg-tabs [data-tab="by"]').click(); await sleep(100);
    check("returning to a Sharing tab reuses recent results", sharingReads === 1 &&
      document.querySelector("#sg-table").textContent.includes("first.txt"), sharingReads);
    document.querySelector("#sg-more button").click(); await sleep(100);
    check("a cached Sharing list can continue from the next page", sharingReads === 2 &&
      document.querySelector("#sg-table").textContent.includes("second.txt"), sharingReads);
    document.querySelector("#sg-refresh").click(); await sleep(100);
    check("Sharing Refresh reads from OneDrive again", sharingReads === 3 &&
      !document.querySelector("#sg-table").textContent.includes("second.txt"), sharingReads);
    sharingAccount = "fixture-account-b";
    await loadSharing();
    check("another account never uses the previous Sharing results", sharingReads === 4, sharingReads);

    // Recovery keeps independent tasks, with keyboard navigation and exact review codes.
    window.confirm = () => true;
    const recoveryEntry = HOST_CALLS.length;
    document.querySelector('nav [data-page="recovery"]').click(); await sleep(100);
    check("Recovery opens kept copies and only loads the selected view",
      document.querySelector("#rc-tab-kept").getAttribute("aria-selected") === "true" &&
      HOST_CALLS.slice(recoveryEntry).filter(m => ["rewind_state", "conflicts", "cloud_bin", "kept"].includes(m.op))
        .map(m => m.op).join(",") === "kept", "");
    document.querySelector("#rc-tab-kept").focus(); key("ArrowRight"); await sleep(100);
    check("Recovery arrows select the next tab and hide the previous panel",
      document.activeElement.id === "rc-tab-deleted" && document.querySelector("#rc-panel-kept").hidden &&
      !document.querySelector("#rc-panel-deleted").hidden, at());
    const recoveryScroll = document.querySelector("#main");
    const recoveryBottom = document.querySelector("#rc-bin");
    const tallRecovery = document.createElement("div");
    tallRecovery.style.height = "2500px";
    recoveryBottom.before(tallRecovery);
    recoveryScroll.scrollTop = recoveryScroll.scrollHeight;
    window.scrollTo(0, 300);
    check("Recovery scrolls its content inside the main pane", recoveryScroll.scrollTop > 0 && window.scrollY === 0 &&
      recoveryBottom.getBoundingClientRect().bottom <= recoveryScroll.getBoundingClientRect().bottom,
      [recoveryScroll.scrollTop, window.scrollY]);
    show("lists");
    check("switching away from Recovery resets the main scroll", recoveryScroll.scrollTop === 0, recoveryScroll.scrollTop);
    tallRecovery.remove();
    const restore = document.querySelector("#rc-bin button");
    check("a deleted item's Restore names it", restore && restore.getAttribute("aria-label") === "Restore /Docs/gone.txt", restore?.outerHTML);
    show("recovery"); await sleep(100);
    const binRestore = document.querySelector("#rc-bin button");
    binRestore.focus(); binRestore.click(); await sleep(100);
    check("queuing a restore keeps focus and shows a lasting receipt",
      document.activeElement === binRestore && binRestore.textContent === "Queued" &&
      document.querySelector("#rc-message").textContent.includes("/Docs/gone.txt"), at());
    const restoreCalls = HOST_CALLS.filter(m => m.op === "cloud_bin_restore").length;
    binRestore.click();
    check("a queued row cannot submit twice", HOST_CALLS.filter(m => m.op === "cloud_bin_restore").length === restoreCalls, "");
    document.querySelector("#rc-activity").click();
    check("the restore receipt links to recent Activity", document.querySelector("#lists").classList.contains("on") &&
      document.querySelector('#ls-tabs [data-tab="log"]').getAttribute("aria-pressed") === "true", at());

    HOST_ANSWERS.conflicts = Array.from({length: 26}, (_, i) => ({
      path: "/conflict-" + i + ".txt", copy_path: "/copy-" + i + ".txt",
      original: {size: 20}, copy: {size: 30}, original_ms: 1, copy_ms: 2
    }));
    HOST_ANSWERS.kept = Array.from({length: 26}, (_, i) => ({id: i, name: "kept-" + i, bytes: 20, at_ms: 1}));
    show("recovery", "kept"); await sleep(100);
    check("Recovery shows one page of kept copies", document.querySelectorAll("#rc-kept tbody tr").length === 25, "");
    document.querySelector('#rc-kept [data-direction="1"]').click();
    check("kept copies can reach their last page", document.querySelector("#rc-kept tbody").textContent.includes("kept-25"), "");
    document.querySelector("#rc-tab-conflicts").click(); await sleep(100);
    check("Recovery shows one page of conflicts", document.querySelectorAll("#cf-table tbody tr").length === 25, "");
    document.querySelector('#cf-pages [data-direction="1"]').click();
    check("conflicts can reach their last page", document.querySelector("#cf-table tbody").textContent.includes("conflict-25.txt") &&
      document.querySelectorAll("#cf-table tbody tr").length === 1, "");
    document.querySelector("#cf-batch button").click(); await sleep(100);
    const batch = HOST_CALLS.filter(m => m.op === "conflict_keep_batch").at(-1);
    check("batch decisions include conflicts from every page", batch?.args.keep === "original" &&
      batch.args.conflicts.length === 26 && batch.args.conflicts[0].path === "/conflict-0.txt", batch?.args.conflicts.length);
    HOST_ANSWERS.conflicts = [];
    HOST_ANSWERS.kept = [];

    show("recovery", "versions");
    const savedVersions = HOST_ANSWERS.item_versions;
    let finishVersions;
    HOST_ANSWERS.item_versions = () => new Promise(resolve => { finishVersions = resolve; });
    const versionPath = document.querySelector("#rv-path");
    versionPath.value = "first.txt";
    document.querySelector("#rv-form").requestSubmit();
    versionPath.value = "second.txt";
    versionPath.dispatchEvent(new Event("input"));
    finishVersions(savedVersions);
    await sleep(100);
    check("editing the version path removes old results even when the lookup finishes late",
      document.querySelector("#rv-list").children.length === 0, "");
    HOST_ANSWERS.item_versions = savedVersions;
    HOST_ANSWERS.pick_file = "C:\\Sync\\report.docx";
    document.querySelector("#rv-browse").focus();
    document.querySelector("#rv-browse").click(); await sleep(100);
    check("Browse shows the selected file's versions without another click", document.activeElement.id === "rv-browse" &&
      HOST_CALLS.filter(m => m.op === "item_versions").at(-1)?.args.path === HOST_ANSWERS.pick_file &&
      !!document.querySelector("#rv-list tbody tr"), at());
    delete HOST_ANSWERS.pick_file;

    show("recovery", "rewind"); await sleep(100);
    document.querySelector("#rw-date").value = "2026-01-01";
    document.querySelector("#rw-time").value = "10:00";
    const savedPreview = HOST_ANSWERS.rewind_preview;
    let finishPreview;
    HOST_ANSWERS.rewind_preview = () => new Promise(resolve => { finishPreview = resolve; });
    document.querySelector("#rw-preview").click();
    const folder = document.querySelector("#rw-folder");
    folder.value = "/Other";
    folder.dispatchEvent(new Event("input", {bubbles: true}));
    finishPreview(savedPreview({})); await sleep(100);
    check("a late preview cannot replace an edited folder",
      document.querySelector("#rw-result").hidden && folder.value === "/Other", "");
    HOST_ANSWERS.rewind_preview = savedPreview;
    document.querySelector("#rw-preview").focus();
    document.querySelector("#rw-preview").click(); await sleep(100);
    const more = document.querySelector("#rw-actions button");
    check("preview focuses its heading and names the target", document.activeElement.id === "rw-stage" &&
      document.querySelector("#rw-target").textContent.includes("/Docs"), at());
    check("a long preview starts with Show more", more?.textContent === "Show more", more?.textContent);
    more.focus(); more.click(); await sleep(100);
    check("Show more gives focus to Continue", document.activeElement.textContent === "Continue", at());
    document.activeElement.click(); await sleep(100);
    check("continuing queues the reviewed code and focuses approval",
      document.activeElement.textContent === "Approve" && document.querySelector("#rw-form").hidden &&
      HOST_CALLS.filter(m => m.op === "rewind_start").at(-1)?.args.expect === "0123456789abcdef", at());
    document.activeElement.click(); await sleep(100);
    check("a list that changed before approval is shown again, from its start",
      document.activeElement.textContent === "Show more" && !document.querySelector("#rw-actions").textContent.includes("Approve"), at());
    document.activeElement.click(); await sleep(100);
    check("the new list is offered for approval once all of it is shown", document.activeElement.textContent === "Approve", at());
    const savedApprove = HOST_ANSWERS.rewind_approve;
    HOST_ANSWERS.rewind_approve = {approved: true};
    document.activeElement.click(); await sleep(100);
    check("approval submits the refreshed code and replaces the review controls",
      HOST_CALLS.filter(m => m.op === "rewind_approve").at(-1)?.args.code === "fedcba9876543210" &&
      document.querySelector("#rw-stage").textContent === "Approval submitted" &&
      !document.querySelector("#rw-actions").textContent.includes("Approve"), at());
    HOST_ANSWERS.rewind_approve = savedApprove;
    const cancel = [...document.querySelectorAll("#rw-actions button")].find(b => b.textContent === "Cancel");
    cancel.focus(); cancel.click(); await sleep(100);
    check("cancelling returns focus to Preview", document.activeElement.id === "rw-preview", at());

    const savedRewindState = HOST_ANSWERS.rewind_state;
    HOST_ANSWERS.rewind_state = {since_ms: 1, job: {folder: "/Docs", at_ms: 5000, approved: false}, code: "unseen"};
    document.querySelector("#rc-refresh").click(); await sleep(100);
    check("a resumed job with a mismatched preview links to the current safety stop without an Approve button",
      document.querySelector("#rw-actions button")?.textContent === "Safety stops" &&
      !document.querySelector("#rw-actions").textContent.includes("Approve"), "");
    HOST_ANSWERS.rewind_state = {since_ms: 1, job: {folder: "/Docs", at_ms: 5000, approved: true, ran: 3, left_alone: 0}, code: null};
    document.querySelector("#rc-refresh").click(); await sleep(100);
    check("refresh shows rewind progress", document.querySelector("#rw-stage").textContent === "Rewinding" &&
      document.querySelector("#rw-note").textContent.includes("3 changes made"), "");
    HOST_ANSWERS.rewind_state = savedRewindState;
    document.querySelector("#rc-refresh").click(); await sleep(100);
    check("when a rewind ends its result points to Activity",
      document.querySelector("#rw-stage").textContent === "Rewind ended" &&
      document.querySelector("#rw-actions button")?.textContent === "View activity", "");
    document.querySelector("#nav-open-settings").click();
    document.querySelector('nav button[data-page="general"]').click(); await sleep(300);
    const sharedDescription = document.querySelector("#shared-settings>.note").getBoundingClientRect();
    const sharedActions = document.querySelector("#shared-settings>.actions").getBoundingClientRect();
    const sharedAutomatic = document.querySelector("#shared-settings>.ck").getBoundingClientRect();
    check("shared settings have space around their action row", sharedActions.top - sharedDescription.bottom >= 16
      && sharedAutomatic.top - sharedActions.bottom >= 16, "");
    check("Updates are in About and setup stays in General", document.querySelector("#upd-auto").closest(".page").id === "about" &&
      document.querySelector("#upd-check").closest(".page").id === "about" &&
      document.querySelector("#setup-rerun").closest(".page").id === "general", "");
    const beforeSetupCalls = HOST_CALLS.length;
    document.querySelector("#setup-rerun").focus(); document.activeElement.click(); await sleep(100);
    check("Updates reopens setup and focuses the current local folder", document.querySelector("#setup").classList.contains("on")
      && document.activeElement.id === "setup-local" && document.activeElement.value === "C:\\Sync", at());
    check("reopening retains saved exclusions and needs another preview", document.querySelector("#setup-preset").value === "imported"
      && document.querySelector("#start-btn").disabled, "");
    check("reopening makes no host mutations", HOST_CALLS.slice(beforeSetupCalls).every(m => !["setup_start", "setup_select", "sign_out", "stop"].includes(m.op)), "");
    check("setup contains the shared settings controls", document.querySelector("#setup-shared-slot #shared-settings"), "");
    document.querySelector("#preview-btn").click(); await sleep(300);
    check("setup shows the first preview page", document.querySelector("#preview").textContent === "First page\n", "");
    check("setup has another page", !document.querySelector("#preview-next").disabled, "");
    document.querySelector("#preview-next").click(); await sleep(300);
    check("setup can reach the last preview page", document.querySelector("#preview").textContent === "Last page\n"
      && document.querySelector("#preview-next").disabled, "");
    document.querySelector("#preview-prev").click(); await sleep(300);
    check("setup can return to the first page", document.querySelector("#preview").textContent === "First page\n"
      && document.querySelector("#preview-prev").disabled, "");
    const localChoice = document.querySelector("#setup-choice-list input");
    check("initial local-only file starts unselected", localChoice && !localChoice.checked, "");
    localChoice.click(); await sleep(300);
    check("choosing an upload records that item and requires a new preview", HOST_CALLS.some(m=>m.op==="setup_select" && m.args.key==="l:1" && m.args.selected)
      && document.querySelector("#start-btn").disabled, "");
    document.querySelector("#shared-review").click(); await sleep(300);
    check("portable settings are compared before import", document.querySelector("#shared-comparison").textContent.includes("build/")
      && !HOST_CALLS.some(m=>m.op==="shared_settings_import"), "");
    check("automatic publication needs opt-in", !document.querySelector("#shared-auto").checked, "");
    document.querySelector("#shared-import").click(); await sleep(500);
    check("import binds the reviewed document", HOST_CALLS.some(m=>m.op==="shared_settings_import" && m.args.code==="reviewed-settings" && !m.args.automatic), "");

    // Switching folders while the old folder's replies are still in flight.
    const savedTree = HOST_ANSWERS.tree, savedSnapshot = HOST_ANSWERS.snapshot;
    let oldTree;
    HOST_ANSWERS.tree = a => a.root === "main" ? new Promise(resolve => oldTree = resolve)
      : {items:[{name:"photo.jpg",folder:false,state:"synced",here:true}],more:0};
    const pendingTree = selectRoot("main");
    await sleep(50);
    await selectRoot("pair:Photos");
    oldTree({items:[{name:"stale.txt",folder:false,state:"synced",here:true}],more:0});
    await pendingTree;
    check("a previous folder's listing cannot populate the selected folder", F.root.id === "pair:Photos"
      && F.nodes.has("photo.jpg") && !F.nodes.has("stale.txt"), [...F.nodes.keys()]);
    HOST_ANSWERS.tree = savedTree;
    let oldSnapshot;
    HOST_ANSWERS.snapshot = a => a && a.root === "main" ? new Promise(resolve => oldSnapshot = resolve)
      : {...savedSnapshot(a), marker:"photos"};
    const pendingSnapshot = selectRoot("main");
    await sleep(50);
    await selectRoot("pair:Photos");
    oldSnapshot({...savedSnapshot({root:"main"}), marker:"stale"});
    await pendingSnapshot;
    check("a previous folder's settings cannot replace the selected folder's settings", F.rs.marker === "photos", F.rs.marker);
    HOST_ANSWERS.snapshot = savedSnapshot;
    let oldDuplicates;
    HOST_ANSWERS.duplicates = a => a.root === "main" ? new Promise(resolve => oldDuplicates = resolve)
      : {page:[{marker:"photos"}],next:null};
    await selectRoot("main");
    const pendingDuplicates = loadDupes(false);
    await sleep(50);
    await selectRoot("pair:Photos");
    await loadDupes(false);
    oldDuplicates({page:[{marker:"stale"}],next:null});
    await pendingDuplicates;
    check("a previous folder's duplicates cannot replace the selected folder's results", D.root === "pair:Photos"
      && D.groups.length === 1 && D.groups[0].marker === "photos", JSON.stringify(D.groups));
    const orders = [];
    const orderControl = seg([["first","First"],["normal","Normal"],["last","Last"]], "normal", v => orders.push(v));
    const orderButtons = orderControl.querySelectorAll("button");
    orderButtons[0].click(); orderButtons[1].click(); orderButtons[1].click();
    check("sync order can return to its original selection without reopening details", orders.join(",") === "first,normal"
      && orderButtons[1].getAttribute("aria-pressed") === "true", orders);
    const shareControl = shareButton({path:"C:\\Sync\\big.iso", cloud:true, peer_shareable:true});
    const shareActions = [...shareControl.querySelectorAll(".pop button")];
    check("a synced local file offers both OneDrive links and a file transfer",
      shareActions.map(b => b.textContent).join(",") === "Copy OneDrive view link,Copy OneDrive edit link,Send a file", "");
    const cloudFolder = shareButton({path:"C:\\Sync\\Folder", cloud:true, folder:true});
    check("a synced folder offers both OneDrive links", cloudFolder.querySelectorAll(".pop button").length === 2, "");
    const localFile = shareButton({path:"C:\\Sync\\Local.txt", peer_shareable:true});
    check("a local-only file offers the file transfer", localFile.querySelector(".pop").textContent === "Send a file", "");
    shareActions[0].click(); await sleep(20);
    check("the OneDrive view link still uses the cloud sharing action",
      HOST_CALLS.some(m => m.op === "item_share" && m.args.path.endsWith("big.iso") && !m.args.edit), "");
    [...shareControl.querySelectorAll(".pop button")].find(b => b.textContent === "Send a file").click();
    check("the file Share button opens a recipient dialog", document.querySelector("#dlg-peer-send").open
      && document.querySelector("#peer-send-file").textContent === "big.iso", "");
    document.querySelector("#peer-send-cancel").click();
    startAt("peersend", "C:\\Sync\\from-explorer.txt"); await sleep(25);
    check("Explorer opens the same send dialog", document.querySelector("#dlg-peer-send").open
      && document.querySelector("#peer-send-file").textContent === "from-explorer.txt", "");
    const linuxAndMac = document.querySelector("#peer-companion-downloads");
    linuxAndMac.closest("details").querySelector("summary").click();
    linuxAndMac.click(); await sleep(20);
    check("the receiver section opens the Linux and Mac download page", HOST_CALLS.some(m => m.op === "peer_receiver_downloads"), "");
    document.querySelector("#peer-recipient").value = "fixture-recipient";
    document.querySelector("#peer-send-form").requestSubmit(); await sleep(30);
    check("the send dialog submits the selected file and code", HOST_CALLS.some(m => m.op === "peer_send"
      && m.args.paths.length === 1 && m.args.paths[0].endsWith("from-explorer.txt") && m.args.recipient === "fixture-recipient"), "");
    const filesToSend = ["C:\\Sync\\first.txt", "C:\\Sync\\second.txt"];
    HOST_ANSWERS.peer_pick_files = filesToSend;
    document.querySelector("#peer-send-choose").click(); await sleep(30);
    check("multi-select previews the files in one ZIP", document.querySelector("#peer-send-file").textContent === "2 files in one ZIP"
      && [...document.querySelectorAll("#peer-send-files li")].map(li => li.textContent).join(",") === "first.txt,second.txt", "");
    document.querySelector("#peer-recipient").value = "fixture-bundle-recipient";
    document.querySelector("#peer-send-form").requestSubmit(); await sleep(30);
    check("the bundle uses one send request", HOST_CALLS.filter(m => m.op === "peer_send" && m.args.recipient === "fixture-bundle-recipient"
      && m.args.paths.join() === filesToSend.join()).length === 1, "");
    show("files"); document.querySelector("#add-menu").showPopover();
    document.querySelector("#add-peer-receive").click(); await sleep(30);
    check("Files Add opens and focuses the receive controls", document.querySelector("#shared").classList.contains("on")
      && document.querySelector('#sg-tabs [data-tab="transfer"]').getAttribute("aria-pressed") === "true"
      && document.activeElement.id === "peer-recv-prepare", document.activeElement.id);
    check("the first receive step shows one action and hides the download form",
      document.querySelector("#peer-recv-prepare").textContent === "Get my code"
      && document.querySelector("#peer-recv-form").hidden, "");
    const readyReceive = {phase:"ready", code:"fixture-receive-code", running:false};
    HOST_ANSWERS.peer_state.receive = readyReceive;
    peerUpdate("receive", readyReceive);
    document.querySelector("#peer-recv-prepare").click();
    check("the receive code unlocks a clearly labelled download form",
      document.querySelector("#peer-recv-value").value === "fixture-receive-code"
      && !document.querySelector("#peer-recv-form").hidden && !document.querySelector("#peer-recv-network").open, "");
    const receiveNetwork = document.querySelector("#peer-recv-network");
    receiveNetwork.open = true;
    await sleep(20);
    const connectionLabel = receiveNetwork.querySelector("label").getBoundingClientRect();
    const connectionHelp = receiveNetwork.querySelector(".note").getBoundingClientRect();
    check("connection help has its own line and spacing", connectionHelp.top - connectionLabel.bottom >= 4, "");
    document.querySelector("#peer-ticket").dispatchEvent(new KeyboardEvent("keydown", {key:"Escape", bubbles:true}));
    check("Escape collapses an unused receive form and returns focus", document.querySelector("#peer-recv-form").hidden
      && document.activeElement.id === "peer-recv-prepare" && !receiveNetwork.open, "");
    document.querySelector("#peer-recv-prepare").click();
    document.querySelector('#sg-tabs [data-tab="by"]').click();
    document.querySelector('#sg-tabs [data-tab="transfer"]').click(); await sleep(25);
    check("leaving and returning to File transfers leaves an unused receive form collapsed", document.querySelector("#peer-recv-form").hidden, "");
    document.querySelector("#peer-recv-prepare").click();
    show("files"); show("shared"); await sleep(25);
    check("leaving Sharing collapses the form and preserves the receive code", document.querySelector("#peer-recv-form").hidden
      && PEER.receive.code === "fixture-receive-code", "");
    document.querySelector("#peer-recv-prepare").click();
    document.querySelector("#peer-recv-copy").click(); await sleep(20);
    check("copying the receive code moves focus to the download code", document.activeElement.id === "peer-ticket", document.activeElement.id);
    const destination = document.querySelector("#peer-recv-destination");
    check("the receive form names the default folder", destination.textContent === "OneUpDrive receive folder", destination.textContent);
    HOST_ANSWERS.peer_pick_folder = "D:\\Incoming files";
    document.querySelector("#peer-recv-browse").click(); await sleep(20);
    check("the selected folder is shown before download", destination.textContent === "D:\\Incoming files", destination.textContent);
    HOST_ANSWERS.peer_pick_folder = null;
    document.querySelector("#peer-recv-browse").click(); await sleep(20);
    check("cancelling the folder picker keeps the selection", destination.textContent === "D:\\Incoming files", destination.textContent);
    document.querySelector("#peer-ticket").value = "fixture-download-code";
    document.querySelector("#peer-recv-start").click(); await sleep(20);
    check("the download form submits the pasted code with automatic connection options", HOST_CALLS.some(m => m.op === "peer_receive"
      && m.args.ticket === "fixture-download-code" && m.args.destination === "D:\\Incoming files" && !m.args.direct), "");
    peerUpdate("receive", {phase:"receiving", running:true, bytes:512, total:1024, connections:1, route:"relay"});
    check("download shows progress and Pause with the network route in the details", document.querySelector("#peer-recv-bar").position === 0.5
      && document.querySelector("#peer-recv-route").textContent.includes("Via relay")
      && !document.querySelector("#peer-recv-details").open && !document.querySelector("#peer-recv-pause").hidden, "");
    document.querySelector("#peer-recv-pause").click(); await sleep(20);
    check("Pause addresses the incoming connection", HOST_CALLS.some(m => m.op === "peer_stop" && m.args.side === "receive"), "");
    peerUpdate("receive", {phase:"paused", code:"fixture-receive-code", has_ticket:true, running:false, bytes:512, total:1024});
    document.querySelector("#peer-recv-start").dispatchEvent(new KeyboardEvent("keydown", {key:"Escape", bubbles:true}));
    check("a paused download can resume without pasting the code again", document.querySelector("#peer-recv-input").hidden
      && !document.querySelector("#peer-recv-start").hidden && document.querySelector("#peer-recv-start").textContent === "Resume download", "");
    peerUpdate("receive", {phase:"complete", code:"fixture-receive-code", saved:"C:\\Inbox\\fixture.txt"});
    check("a completed transfer offers the saved file and a new receive flow", !document.querySelector("#peer-recv-folder").hidden
      && document.querySelector("#peer-recv-prepare").textContent === "Receive another file", "");
    peerUpdate("send", {phase:"offered", name:"fixture.txt", ticket:"fixture-download-code", running:true});
    check("a ready send points to the download code and end-sharing controls", !document.querySelector("#peer-send-ready").hidden
      && !document.querySelector("#peer-send-copy").hidden && !document.querySelector("#peer-send-stop").hidden
      && document.querySelector("#peer-send-choose").hidden, "");
    peerUpdate("send", {...PEER.send, connections:1, route:"direct", network_bytes:1024});
    check("an open transfer shows the recipient and sent bytes above connection details",
      document.querySelector("#peer-send-state").textContent.includes("Recipient connected")
      && !document.querySelector("#peer-send-bytes").hidden && !document.querySelector("#peer-send-details").open, "");
    peerUpdate("send", {});
    PEER.destination = null;
    peerUpdate("receive", {phase:"paused", code:"fixture-receive-code", has_ticket:true, destination:"D:\\Previous folder"});
    check("an interrupted session shows its saved destination", destination.textContent === "D:\\Previous folder", destination.textContent);
    HOST_ANSWERS.peer_state.receive = {};
    peerUpdate("receive", {});
    show("files");
    // Vault credentials use masked fields, clear on close, and never send a cancelled action.
    const focusBack = document.createElement("button"); document.body.append(focusBack); focusBack.focus();
    const secretDialog = document.querySelector("#dlg-secret"), secretInput = document.querySelector("#secret-password");
    const secretConfirm = document.querySelector("#secret-confirm"), secretForm = secretDialog.querySelector("form");
    const secretSubmit = document.querySelector("#secret-go");
    const enterSecret = (input, value) => { input.value = value; input.dispatchEvent(new Event("input", {bubbles:true})); };
    const vaultBefore = HOST_CALLS.filter(m=>m.op.startsWith("vault_")).length;
    const cancelledUnlock = unlockVault({name:"Test vault"});
    check("vault unlock uses a focused masked field without a save-password option", secretDialog.open && secretInput.type === "password"
      && document.activeElement === secretInput && !document.querySelector("#secret-remember"), secretDialog.open);
    check("Enter submits the vault action rather than Cancel", secretForm.querySelector(":default") === secretSubmit, "");
    enterSecret(secretInput, "test-only-secret"); secretDialog.requestClose(); await sleep(50); await cancelledUnlock;
    check("Esc cancels vault unlock, clears credentials and restores focus", !secretInput.value && document.activeElement === focusBack
      && HOST_CALLS.filter(m=>m.op.startsWith("vault_")).length === vaultBefore, "");
    const confirmation = vaultSecret("Test confirmation", {confirmation:true});
    enterSecret(secretInput, "short"); enterSecret(secretConfirm, "short"); secretForm.requestSubmit(secretSubmit);
    check("short new passwords stay in the dialog", secretDialog.open && !secretInput.checkValidity(), secretDialog.open);
    enterSecret(secretInput, "new-test-password"); enterSecret(secretConfirm, "different-password"); secretForm.requestSubmit(secretSubmit);
    check("new passwords must match and both fields are masked", secretDialog.open && !secretConfirm.checkValidity() && secretConfirm.type === "password", secretDialog.open);
    enterSecret(secretConfirm, "new-test-password"); secretForm.requestSubmit(secretSubmit); await sleep(50);
    const confirmedSecret = await confirmation;
    check("confirmed passwords return once and both controls clear", confirmedSecret?.password === "new-test-password" && !secretInput.value && !secretConfirm.value, "");
    const allowHello = vaultSecret("Test Hello", {allowEmpty:true}); secretForm.requestSubmit(secretSubmit); await sleep(50);
    check("Windows Hello can still use an empty password", (await allowHello)?.password === "", "");
    const vaultControls = vaultSection({name:"Test vault", remembered:false, hello:false, running:false});
    document.body.append(vaultControls);
    const passwordButton = [...vaultControls.querySelectorAll("button")].find(b=>b.textContent.startsWith("Change password"));
    HOST_ANSWERS.vault_password = null;
    passwordButton.click(); await sleep(30);
    enterSecret(secretInput, "oud1-test-recovery-key"); secretForm.requestSubmit(secretSubmit); await sleep(30);
    enterSecret(secretInput, "new-test-password"); enterSecret(secretConfirm, "new-test-password"); secretForm.requestSubmit(secretSubmit); await sleep(50);
    const passwordChange = HOST_CALLS.filter(m=>m.op === "vault_password").pop();
    check("password change preserves recovery-key routing and sends only after confirmation", passwordChange?.args.recovery === "oud1-test-recovery-key"
      && passwordChange.args.password === "" && passwordChange.args.new === "new-test-password", "");
    passwordButton.click(); await sleep(30); secretDialog.querySelector("button[value=cancel]").click(); await sleep(30);
    check("Cancel ignores validation and sends no password change", !secretDialog.open && HOST_CALLS.filter(m=>m.op === "vault_password").length === 1, "");
    HOST_ANSWERS.vault_unlock = null;
    const acceptedUnlock = unlockVault({name:"Test vault"});
    enterSecret(secretInput, "test-only-secret");
    secretForm.requestSubmit(secretSubmit); await sleep(50); await acceptedUnlock; await sleep(30);
    const unlockCall = HOST_CALLS.filter(m=>m.op === "vault_unlock").pop();
    check("unlock sends no persistent-save request and clears its field", unlockCall && !Object.hasOwn(unlockCall.args, "remember")
      && unlockCall.args.password === "test-only-secret" && !secretInput.value, "");
    const legacyUnlock = unlockVault({name:"Test vault", remembered:true});
    check("an old remember preference never skips password entry", secretDialog.open && !secretInput.value, secretDialog.open);
    secretDialog.requestClose(); await sleep(30); await legacyUnlock;
    await unlockVault({name:"Test vault", hello:true});
    check("Windows Hello unlock bypasses password entry", !secretDialog.open && HOST_CALLS.filter(m=>m.op === "vault_unlock").pop()?.args.hello === true, "");
    vaultControls.remove(); focusBack.remove();
    for (const [id, prefix] of [["dlg-vault-new", "vc"], ["dlg-vault-add", "va"]]) {
      const d = document.getElementById(id), pw = document.getElementById(prefix + "-pw");
      const remote = document.getElementById(prefix + "-remote"), local = document.getElementById(prefix + "-local");
      const edit = (input, value) => { enterSecret(input, value); input.dispatchEvent(new Event("change", {bubbles:true})); };
      const defaultAnswer = HOST_ANSWERS.vault_default_folder;
      const mutationCount = () => HOST_CALLS.filter(m=>m.op === "vault_create" || m.op === "vault_add").length;
      const before = mutationCount();
      remote.value = "/Private"; enterSecret(local, "");
      document.querySelector(`#add-menu [data-dlg="${id}"]`).click(); await sleep(50);
      check(prefix + " prioritizes location and password, then shows an automatic local folder", remote.labels[0].textContent === "Vault location (on OneDrive)"
        && (remote.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING)
        && (document.getElementById(prefix + "-full").compareDocumentPosition(local) & Node.DOCUMENT_POSITION_FOLLOWING)
        && local.value === "C:\\Users\\Test\\Private Vault" && document.activeElement === remote, local.value);
      check(prefix + " distinguishes the cloud and local Browse buttons", document.getElementById(prefix + "-cloud").getAttribute("aria-label") === "Browse OneDrive folders"
        && document.getElementById(prefix + "-browse").getAttribute("aria-label") === "Browse folders on this PC", "");
      check(prefix + " keeps the checkbox small and accurately qualifies clearing downloads", document.getElementById(prefix + "-full").labels[0].textContent === "Always keep vault files on this PC (Cloud backup remains encrypted)"
        && d.textContent.includes("Unless you always keep files here") && !d.textContent.includes("Experimental:"), "");
      check(prefix + " dialog and fields fit the desktop viewport", d.getBoundingClientRect().height <= innerHeight
        && d.scrollWidth <= d.clientWidth + 1 && [...d.querySelectorAll("input,button")].every(el=>el.getBoundingClientRect().right <= d.getBoundingClientRect().right), d.getBoundingClientRect().height);
      d.style.width = "360px";
      check(prefix + " narrow dialog wraps copy and keeps both Browse controls inside", d.scrollWidth <= d.clientWidth + 1
        && [...d.querySelectorAll("input,button")].every(el=>el.getBoundingClientRect().right <= d.getBoundingClientRect().right), d.scrollWidth);
      d.style.width = "";
      check(prefix + " has no persistent password option", !document.getElementById(prefix + "-remember"), "");
      edit(remote, "/Taxes"); await sleep(50);
      check(prefix + " names the suggested local folder after the selected vault", local.value === "C:\\Users\\Test\\Taxes Vault", local.value);
      const cancelledSuggestions = [];
      HOST_ANSWERS.vault_default_folder = () => new Promise(resolve=>cancelledSuggestions.push(resolve));
      edit(remote, "/Native cancel"); await sleep(20);
      HOST_ANSWERS.pick_folder = null;
      document.getElementById(prefix + "-browse").click(); await sleep(30);
      cancelledSuggestions[1]("C:\\Users\\Test\\Native cancel Vault");
      cancelledSuggestions[0]("C:\\Users\\Test\\Stale cancel Vault"); await sleep(30);
      check(prefix + " cancelling native Browse resumes a pending automatic suggestion", local.value.endsWith("Native cancel Vault")
        && !document.getElementById(prefix + "-local-help").textContent.includes("Selecting"), local.value);
      const delayedDefaults = [];
      HOST_ANSWERS.vault_default_folder = () => new Promise(resolve=>delayedDefaults.push(resolve));
      edit(remote, "/Older"); await sleep(20); edit(remote, "/Newer"); await sleep(20);
      delayedDefaults[1]("C:\\Users\\Test\\Newer Vault"); await sleep(20);
      delayedDefaults[0]("C:\\Users\\Test\\Older Vault"); await sleep(30);
      check(prefix + " ignores an older suggestion after the OneDrive location changes", local.value.endsWith("Newer Vault"), local.value);
      edit(remote, "/Pending"); await sleep(20);
      enterSecret(local, "D:\\My vault"); delayedDefaults[2]("C:\\Users\\Test\\Pending Vault"); await sleep(30);
      edit(remote, "/Another"); await sleep(30);
      check(prefix + " preserves a typed local override through pending replies and later cloud changes", local.value === "D:\\My vault" && delayedDefaults.length === 3, local.value);
      HOST_ANSWERS.pick_folder = null;
      document.getElementById(prefix + "-browse").focus(); document.getElementById(prefix + "-browse").click(); await sleep(30);
      check(prefix + " cancelling local Browse preserves the path and focus", local.value === "D:\\My vault" && document.activeElement.id === prefix + "-browse", local.value);
      HOST_ANSWERS.pick_folder = "D:\\Chosen vault";
      document.getElementById(prefix + "-browse").click(); await sleep(30);
      edit(remote, "/Elsewhere"); await sleep(30);
      check(prefix + " preserves the native folder choice as an override", local.value === "D:\\Chosen vault" && delayedDefaults.length === 3, local.value);
      HOST_ANSWERS.vault_default_folder = new Error("folder check unavailable");
      edit(local, ""); await sleep(30);
      check(prefix + " failed suggestions leave a required empty field and a Browse recovery", !local.value && !local.checkValidity()
        && document.getElementById(prefix + "-local-help").textContent.includes("folder check unavailable"), local.value);
      HOST_ANSWERS.vault_default_folder = defaultAnswer;
      // Browsing beyond the first page and into a folder never creates anything.
      const cloudAnswer = HOST_ANSWERS.cloud_folders;
      HOST_ANSWERS.cloud_folders = a => a.parent === "outside" ? {parent:"outside",folders:[],next:null}
        : a.next ? {parent:"drive",folders:[{id:"outside",name:"Outside main"}],next:null}
        : {parent:"drive",folders:[{id:"private",name:"Private"}],next:"page-2"};
      pw.value = "unsaved-test-password";
      document.getElementById(prefix + "-cloud").focus();
      document.getElementById(prefix + "-cloud").click(); await sleep(40);
      const cloudDialog = document.querySelector("#dlg-cloud-folder");
      check(prefix + " cloud chooser loads a bounded first page", cloudDialog.open && document.querySelectorAll("#cloud-folder-list button").length === 1
        && !document.querySelector("#cloud-folder-more").hidden && document.querySelector("#cloud-folder-select").disabled, "");
      document.querySelector("#cloud-folder-more").click(); await sleep(30);
      check(prefix + " cloud paging retains one page and offers a return to the first", document.querySelectorAll("#cloud-folder-list button").length === 1
        && !document.querySelector("#cloud-folder-first").hidden, "");
      [...document.querySelectorAll("#cloud-folder-list button")].find(b=>b.textContent === "Outside main").click(); await sleep(30);
      check(prefix + " cloud chooser shows empty folders without losing selection", document.querySelector("#cloud-folder-status").textContent === "No folders."
        && !document.querySelector("#cloud-folder-select").disabled && document.querySelector("#cloud-folder-path").textContent === "/Outside main", "");
      if (prefix === "vc") edit(document.querySelector("#cloud-folder-new"), "New vault");
      check(prefix + " cloud chooser fits and only creation offers a new child", cloudDialog.scrollWidth <= cloudDialog.clientWidth + 1
        && cloudDialog.getBoundingClientRect().height <= innerHeight && document.querySelector("#cloud-folder-new-field").hidden === (prefix === "va"), "");
      cloudDialog.style.width = "360px";
      check(prefix + " narrow cloud chooser keeps its controls inside", cloudDialog.scrollWidth <= cloudDialog.clientWidth + 1, cloudDialog.scrollWidth);
      cloudDialog.style.width = "";
      document.querySelector("#cloud-folder-select").click(); await sleep(50);
      const selectedPath = prefix === "vc" ? "/Outside main/New vault" : "/Outside main";
      check(prefix + " cloud selection updates location and the automatic folder without mutation", remote.value === selectedPath && local.value.endsWith((prefix === "vc" ? "New vault" : "Outside main") + " Vault")
        && mutationCount() === before && pw.value === "unsaved-test-password", remote.value + ": " + local.value);
      HOST_ANSWERS.cloud_folders = new Error("OneDrive offline");
      document.getElementById(prefix + "-cloud").focus();
      document.getElementById(prefix + "-cloud").click(); await sleep(30);
      check(prefix + " cloud listing failures offer Retry", !document.querySelector("#cloud-folder-retry").hidden
        && document.querySelector("#cloud-folder-status").textContent === "OneDrive offline", "");
      HOST_ANSWERS.cloud_folders = cloudAnswer;
      document.querySelector("#cloud-folder-retry").click(); await sleep(30);
      check(prefix + " Retry restores folder navigation", document.querySelectorAll("#cloud-folder-list button").length === 1 && document.querySelector("#cloud-folder-retry").hidden, "");
      if (prefix === "vc") {
        edit(document.querySelector("#cloud-folder-new"), "bad/name");
        document.querySelector("#cloud-folder-select").click(); await sleep(20);
        check("new cloud folder names refuse slashes without closing the chooser", cloudDialog.open && !document.querySelector("#cloud-folder-new").checkValidity(), "");
        document.querySelector("#cloud-folder-cancel").click();
      } else cloudDialog.requestClose();
      await sleep(30);
      check(prefix + " cancelling cloud Browse preserves location, password and focus", remote.value === selectedPath && pw.value === "unsaved-test-password"
        && document.activeElement.id === prefix + "-cloud", document.activeElement.id);
      let oldCloud;
      HOST_ANSWERS.cloud_folders = () => new Promise(resolve=>oldCloud = resolve);
      document.getElementById(prefix + "-cloud").click(); await sleep(20);
      cloudDialog.requestClose(); await sleep(20);
      HOST_ANSWERS.cloud_folders = cloudAnswer;
      document.getElementById(prefix + "-cloud").click(); await sleep(30);
      oldCloud({parent:"old-drive",folders:[{id:"stale",name:"Stale folder"}],next:null}); await sleep(30);
      check(prefix + " a cancelled cloud listing cannot replace a reopened chooser", !document.querySelector("#cloud-folder-list").textContent.includes("Stale folder"), document.querySelector("#cloud-folder-list").textContent);
      cloudDialog.requestClose(); await sleep(20);
      HOST_ANSWERS.vault_default_folder = () => new Promise(resolve=>delayedDefaults.push(resolve));
      edit(remote, "/Closed"); await sleep(20);
      check(prefix + " Enter submits the vault action", d.querySelector(":default") === document.getElementById(prefix + "-add"), "");
      document.getElementById(prefix + "-cancel").click(); await sleep(30);
      check(prefix + " Cancel clears its password without validation", !d.open && !pw.value, pw.value);
      HOST_ANSWERS.vault_default_folder = defaultAnswer;
      remote.value = "/Reopened";
      document.querySelector(`#add-menu [data-dlg="${id}"]`).click(); await sleep(40);
      delayedDefaults[3]("C:\\Users\\Test\\Closed Vault"); await sleep(30);
      check(prefix + " a closed dialog's suggestion cannot replace a reopened form", local.value.endsWith("Reopened Vault"), local.value);
      const operation = prefix === "vc" ? "vault_create" : "vault_add", savedAnswer = HOST_ANSWERS[operation];
      HOST_ANSWERS[operation] = new Error("test vault unavailable");
      pw.value = "test-only-password";
      if (prefix === "vc") document.querySelector("#vc-pw2").value = "test-only-password";
      document.getElementById(prefix + "-add").click(); await sleep(50);
      check(prefix + " failed submission keeps the form usable and preserves the chosen paths", d.open && !document.getElementById(prefix + "-add").disabled
        && !document.getElementById(prefix + "-busy").textContent && local.value.endsWith("Reopened Vault") && pw.value === "test-only-password"
        && document.querySelector("#toast").textContent === "test vault unavailable", "");
      HOST_ANSWERS[operation] = savedAnswer;
      document.getElementById(prefix + "-cancel").click(); await sleep(30);
    }
    showRecovery("old-test-key");
    document.querySelector("#dlg-recovery").close();
    showRecovery("current-test-key");
    document.querySelector("#dlg-recovery").dispatchEvent(new Event("close"));
    await sleep(100);
    check("a delayed close event cannot clear a newly shown recovery key", document.querySelector("#recovery-text").textContent === "current-test-key",
      document.querySelector("#recovery-text").textContent);
    document.querySelector("#recovery-done").click();
    check("saving the recovery key clears it immediately", !document.querySelector("#dlg-recovery").open
      && !document.querySelector("#recovery-text").textContent, document.querySelector("#recovery-text").textContent);
    // A successful pairing must be visible before unrelated settings finish loading.
    const savedVaultSnapshot = HOST_ANSWERS.snapshot, savedRoots = HOST_ANSWERS.roots;
    for (const [op, prefix, dialogId, name, startError] of [
      ["vault_create", "vc", "dlg-vault-new", "New vault", "test agent unavailable"],
      ["vault_add", "va", "dlg-vault-add", "Existing vault", "test agent unavailable"],
      ["vault_create", "vc", "dlg-vault-new", "Running new vault", null],
      ["vault_add", "va", "dlg-vault-add", "Running existing vault", null]
    ]) {
      const previousRootReplies = [];
      HOST_ANSWERS.roots = () => new Promise(resolve => previousRootReplies.push(resolve));
      const previousRefresh = openFiles();
      await sleep(30);
      HOST_ANSWERS.roots = savedRoots;
      const settingsReplies = [];
      HOST_ANSWERS.snapshot = a => a?.root ? savedVaultSnapshot(a) : new Promise(resolve => settingsReplies.push(resolve));
      HOST_ANSWERS[op] = () => {
        HOST_ANSWERS.roots = [...savedRoots, {id:"vault:" + name, kind:"vault", name,
          local:"C:\\Vaults\\" + name, remote:"/" + name, on_demand:true, running:!startError}];
        return {name, recovery:"OUD1-test-recovery", start_error:startError};
      };
      const dialog = document.getElementById(dialogId);
      document.getElementById(prefix + "-remote").value = "/" + name;
      enterSecret(document.getElementById(prefix + "-local"), "C:\\Vaults\\" + name);
      document.getElementById(prefix + "-pw").value = "test-only-password";
      if (prefix === "vc") document.querySelector("#vc-pw2").value = "test-only-password";
      dialog.showModal();
      document.getElementById(prefix + "-add").click();
      await sleep(300);
      const registration = HOST_CALLS.filter(m => m.op === op).pop();
      check(op + " never requests persistent password storage", registration && !Object.hasOwn(registration.args, "remember"), "");
      const selected = document.querySelector("#roots [aria-selected=true]");
      check(op + " immediately lists and selects the registered vault", selected?.textContent.includes(name)
        && selected.textContent.includes("locked") === !!startError, selected?.textContent);
      check(op + " reports whether syncing started", document.querySelector("#toast").textContent.includes(startError || "and syncing")
        && !dialog.open && !document.getElementById(prefix + "-add").disabled, document.getElementById(prefix + "-busy").textContent);
      check(op + " clears its password after registration", !document.getElementById(prefix + "-pw").value
        && (prefix !== "vc" || !document.querySelector("#vc-pw2").value), "");
      check(op + " resets the local override for the next vault", !document.getElementById(prefix + "-local").value
        && !vaultForms.get(prefix).custom, document.getElementById(prefix + "-local").value);
      if (prefix === "vc") {
        check("creation shows the recovery key without waiting for settings", document.querySelector("#dlg-recovery").open
          && document.querySelector("#recovery-text").textContent === "OUD1-test-recovery", document.querySelector("#recovery-text").textContent);
        check("startup errors are visible alongside the recovery key", document.querySelector("#recovery-error").hidden === !startError
          && (!startError || document.querySelector("#recovery-error").textContent.includes(startError)), document.querySelector("#recovery-error").textContent);
      }
      HOST_ANSWERS.snapshot = savedVaultSnapshot;
      for (const resolve of settingsReplies) resolve(savedVaultSnapshot({}));
      await sleep(100);
      for (const resolve of previousRootReplies) resolve(savedRoots);
      await previousRefresh;
      check(op + " keeps its tab when an older list reply arrives", document.querySelector("#roots [aria-selected=true]")?.textContent.includes(name),
        document.querySelector("#roots").textContent);
      if (document.querySelector("#dlg-recovery").open) document.querySelector("#dlg-recovery").close();
    }
    HOST_ANSWERS.roots = savedRoots;

    // A message over a modal dialog: in the dialog (the page beneath is
    // inert and under the backdrop), on top, and back on the page after.
    const toastEl = document.querySelector("#toast");
    const onTop = el => { el.style.pointerEvents = "auto"; const r = el.getBoundingClientRect();
      const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2); el.style.pointerEvents = "";
      el._hit = hit ? hit.tagName + "#" + hit.id : "none"; return !!hit && el.contains(hit); };
    const newVault = document.querySelector("#dlg-vault-new");
    const toastSeen = () => JSON.stringify({parent: toastEl.parentNode.id, text: toastEl.textContent,
      viewport: [innerWidth, innerHeight], toast: toastEl.getBoundingClientRect(), dialog: newVault.getBoundingClientRect(), hit: toastEl._hit});
    for (const [id, v] of [["vc-remote", "/Private"], ["vc-local", "C:\Vaults\P"], ["vc-pw", "test-only-one"], ["vc-pw2", "test-only-two"]]) document.getElementById(id).value = v;
    newVault.showModal();
    document.querySelector("#vc-add").click(); await sleep(150);
    check("an error in a dialog shows in the dialog, on top", newVault.open && toastEl.parentNode === newVault && toastEl.classList.contains("error")
      && toastEl.textContent === "The passwords don't match" && onTop(toastEl), toastSeen());
    check("the message in a dialog is a status for screen readers", toastEl.getAttribute("role") === "status", toastEl.getAttribute("role"));
    newVault.style.maxHeight = "260px";
    await sleep(50);
    check("an error stays visible when its dialog scrolls", onTop(toastEl), toastSeen());
    newVault.scrollTop = newVault.scrollHeight;
    await sleep(50);
    check("scrolling a dialog keeps its message visible", onTop(toastEl), toastSeen());
    newVault.style.maxHeight = "";
    document.querySelector("#vc-cancel").click(); await sleep(150);
    check("closing the dialog gives the message back to the page, still shown", !newVault.open && toastEl.parentNode === document.body
      && toastEl.classList.contains("show") && toastEl.textContent === "The passwords don't match", toastEl.parentNode.tagName + ": " + toastEl.textContent);
    toast("Saved"); await sleep(50);
    newVault.showModal(); await sleep(150);
    check("a dialog opening over a message takes it along", toastEl.parentNode === newVault && toastEl.textContent === "Saved" && onTop(toastEl), toastEl.parentNode.tagName);
    toast("Closing now"); newVault.close(); await sleep(150);
    check("a message given as its dialog closes isn't lost", toastEl.parentNode === document.body && toastEl.textContent === "Closing now", toastEl.textContent);
    toast("On the page"); await sleep(50);
    check("with no dialog open the message stays on the page", toastEl.parentNode === document.body && toastEl.textContent === "On the page", toastEl.parentNode.tagName);
    const busy = [...document.querySelectorAll('[id$="-busy"]')];
    check("every busy line is a status", busy.length >= 11 && busy.every(b => b.getAttribute("role") === "status"),
      busy.filter(b => b.getAttribute("role") !== "status").map(b => b.id));
  } catch (e) {
    check("the driver ran to the end", false, e.message + " " + e.stack);
  }
  check("done", true, "");
})();
</script>
"##;

/// Edge and the temp folder it runs in: on drop (a failed check included)
/// Edge is killed if it still runs and waited for, and the folder removed.
struct Run {
    child: Option<Child>,
    dir: PathBuf,
}

impl Run {
    /// Waits for Edge to end by itself, at most `limit`; whether it did.
    fn wait(&mut self, limit: Duration) -> bool {
        let Some(child) = self.child.as_mut() else { return true };
        let started = Instant::now();
        while started.elapsed() < limit {
            if child.try_wait().ok().flatten().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        false
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }

    /// Ends Edge and removes the folder, saying if it couldn't.
    fn finish(mut self) -> std::io::Result<()> {
        self.stop();
        remove_dir(&self.dir)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.stop();
        let _ = remove_dir(&self.dir);
    }
}

/// Removes a folder, trying again for a few seconds: Edge's helper
/// processes let go of its profile shortly after Edge itself ends.
fn remove_dir(dir: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if tries >= 40 => return Err(e),
            Err(_) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(()) => return Ok(()),
        }
    }
}

fn edge() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ONEUP_EDGE") {
        return Some(PathBuf::from(p));
    }
    let mut places = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            places.push(PathBuf::from(base).join(r"Microsoft\Edge\Application\msedge.exe"));
        }
    }
    places.into_iter().find(|p| p.exists())
}

#[test]
fn the_window_works_from_the_keyboard() {
    let Some(edge) = edge() else {
        eprintln!("Microsoft Edge isn't installed (or set ONEUP_EDGE): the keyboard test is skipped");
        return;
    };
    let dir = std::env::temp_dir().join(format!("oneup-keyboard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp folder");
    let mut run = Run { child: None, dir: dir.clone() };
    let page = PAGE
        .replace("{{START_PAGE}}", "")
        .replace("\"{{START_ITEM}}\"", "\"\"")
        .replacen("<script>\n        \"use strict\";", &format!("{HOST}<script>\n        \"use strict\";"), 1)
        .replacen("</body>", &format!("{DRIVER}</body>"), 1);
    assert!(page.contains("HOST_ANSWERS") && page.contains("id = \"result\""), "the page's script start or end moved");
    let file = dir.join("page.html");
    std::fs::write(&file, page).expect("the page");
    let url = format!("file:///{}", file.display().to_string().replace('\\', "/"));
    // Into a file: Edge writes nothing to a pipe.
    let dump = dir.join("dom.html");
    run.child = Some(
        Command::new(&edge)
            .args([
                "--headless=new",
                "--disable-gpu",
                "--no-first-run",
                "--no-default-browser-check",
                "--window-size=800,600",
                "--force-device-scale-factor=1",
            ])
            .arg(format!("--user-data-dir={}", dir.join("profile").display()))
            .args(["--virtual-time-budget=60000", "--dump-dom", &url])
            .stdout(Stdio::from(std::fs::File::create(&dump).expect("the output file")))
            .stderr(Stdio::null())
            .spawn()
            .expect("starting Edge"),
    );
    assert!(run.wait(Duration::from_secs(120)), "Edge didn't finish in 120 s");
    let dom = std::fs::read_to_string(&dump).unwrap_or_default();
    run.finish().unwrap_or_else(|e| panic!("removing {}: {e}", dir.display()));
    // Edge that can't run here (a sandbox that stops its helper processes)
    // prints nothing at all; CI sets ONEUP_REQUIRE_EDGE so it can't pass so.
    if dom.is_empty() {
        let say = "Edge printed nothing (it can't run headless here): the keyboard test is skipped";
        assert!(std::env::var_os("ONEUP_REQUIRE_EDGE").is_none(), "{say}, but ONEUP_REQUIRE_EDGE is set");
        eprintln!("{say}");
        return;
    }
    let json = dom
        .split("<pre id=\"result\" hidden=\"\">")
        .nth(1)
        .and_then(|r| r.split("</pre>").next())
        .unwrap_or_else(|| panic!("no result from the page; Edge printed {} bytes", dom.len()));
    let json = json.replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    let checks: Vec<(String, bool, String)> = serde_json::from_str(&json).expect("the checks");
    for (name, _, seen) in
        checks.iter().filter(|(name, _, _)| name.contains("dialog shows") || name.contains("dialog scrolls"))
    {
        eprintln!("{name}: {seen}");
    }
    let failed: Vec<String> =
        checks.iter().filter(|(_, ok, _)| !ok).map(|(name, _, seen)| format!("{name} (saw: {seen})")).collect();
    assert!(checks.iter().any(|(n, ..)| n == "done"), "the checks didn't finish: {checks:?}");
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert!(checks.len() > 25, "only {} checks ran", checks.len());
}
