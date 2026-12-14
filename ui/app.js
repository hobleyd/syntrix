"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const dialog = window.__TAURI__.dialog;

const MAX_RAW_LINES = 5000;
const MAX_ROWS = 400; // rows rendered per list; filters and search reach the rest

const S = {
  snap: null,           // state snapshot from the backend
  history: [],          // all runs (without per-item changes), newest first
  view: { kind: "detail", id: null },
  runs: new Map(),      // profile id -> live or just-finished run started from this window
  reviews: new Map()    // profile id -> preview awaiting the user's choices
};

const $ = (sel, root = document) => root.querySelector(sel);
const esc = (v) =>
  String(v ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const pad = (n) => String(n).padStart(2, "0");

const POLICIES = {
  skip: { t: "Leave conflicts alone", d: "Files changed on both sides are skipped and reported. Safest." },
  newer: { t: "Newest copy wins", d: "When both sides changed, keep the most recently modified file." },
  root1: { t: "First folder wins", d: "When both sides changed, the first folder's copy overwrites." },
  root2: { t: "Second folder wins", d: "When both sides changed, the second folder's copy overwrites." }
};
const STATUS = {
  success: "Synced",
  skipped: "Conflicts left",
  partial: "Some failures",
  failed: "Failed",
  cancelled: "Cancelled"
};
const TRIGGER = { manual: "Sync now", scheduled: "Scheduled", reviewed: "Reviewed" };
const OUTCOME = {
  pending: "Waiting",
  running: "Syncing",
  done: "Done",
  conflict: "Conflict",
  skipped: "Skipped",
  failed: "Failed"
};
const PHASES = [
  ["scanning", "Scanning folders"],
  ["reconciling", "Comparing"],
  ["propagating", "Copying"],
  ["saving", "Saving state"]
];

const ICONS = {
  file: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round"><path d="M14 3H6.5A1.5 1.5 0 0 0 5 4.5v15A1.5 1.5 0 0 0 6.5 21h11a1.5 1.5 0 0 0 1.5-1.5V8z"/><path d="M14 3v5h5"/></svg>',
  dir: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round"><path d="M3 6.5A1.5 1.5 0 0 1 4.5 5h4.6l2 2.2h8.4A1.5 1.5 0 0 1 21 8.7v9.8a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 18.5z"/></svg>',
  link: '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><path d="M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1"/><path d="M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1"/></svg>'
};

// ---------- helpers ----------

function toast(msg, kind = "info", ms = 4500) {
  const el = document.createElement("div");
  el.className = `toast ${kind}`;
  el.textContent = msg;
  $("#toasts").append(el);
  setTimeout(() => el.remove(), ms);
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    toast(String(e), "error", 7000);
    throw e;
  }
}

const profiles = () => S.snap?.config.profiles ?? [];
const profileById = (id) => profiles().find((p) => p.id === id);
const liveRun = (id) => {
  const r = S.runs.get(id);
  return r && !r.record ? r : null;
};
const isRunning = (id) => S.snap?.running.includes(id) || !!liveRun(id);
const lastRun = (id) => S.history.find((r) => r.profile_id === id);
const timeStr = (s) => `${pad(s.hour)}:${pad(s.minute)}`;
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

function fmtDate(iso) {
  const d = new Date(iso);
  const today = new Date();
  const yest = new Date(today);
  yest.setDate(today.getDate() - 1);
  const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (d.toDateString() === today.toDateString()) return `Today ${t}`;
  if (d.toDateString() === yest.toDateString()) return `Yesterday ${t}`;
  return `${d.toLocaleDateString([], { day: "numeric", month: "short", year: d.getFullYear() === today.getFullYear() ? undefined : "numeric" })} ${t}`;
}

function duration(r) {
  const s = Math.max(0, Math.round((new Date(r.finished) - new Date(r.started)) / 1000));
  return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${pad(s % 60)}s`;
}

function nextRun(schedule) {
  const now = new Date();
  const next = new Date(now);
  next.setHours(schedule.hour, schedule.minute, 0, 0);
  if (next <= now) next.setDate(next.getDate() + 1);
  return `${next.toDateString() === now.toDateString() ? "today" : "tomorrow"} at ${timeStr(schedule)}`;
}

function fmtSize(n) {
  if (n == null) return "";
  if (n < 1024) return `${n} B`;
  const u = ["KB", "MB", "GB", "TB"];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return `${n.toFixed(n < 10 ? 1 : 0)} ${u[i]}`;
}

// ---------- describing a change in plain English ----------

const SIDE = { first: "first folder", second: "second folder" };

function kindOf(c) {
  const s = `${c.first.status} ${c.second.status} ${c.first.detail} ${c.second.detail}`;
  if (s.includes("dir")) return "dir";
  if (s.includes("link")) return "link";
  return "file";
}

/** Which file properties differ between the copies, for "props" changes. With
 * "Keep modification times" on, Unison counts the modification time as a property. */
function propsWhat(c) {
  const ta = parseStamp(c.first.modified), tb = parseStamp(c.second.modified);
  const dates = ta && tb && +ta !== +tb;
  const perms = c.first.perms && c.second.perms && c.first.perms !== c.second.perms;
  if (dates && perms) return "modification time and permissions";
  if (perms) return "permissions";
  if (dates) return "modification time";
  return "file properties";
}

/** What choosing `dir` does to change `c`. Returns { text, destructive }. */
function effect(c, dir, past = false) {
  if (dir === "skip") {
    if (c.conflict) return { text: past ? "Left alone: changed on both sides" : "Leave both versions as they are" };
    return { text: past ? "Left alone" : "Leave for now (it will show up again next time)" };
  }
  const [from, to, toName] = dir === "to_second"
    ? [c.first, c.second, SIDE.second]
    : [c.second, c.first, SIDE.first];
  const noun = { dir: "folder", link: "link", file: "file" }[kindOf(c)];
  const v = (now, then) => (past ? then : now);
  const f = from.status;

  if (f === "deleted") return { text: `${v("Delete", "Deleted")} from ${toName}`, destructive: true };
  if (f.startsWith("new")) {
    if (to.status) return { text: `${v("Replace", "Replaced")} the ${toName}'s version`, destructive: true };
    return { text: `${v("Copy", "Copied")} new ${noun} to ${toName}` };
  }
  if (f === "props") {
    if (propsWhat(c) === "modification time" && from.modified) {
      return { text: `${v("Set", "Set")} the ${toName}'s date to ${fmtStamp(from.modified)}` };
    }
    return { text: `${v("Copy", "Copied")} the ${propsWhat(c)} to ${toName}` };
  }
  if (f === "changed") {
    if (to.status === "deleted") return { text: `${v("Restore", "Restored")} the ${noun} to ${toName} (it was deleted there)` };
    if (to.status) return { text: `${v("Overwrite", "Overwrote")} the ${toName}'s changes`, destructive: true };
    return { text: `${v("Update", "Updated")} ${noun} in ${toName}` };
  }
  // The source side is unchanged: this reverses the other side's change.
  if (to.status === "deleted") return { text: `${v("Restore", "Restored")} the ${noun} to ${toName}` };
  if (to.status.startsWith("new")) return { text: `${v("Remove", "Removed")} the new ${noun} from ${toName}`, destructive: true };
  if (to.status === "props") return { text: `${v("Put back", "Put back")} the ${propsWhat(c)} in ${toName}` };
  return { text: `${v("Undo", "Undid")} the change in ${toName}`, destructive: true };
}

function pathHtml(path) {
  const i = path.lastIndexOf("/");
  return i < 0
    ? `<span class="name">${esc(path)}</span>`
    : `<span class="dir">${esc(path.slice(0, i + 1))}</span><span class="name">${esc(path.slice(i + 1))}</span>`;
}

const STATE = {
  "new file": "New since last sync", "new dir": "New since last sync", "new link": "New since last sync",
  "changed file": "Changed since last sync", "changed dir": "Changed since last sync", "changed link": "Changed since last sync",
  "changed props": "Date or permissions changed", "unchanged file": "Unchanged since last sync",
  "unchanged dir": "Unchanged since last sync", "unchanged link": "Unchanged since last sync",
  "deleted": "Deleted since last sync", "absent": "Not there"
};

/** "2026-12-11 10:14:17" (Unison, local time) -> Date */
/** "2023-09-29 8:34:40" (Unison, local time; older records may lack zero-padding) -> Date or null */
function parseStamp(s) {
  const m = s?.match(/(\d{4})-(\d{1,2})-(\d{1,2})\D+(\d{1,2}):(\d{1,2}):(\d{1,2})/);
  if (!m) return null;
  const [y, mo, d, h, mi, se] = m.slice(1).map(Number);
  return new Date(y, mo - 1, d, h, mi, se);
}

function fmtStamp(s) {
  const d = parseStamp(s);
  if (!d || isNaN(d)) return s ?? "";
  const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
  const today = new Date(), yest = new Date();
  yest.setDate(today.getDate() - 1);
  if (d.toDateString() === today.toDateString()) return `Today ${t}`;
  if (d.toDateString() === yest.toDateString()) return `Yesterday ${t}`;
  return `${d.toLocaleDateString([], { day: "numeric", month: "short", year: "numeric" })} ${t}`;
}

function fmtGap(ms) {
  const s = Math.round(Math.abs(ms) / 1000);
  if (s < 60) return plural(s, "second");
  if (s < 3600) return plural(Math.round(s / 60), "minute");
  if (s < 86400) return plural(Math.round(s / 3600), "hour");
  const days = s / 86400;
  if (days < 60) return plural(Math.round(days), "day");
  if (days < 730) return plural(Math.round(days / 30.44), "month");
  return plural(Math.round(days / 365.25), "year");
}

/** Short tags saying what differs between the two copies. */
function differences(c) {
  const a = c.first, b = c.second, out = [];
  const present = (x) => x.modified || x.size != null;
  if (!present(a) || !present(b)) return out;
  if (a.size != null && b.size != null && a.size !== b.size) {
    out.push(`Sizes differ by ${fmtSize(Math.abs(a.size - b.size))}`);
  } else if (a.size === b.size && (a.detail.startsWith("changed file") || b.detail.startsWith("changed file") || a.detail.startsWith("new file"))) {
    out.push("Same size, different contents");
  }
  // Unison only says "props" when the contents are unchanged since the last sync.
  const contentUnchanged = (x) => /^(changed props|unchanged)/.test(x.detail);
  if (contentUnchanged(a) && contentUnchanged(b)) out.push("Contents identical");
  const da = parseStamp(a.modified), db = parseStamp(b.modified);
  if (da && db && +da !== +db) {
    out.push(`${da > db ? "First" : "Second"} copy is ${fmtGap(da - db)} newer`);
  }
  if (a.perms && b.perms && a.perms !== b.perms) out.push(`Permissions differ (${a.perms} vs ${b.perms})`);
  return out;
}

/** Side-by-side state, date, size and permissions of both copies. */
function versionsHtml(c, dir = null) {
  const a = c.first, b = c.second;
  if (!a.detail && !b.detail) return "";
  // f(side, otherSide) -> display string for that side.
  const row = (label, f) => {
    const va = f(a, b), vb = f(b, a);
    if (!va && !vb) return "";
    const cls = va !== vb ? "diff" : "";
    return `<span class="k">${label}</span><span class="${cls}">${esc(va || "–")}</span><span class="${cls}">${esc(vb || "–")}</span>`;
  };
  const state = (x) => STATE[x.detail] ?? (x.detail || x.status);
  const modified = (x, o) => {
    if (!x.modified) return "";
    const d = parseStamp(x.modified), od = parseStamp(o.modified);
    return fmtStamp(x.modified) + (od && d > od ? " (newer)" : "");
  };
  const size = (x) => {
    if (x.size == null || x.detail.includes("dir")) return "";
    return x.size >= 1024 ? `${fmtSize(x.size)} (${x.size.toLocaleString()} bytes)` : fmtSize(x.size);
  };
  const tags = differences(c);
  return `<div class="compare">
    <span></span>
    <span class="h">First folder${dir === "to_second" ? ' <span class="kept">· kept</span>' : dir === "to_first" ? ' <span class="changes">· will change</span>' : ""}</span>
    <span class="h">Second folder${dir === "to_first" ? ' <span class="kept">· kept</span>' : dir === "to_second" ? ' <span class="changes">· will change</span>' : ""}</span>
    ${row("State", state)}
    ${row("Modified", modified)}
    ${row("Size", size)}
    ${row("Permissions", (x) => x.perms ?? "")}
  </div>
  ${tags.length ? `<div class="diff-tags">${tags.map((t) => `<span>${esc(t)}</span>`).join("")}</div>` : ""}`;
}

function messagesHtml(messages) {
  if (!messages?.length) return "";
  return `<div class="messages">${messages.map((m) => `<div class="msg ${m.level}">${esc(m.text)}</div>`).join("")}</div>`;
}

// ---------- data ----------

async function refresh() {
  const [snap, history] = await Promise.all([invoke("get_state"), invoke("get_history", { profileId: null, limit: 500 })]);
  S.snap = snap;
  S.history = history;
  if (S.view.kind === "detail" && !profileById(S.view.id)) {
    S.view = { kind: "detail", id: profiles()[0]?.id ?? null };
  }
}

function newRun(id, preview) {
  const run = { preview, phase: null, changes: [], index: new Map(), messages: [], raw: [], record: null, rawOpen: false };
  S.runs.set(id, run);
  return run;
}

// ---------- rendering: sidebar ----------

function renderSidebar() {
  $("#profile-list").innerHTML = profiles()
    .map((p) => {
      const last = lastRun(p.id);
      const dot = isRunning(p.id) ? "running" : last?.status ?? "";
      const sub = isRunning(p.id)
        ? (liveRun(p.id)?.preview ? "Checking…" : "Syncing…")
        : S.reviews.has(p.id) ? "Waiting for your review"
        : p.schedule.enabled ? `Daily at ${timeStr(p.schedule)}` : "Manual only";
      const active = (S.view.kind === "detail" || S.view.kind === "edit") && S.view.id === p.id;
      return `<button class="profile-item ${active ? "active" : ""}" data-action="select" data-id="${esc(p.id)}">
        <span class="dot ${dot}"></span>
        <span><div class="name">${esc(p.name)}</div><div class="sub">${sub}</div></span>
      </button>`;
    })
    .join("");

  const u = S.snap.unison;
  const el = $("#unison-status");
  // "unison version 2.54.0 (ocaml 4.14.3)" -> "2.54.0"
  const unisonVersion = u.version?.match(/version\s+(\S+)/)?.[1];
  const unisonText = !u.path ? "Unison not found" : unisonVersion ? `Unison ${unisonVersion}` : "Unison found";
  el.innerHTML = `<span>Syntrix ${esc(S.snap.app_version)}</span> · <span class="${u.path ? "" : "bad"}">${esc(unisonText)}</span>`;
  el.title = u.version ? `Syntrix ${S.snap.app_version}\n${u.version}` : `Syntrix ${S.snap.app_version}`;
}

function render() {
  if (!S.snap) return;
  renderSidebar();
  const main = $("#main");
  if (S.view.kind === "prefs") main.innerHTML = prefsView();
  else if (S.view.kind === "edit") main.innerHTML = editView(S.view.id ? profileById(S.view.id) : S.snap.new_profile);
  else if (!S.view.id) main.innerHTML = emptyView();
  else main.innerHTML = detailView(profileById(S.view.id));
  scrollRaw();
}

/** Re-render just the activity card (frequent during runs). */
let activityTimer = null;
function renderActivitySoon(id) {
  if (activityTimer) return;
  activityTimer = setTimeout(() => {
    activityTimer = null;
    renderSidebar();
    if (S.view.kind !== "detail" || S.view.id !== id) return;
    const el = $("#activity");
    const html = activityHtml(profileById(id));
    if (el && html) el.outerHTML = html;
    else render();
    scrollRaw();
  }, 120);
}

function scrollRaw() {
  const con = $("#raw-console");
  if (con) con.scrollTop = con.scrollHeight;
}

// ---------- rendering: views ----------

function unisonBanner() {
  if (S.snap.unison.path) return "";
  return `<div class="banner"><strong>Unison isn't installed or couldn't be found.</strong>
    Install it (macOS: <code>brew install unison</code>, Linux: your package manager, Windows: <code>winget install unison</code>)
    or point Syntrix at it in <button class="link" data-action="prefs" style="display:inline;padding:0">Preferences</button>.</div>`;
}

function emptyView() {
  return `${unisonBanner()}<div class="empty">
    <img src="icon.png" alt="" />
    <h1>Keep two folders in step</h1>
    <p>Syntrix runs Unison for you: pick two folders (local, external drive, or a remote machine over SSH),
       review what will change, and let it sync every day.</p>
    <button class="btn btn-primary" data-action="new">Create your first sync</button>
  </div>`;
}

function detailView(p) {
  const running = isRunning(p.id);
  const last = lastRun(p.id);
  const runs = S.history.filter((r) => r.profile_id === p.id).slice(0, 25);
  const busy = running || S.reviews.has(p.id);
  const noUnison = !S.snap.unison.path;

  return `${unisonBanner()}
  <div class="page-head">
    <div>
      <h1>${esc(p.name)}</h1>
      <div class="subtitle">${running ? "Working…" : last ? `Last synced ${fmtDate(last.finished)} · ${STATUS[last.status]}` : "Never synced"}</div>
    </div>
    <div class="actions">
      <button class="btn btn-primary" data-action="preview" data-id="${esc(p.id)}" ${busy || noUnison ? "disabled" : ""}
        title="See every change and choose what happens before anything is copied">Review changes…</button>
      <button class="btn" data-action="run" data-id="${esc(p.id)}" ${busy || noUnison ? "disabled" : ""}
        title="Sync everything now using this sync's conflict rule">Sync now</button>
      <button class="btn" data-action="edit" data-id="${esc(p.id)}">Edit</button>
    </div>
  </div>

  ${activityHtml(p)}

  <section class="card">
    <div class="roots">
      <div class="root"><div class="label">First folder</div><div class="path mono">${esc(p.root1)}</div></div>
      <div class="arrows" aria-label="kept in sync with">⇄</div>
      <div class="root"><div class="label">Second folder</div><div class="path mono">${esc(p.root2)}</div></div>
    </div>
    <div class="policy">Conflicts during “Sync now” and scheduled runs: <strong>${POLICIES[p.conflict].t}</strong>${p.ignore.length ? ` · Ignoring ${plural(p.ignore.length, "pattern")}` : ""}</div>
  </section>

  <section class="card">
    <div class="card-head"><h2>Daily schedule</h2></div>
    <div class="schedule-row">
      <label class="switch">
        <input type="checkbox" id="sched-enabled" ${p.schedule.enabled ? "checked" : ""} data-action="sched" data-id="${esc(p.id)}" />
        <span class="track"></span> Sync every day
      </label>
      <span>at</span>
      <input type="time" id="sched-time" value="${timeStr(p.schedule)}" data-action="sched" data-id="${esc(p.id)}" />
      <span class="muted small">${p.schedule.enabled ? `Next run ${nextRun(p.schedule)}. Runs even when Syntrix is closed; if the computer is asleep, it runs when it wakes.` : "Off: this sync only runs when you start it."}</span>
    </div>
  </section>

  <section class="card">
    <div class="card-head"><h2>History</h2></div>
    ${runs.length ? `<table>
      <thead><tr><th>When</th><th>Result</th><th>Summary</th><th>Took</th><th></th></tr></thead>
      <tbody>${runs.map((r) => `<tr>
        <td>${fmtDate(r.started)}<div class="muted small">${TRIGGER[r.trigger] ?? r.trigger}</div></td>
        <td><span class="chip ${r.status}">${STATUS[r.status]}</span></td>
        <td class="summary" title="${esc(r.summary)}">${esc(r.summary)}</td>
        <td class="muted">${duration(r)}</td>
        <td><button class="btn btn-sm" data-action="details" data-id="${esc(r.profile_id)}" data-started="${esc(r.started)}">Details</button></td>
      </tr>`).join("")}</tbody></table>`
      : `<p class="muted">No runs yet.</p>`}
  </section>`;
}

/** The card for whatever is happening now: a run, a review, or a run's results. */
function activityHtml(p) {
  const review = S.reviews.get(p.id);
  if (review) return reviewHtml(p, review);
  const run = S.runs.get(p.id);
  if (run) return runHtml(p, run);
  if (isRunning(p.id)) {
    return `<section class="card activity" id="activity">
      <div class="activity-title"><span class="outcome running">Running</span><h2>A scheduled sync is running</h2></div>
      <p class="muted small" style="margin-bottom:0">It was started by the daily schedule, so its progress isn't shown here. Its results will appear in History when it finishes.</p>
    </section>`;
  }
  return `<div id="activity" hidden></div>`;
}

function stepsHtml(run) {
  const at = PHASES.findIndex(([k]) => k === run.phase);
  const finished = !!run.record;
  const phases = run.preview ? PHASES.slice(0, 2) : PHASES;
  return `<div class="steps">${phases.map(([, label], i) => {
    const cls = finished || i < at ? "done" : i === at ? "now" : "";
    return `<span class="step ${cls}"><span class="mark">${cls === "done" ? "✓" : ""}</span>${label}</span>`;
  }).join("")}</div>`;
}

function rawHtml(lines, open) {
  return `<details class="raw" data-raw ${open ? "open" : ""}>
    <summary>Raw Unison output (${plural(lines.length, "line")})</summary>
    <pre class="console" id="raw-console">${esc(lines.join("\n"))}</pre>
  </details>`;
}

function runHtml(p, run) {
  const finished = !!run.record;
  const changes = run.changes;
  const count = (o) => changes.filter((c) => c.outcome === o).length;
  const conflicts = count("conflict");

  let title;
  if (!finished) title = `<span class="outcome running"></span><h2>${run.preview ? "Checking for changes…" : "Syncing…"}</h2>`;
  else if (run.record.status === "cancelled") title = `<h2>Stopped</h2>`;
  else title = `<span class="chip ${run.record.status}">${STATUS[run.record.status]}</span><h2>${esc(run.record.summary)}</h2>`;

  const tally = changes.length && !run.preview ? `<div class="tally">
      <span class="chip success">${count("done")} done</span>
      ${conflicts ? `<span class="chip skipped">${plural(conflicts, "conflict")}</span>` : ""}
      ${count("failed") ? `<span class="chip failed">${count("failed")} failed</span>` : ""}
      ${count("pending") + count("running") ? `<span class="chip cancelled">${count("pending") + count("running")} to go</span>` : ""}
    </div>` : "";

  return `<section class="card activity" id="activity">
    <div class="card-head">
      <div class="activity-title">${title}</div>
      <div class="actions">
        ${!finished ? `<button class="btn" data-action="stop" data-id="${esc(p.id)}" ${run.stopping ? "disabled" : ""}>${run.stopping ? "Stopping…" : "Stop"}</button>` : ""}
        ${finished && conflicts ? `<button class="btn btn-primary" data-action="preview" data-id="${esc(p.id)}">Resolve ${plural(conflicts, "conflict")}…</button>` : ""}
        ${finished ? `<button class="btn" data-action="dismiss" data-id="${esc(p.id)}">Done</button>` : ""}
      </div>
    </div>
    ${!finished ? stepsHtml(run) : ""}
    ${messagesHtml(run.messages)}
    ${tally}
    ${run.preview && !finished
      ? `<p class="muted">${changes.length ? `Found ${plural(changes.length, "change")} so far…` : "Looking at both folders…"}</p>`
      : changes.length ? resultsListHtml(changes)
      : finished && !run.messages.some((m) => m.level === "error") ? inStepHtml() : ""}
    ${rawHtml(run.raw, run.rawOpen)}
  </section>`;
}

function inStepHtml() {
  return `<div class="in-step"><div class="tick">✓</div><div><strong>Everything is in step.</strong><div class="muted small">Both folders already match.</div></div></div>`;
}

function resultsListHtml(changes) {
  // Problems first, then in-flight, then the rest.
  const rank = { failed: 0, conflict: 1, running: 2, pending: 3, skipped: 4, done: 5 };
  const sorted = [...changes].sort((a, b) => rank[a.outcome] - rank[b.outcome]);
  const rows = sorted.slice(0, MAX_ROWS).map((c) => {
    const e = effect(c, c.direction, c.outcome === "done");
    return `<div class="change ${c.outcome === "conflict" ? "is-conflict" : ""} ${c.outcome === "failed" ? "is-failed" : ""}">
      <span class="icon">${ICONS[kindOf(c)]}</span>
      <span class="path" title="${esc(c.path)}">${pathHtml(c.path)}</span>
      <span class="outcome ${c.outcome}">${OUTCOME[c.outcome]}</span>
      <div class="what"><span class="effect">${esc(c.outcome === "conflict" ? "Left alone: changed on both sides" : e.text)}</span>
        ${c.reason && c.outcome !== "done" ? `<span class="reason">${esc(c.reason)}</span>` : ""}</div>
      ${versionsHtml(c)}
    </div>`;
  }).join("");
  const more = sorted.length > MAX_ROWS ? `<div class="more">…and ${sorted.length - MAX_ROWS} more. The full list is in the raw output.</div>` : "";
  return `<div class="changes">${rows}${more}</div>`;
}

// ---------- review ----------

function reviewCounts(review) {
  const n = { all: review.changes.length, conflicts: 0, to_second: 0, to_first: 0, skip: 0, destructive: 0 };
  review.changes.forEach((c, i) => {
    const d = review.choice[i];
    if (c.conflict) n.conflicts++;
    n[d]++;
    if (d !== "skip" && effect(c, d).destructive) n.destructive++;
  });
  return n;
}

/**
 * Whether row i is a photo conflict still waiting for its tag comparison. Its
 * suggestion, and so whether it belongs to a hidden group, isn't known yet.
 */
function awaitingCompare(review, i) {
  const a = review.auto;
  if (!a || a.done >= a.total) return false;
  const c = review.changes[i];
  const m = review.meta[i];
  return c.conflict && canCompareMetadata(c) && !m?.result && !m?.error;
}

/**
 * The rows in the list: matching the filter and search, and not hidden. While
 * anything is hidden, photos still being compared are left out until their
 * comparison says whether they're hidden too, so they don't flash up and vanish.
 * `out.waiting` gets how many were left out for that reason.
 */
function visibleIndexes(review, out = {}) {
  const q = review.query.trim().toLowerCase();
  const hiding = review.collapsed.size > 0;
  out.waiting = 0;
  return review.changes
    .map((c, i) => i)
    .filter((i) => {
      const c = review.changes[i];
      const d = review.choice[i];
      if (q && !c.path.toLowerCase().includes(q)) return false;
      if (hiding && awaitingCompare(review, i)) { out.waiting++; return false; }
      if (hiding && review.collapsed.has(ruleKey(review, i))) return false;
      switch (review.filter) {
        case "conflicts": return c.conflict;
        case "to_second": case "to_first": case "skip": return d === review.filter;
        default: return true;
      }
    });
}

// Eye with a line through it: hide.
const FOLD_ICON = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M10.6 5.1A10 10 0 0 1 12 5c5 0 8.5 4.3 9.5 7a13 13 0 0 1-2.6 3.8M6.6 6.6C4.4 8 3 10.2 2.5 12c1 2.7 4.5 7 9.5 7a9.7 9.7 0 0 0 5.4-1.6"/><path d="M9.9 9.9a3 3 0 0 0 4.2 4.2"/><path d="M3 3l18 18"/></svg>';

/**
 * What decides a row: the Syntrix rule behind its suggestion (if any), whether
 * it's a conflict, the current choice, and the kind of change on each side.
 * Rows with the same key read the same, so hiding the details of one hides
 * them all. Changing a row's choice changes its key, which shows it again.
 */
function ruleKey(review, i) {
  const c = review.changes[i];
  // First sync, an item on one side only (not a conflict): Unison can't tell
  // new from deleted, so the decision is all that matters. After a sync, its
  // new/deleted status is real and stays part of the key.
  const side = review.firstSync && !c.conflict && oneSidedOn(c);
  if (side) return ["one-sided", side, review.choice[i]].join("|");
  const props = c.first.status === "props" || c.second.status === "props" ? propsWhat(c) : "";
  return [review.rule[i] ?? "", review.kw[i] ?? "", c.conflict ? "conflict" : "", review.choice[i], kindOf(c),
    c.first.status, c.second.status, props].join("|");
}

/** Rule key -> how many rows have it. */
function ruleCounts(review) {
  const counts = new Map();
  review.changes.forEach((_, i) => {
    const k = ruleKey(review, i);
    counts.set(k, (counts.get(k) ?? 0) + 1);
  });
  return counts;
}

function collapsedInfoHtml(review, counts = ruleCounts(review)) {
  let n = 0;
  for (const k of review.collapsed) n += counts.get(k) ?? 0;
  if (!n) return `<span id="collapsed-info"></span>`;
  return `<span id="collapsed-info" class="small"><span class="muted">${plural(n, "change")} hidden.</span>
    <button type="button" class="btn btn-sm" data-action="unfold-all">Show hidden changes</button></span>`;
}

/**
 * The labels of a row's two direction buttons. When the item exists on only
 * one side, "keep" is ambiguous, so they say what happens: copy it across, or
 * delete it from the side that has it.
 */
function choiceLabels(c) {
  const side = oneSidedOn(c);
  if (side === "first") return { to_second: "Copy to second", to_first: "Delete from first" };
  if (side === "second") return { to_second: "Delete from second", to_first: "Copy to first" };
  return { to_second: "Keep first", to_first: "Keep second" };
}

/** "first" or "second" when the item exists on that side only, else null. */
function oneSidedOn(c) {
  const present = (x) => (x.detail ? !ABSENT.has(x.detail) : null);
  const a = present(c.first), b = present(c.second);
  if (a === true && b === false) return "first";
  if (a === false && b === true) return "second";
  return null;
}

/**
 * First sync only (no Unison archive, so every one-sided file looks new and
 * nothing says whether it was really added or deleted): hiding a one-sided
 * change applies its decision (e.g. Delete from second) to every other
 * non-conflict change that exists only on the same side, so the whole group is
 * decided and hidden together. Rows the user set by hand keep their own choice.
 * After a sync, Unison's suggestions for these are reliable and are left alone.
 * Returns how many rows changed.
 */
function spreadOneSidedDecision(review, i) {
  const c = review.changes[i];
  const side = review.firstSync && !c.conflict && oneSidedOn(c);
  if (!side) return 0;
  const dir = review.choice[i];
  let n = 0;
  review.changes.forEach((cj, j) => {
    if (j === i || cj.conflict || review.touched[j] || review.choice[j] === dir) return;
    if (oneSidedOn(cj) !== side) return;
    review.choice[j] = dir;
    n++;
  });
  return n;
}

function reviewRowHtml(review, i) {
  const c = review.changes[i];
  const d = review.choice[i];
  const e = effect(c, d);
  const btn = (dir, label, title) =>
    `<button type="button" class="${dir === "skip" ? "skip" : ""}" data-action="choose" data-i="${i}" data-dir="${dir}" aria-pressed="${d === dir}" title="${esc(title)}">${label}</button>`;
  const key = ruleKey(review, i);
  // A row can become hidden while on screen (a background rule changed it): drop it.
  if (review.collapsed.has(key)) return "";
  const toggleTitle = "Hide this and every change like it";
  return `<div class="change ${c.conflict ? "is-conflict" : ""}" id="row-${i}" data-rule="${esc(key)}">
    <span class="icon">${ICONS[kindOf(c)]}</span>
    <span class="path" title="${esc(c.path)}">${pathHtml(c.path)}</span>
    <span class="seg" role="group" aria-label="What to do with ${esc(c.path)}">
      ${btn("to_second", choiceLabels(c).to_second, effect(c, "to_second").text)}
      ${btn("skip", "Skip", effect(c, "skip").text)}
      ${btn("to_first", choiceLabels(c).to_first, effect(c, "to_first").text)}
    </span>
    <div class="what">
      <button type="button" class="fold" data-action="fold" data-i="${i}" title="${esc(toggleTitle)}" aria-label="${esc(toggleTitle)}">${FOLD_ICON}</button>
      ${c.conflict ? `<span class="outcome conflict">Conflict</span>` : ""}
      <span class="effect ${e.destructive ? "destructive" : ""}">${esc(e.text)}</span>
      ${c.conflict && c.reason ? `<span class="reason">${esc(c.reason)}</span>` : ""}
    </div>
    ${review.notes?.[i] ? `<div class="note ${review.rule[i] === "keyword-clash" && !keywordPick(review, i) ? "ask" : ""}">${esc(review.notes[i])}</div>` : ""}
    ${keywordPickHtml(review, i)}
    ${versionsHtml(c, d)}
    ${metadataHtml(review, i)}
  </div>`;
}

// ---------- photo metadata (EXIF / XMP) ----------

const IMAGE_EXT = /\.(jpe?g|jpe|heic|heif|avif|tiff?|png|webp|dng|cr2|nef|nrw|arw|srw|pef)$/i;
const ABSENT = new Set(["", "deleted", "absent"]);
const canCompareMetadata = (c) =>
  IMAGE_EXT.test(c.path) && !ABSENT.has(c.first.detail) && !ABSENT.has(c.second.detail);

const FIELD_NAMES = {
  "dc:subject": "Keywords", "dc:title": "Title", "dc:description": "Caption", "dc:rights": "Copyright",
  "dc:creator": "Creator", "xmp:Rating": "Rating", "xmp:Label": "Colour label", "xmp:CreatorTool": "Edited with",
  "xmp:ModifyDate": "Modified", "xmp:MetadataDate": "Metadata changed", "xmp:CreateDate": "Created",
  "photoshop:DateCreated": "Date created", "photoshop:City": "City", "photoshop:Country": "Country",
  "lr:hierarchicalSubject": "Keyword hierarchy", "exif:GPSLatitude": "GPS latitude", "exif:GPSLongitude": "GPS longitude",
  "tiff:Orientation": "Orientation", "crs:HasCrop": "Cropped", "crs:Exposure2012": "Exposure adjustment",
  DateTimeOriginal: "Date taken", DateTimeDigitized: "Date digitised", DateTime: "Date modified",
  Orientation: "Orientation", Make: "Camera make", Model: "Camera model", LensModel: "Lens",
  Artist: "Artist", Copyright: "Copyright", ImageDescription: "Description", Software: "Software",
  GPSLatitude: "GPS latitude", GPSLongitude: "GPS longitude", GPSAltitude: "GPS altitude",
  OffsetTime: "Time zone", OffsetTimeOriginal: "Time zone (taken)", PixelXDimension: "Width", PixelYDimension: "Height"
};

function metadataHtml(review, i) {
  const c = review.changes[i];
  if (!canCompareMetadata(c)) return "";
  const m = review.meta?.[i];
  if (!m) {
    const p = profileById(S.view.id);
    const remote = [p?.root1, p?.root2].some((r) => r?.startsWith("ssh://"));
    return `<div class="meta-action"><button type="button" class="btn btn-sm" data-action="compare-meta" data-i="${i}">Compare EXIF &amp; XMP</button>
      <span class="muted small">Reads both copies${remote ? " (the remote one over SSH)" : ""} to show which photo tags differ.</span></div>`;
  }
  if (m.loading) return `<div class="meta-action"><span class="outcome running">Reading both copies…</span></div>`;
  if (m.error) return `<div class="meta-result"><div class="msg error">${esc(m.error)}</div></div>`;

  const r = m.result;
  const side = (name, x) => x.error ? `<div class="msg error">${name} copy: ${esc(x.error)}</div>` : "";
  const fetchErrors = side("First", r.first) + side("Second", r.second);
  if (fetchErrors) return `<div class="meta-result">${fetchErrors}</div>`;
  if (r.identical) return `<div class="meta-result"><p class="muted small">The two copies are byte-for-byte identical.</p></div>`;

  const noExif = [["First", r.first], ["Second", r.second]].filter(([, x]) => x.exif_error)
    .map(([n, x]) => `${n} copy: ${esc(x.exif_error)}`).join(" · ");
  const val = (v) => v == null ? `<span class="muted">not set</span>` : esc(v);
  const rows = r.differences.map((d) => {
    const friendly = FIELD_NAMES[d.tag];
    return `<tr><td><span class="src">${d.source}</span></td>
      <td>${friendly ? `${esc(friendly)} <span class="muted small">${esc(d.tag)}</span>` : esc(d.tag)}</td>
      <td>${val(d.first)}</td><td>${val(d.second)}</td></tr>`;
  }).join("");
  const same = `${plural(r.same_exif, "EXIF tag")} and ${plural(r.same_xmp, "XMP field")} are the same.`;
  const image = r.same_image === true ? "The image itself is identical: only the metadata differs."
    : r.same_image === false ? "The image itself differs, not just the metadata." : "";
  return `<div class="meta-result">
    ${noExif ? `<p class="muted small">${noExif}</p>` : ""}
    ${image ? `<p class="small">${image}</p>` : ""}
    ${r.differences.length
      ? `<table class="meta"><thead><tr><th></th><th>Field</th><th>First folder</th><th>Second folder</th></tr></thead><tbody>${rows}</tbody></table>
         <p class="muted small">${plural(r.differences.length, "field")} differ. ${same}</p>`
      : `<p class="small"><strong>No EXIF or XMP differences.</strong> <span class="muted">${same} The difference is in the image data or other embedded data.</span></p>`}
  </div>`;
}

/** Re-renders one review row and the footer, if that review is still on screen. */
function refreshReviewRow(id, review, i) {
  if (S.view.kind !== "detail" || S.view.id !== id || S.reviews.get(id) !== review) return;
  const row = $(`#row-${i}`);
  if (row) row.outerHTML = reviewRowHtml(review, i);
  if ($("#review-foot")) refreshReview();
  scheduleListSync(review);
}

async function runMetadataCompare(id, review, i) {
  review.meta[i] = { loading: true };
  refreshReviewRow(id, review, i);
  try {
    review.meta[i] = { result: await invoke("compare_metadata", { id, path: review.changes[i].path }) };
  } catch (e) {
    review.meta[i] = { error: String(e) };
  }
  return review.meta[i];
}

async function compareMetadata(i) {
  const id = S.view.id;
  const review = S.reviews.get(id);
  const m = await runMetadataCompare(id, review, i);
  applyPhotoRules(review, i, m);
  refreshReviewRow(id, review, i);
}

/** The suggestion rules that need a photo's metadata comparison. */
function applyPhotoRules(review, i, m) {
  applyOlderDateRule(review, i, m);
  if (applyJoinedKeywordsRule(review, i, m)) return;
  applyAddedKeywordsRule(review, i, m);
  applyKeywordClashRule(review, i, m);
}

/** Names of the fields (other than keywords) that the `lose` copy has and will lose or have replaced. */
function replacedFields(r, lose) {
  return [...new Set(r.differences
    .filter((d) => d.tag !== "dc:subject" && d[lose] != null)
    .map((d) => FIELD_NAMES[d.tag] || d.tag))];
}

/**
 * Rule: one copy stores its keywords as a comma-separated string inside a
 * single keyword ("Diane, David, Maya") and the other has separate keywords.
 * Keep the copy with separate keywords. The note names any keyword from the
 * joined string that the kept copy doesn't have.
 */
function applyJoinedKeywordsRule(review, i, m) {
  const c = review.changes[i];
  const r = m?.result;
  if (!c.conflict || !r || r.first.error || r.second.error) return false;
  if (r.identical || r.same_image !== true) return false;
  const joined = (ws) => ws.some((k) => k.includes(","));
  const a = r.first.keywords, b = r.second.keywords;
  let keep, lose;
  if (joined(b) && !joined(a) && a.length) [keep, lose] = ["first", "second"];
  else if (joined(a) && !joined(b) && b.length) [keep, lose] = ["second", "first"];
  else return false;
  const kept = r[keep].keywords;
  const strings = r[lose].keywords.filter((k) => k.includes(","));
  const dropped = r[lose].keywords.flatMap((k) => k.split(",")).map((k) => k.trim())
    .filter((k) => k && !kept.includes(k));
  const q = (ws) => ws.map((k) => `"${k}"`).join(", ");
  let why = `Suggested: keep the ${SIDE[keep]}'s copy. It has separate keywords; the ${SIDE[lose]}'s copy ` +
    `stores them as ${strings.length === 1 ? "one comma-separated keyword" : "comma-separated keywords"} (${q(strings)}).`;
  if (dropped.length) why += ` Only the ${SIDE[lose]}'s copy has ${q(dropped)}, which won't be kept.`;
  const others = replacedFields(r, lose);
  if (others.length) why += ` The ${SIDE[lose]}'s ${others.join(", ")} will be replaced or removed.`;
  const dir = keep === "first" ? "to_second" : "to_first";
  review.suggested[i] = dir;
  review.notes[i] = why;
  review.rule[i] = "joined-keywords";
  if (!review.touched[i]) review.choice[i] = dir;
  return true;
}

/** Both copies' keywords when each has some the other lacks and the image is the same; else null. */
function keywordClash(c, m) {
  const r = m?.result;
  if (!c.conflict || !r || r.first.error || r.second.error) return null;
  if (r.identical || r.same_image !== true) return null;
  const a = r.first.keywords, b = r.second.keywords;
  if (!a.some((k) => !b.includes(k)) || !b.some((k) => !a.includes(k))) return null;
  return {
    first: a, second: b, both: [...a, ...b.filter((k) => !a.includes(k))],
    // The keywords that differ: what makes two photos' discrepancies the same.
    onlyFirst: a.filter((k) => !b.includes(k)), onlySecond: b.filter((k) => !a.includes(k))
  };
}

/**
 * Rule: keywords were changed in both copies (each has some the other lacks).
 * Nothing is picked for the user; the row offers first's, second's or both.
 */
function applyKeywordClashRule(review, i, m) {
  if (!keywordClash(review.changes[i], m)) return;
  review.rule[i] = "keyword-clash";
  review.notes[i] = "Keywords were changed in both copies. Choose which keywords to keep.";
  followKeywordDecision(review, i);   // compared after a matching choice was made
}

const keywordSetKey = (ws) => JSON.stringify([...ws].sort());

/**
 * The same discrepancy, whichever folder has which keywords. Only the keywords
 * that differ count: Disey vs Diane matches whatever else both copies share,
 * and Diane vs Disey too, but not Disey vs Diane + Bob.
 */
function clashSignature(k) {
  return [keywordSetKey(k.onlyFirst), keywordSetKey(k.onlySecond)].sort().join("|");
}

/** Sets row i's keyword option and the choice that goes with it. */
function setKeywordPick(review, i, pick) {
  if (pick === "both") {
    review.kw[i] = "both";
    // Merge into the copy already being kept; with nothing kept yet, the first folder's.
    if (review.choice[i] === "skip") review.choice[i] = "to_second";
  } else {
    delete review.kw[i];
    review.choice[i] = pick === "first" ? "to_second" : "to_first";
  }
  review.touched[i] = true;
}

/**
 * Applies the keyword choice made on another row with the same discrepancy,
 * unless this row's keywords were chosen by hand. Returns whether it changed.
 */
function followKeywordDecision(review, i) {
  if (review.kwByHand[i]) return false;
  const k = keywordClash(review.changes[i], review.meta[i]);
  const d = k && review.kwDecisions.get(clashSignature(k));
  if (!d) return false;
  // A decision is "both" or the set of keywords kept, so it maps onto either folder.
  setKeywordPick(review, i, d.keep === "both" ? "both" : keywordSetKey(k.onlyFirst) === d.keep ? "first" : "second");
  review.kwFrom[i] = d.from;
  return true;
}

/** Which keyword option is in effect for row i: "first", "second", "both" or null. */
function keywordPick(review, i) {
  const d = review.choice[i];
  if (d === "skip") return null;
  if (review.kw[i] === "both") return "both";
  return d === "to_second" ? "first" : "second";
}

function keywordPickHtml(review, i) {
  const k = keywordClash(review.changes[i], review.meta[i]);
  if (!k) return "";
  const pick = keywordPick(review, i);
  const list = (ws) => ws.map((w) => `<span>${esc(w)}</span>`).join("");
  const btn = (key, label, words) =>
    `<button type="button" data-action="kw" data-i="${i}" data-pick="${key}" aria-pressed="${pick === key}">
      ${label} <span class="kw-words">${list(words)}</span></button>`;
  const kept = review.choice[i] === "to_second" ? SIDE.first : SIDE.second;
  const other = review.choice[i] === "to_second" ? SIDE.second : SIDE.first;
  const from = review.kwFrom[i] && !review.kwByHand[i]
    ? `Same keyword difference as ${review.kwFrom[i]}, so your choice there applies here too. ` : "";
  const result = from + (pick === "both"
    ? `The ${kept}'s copy gets the keywords ${k.both.map((w) => `"${w}"`).join(", ")}, then replaces the ${other}'s copy.`
    : pick ? `The ${kept}'s copy, with its keywords, replaces the ${other}'s copy.`
    : "Nothing happens to this photo until you choose.");
  return `<div class="kw-pick">
    <span class="muted small">Keywords to keep</span>
    <span class="seg" role="group" aria-label="Keywords to keep for ${esc(review.changes[i].path)}">
      ${btn("first", "First folder's", k.first)}
      ${btn("second", "Second folder's", k.second)}
      ${btn("both", "Both", k.both)}
    </span>
    <span class="muted small">${esc(result)}</span>
  </div>`;
}

/**
 * Rule: if a photo's two copies have the same image and one copy's keywords
 * include all of the other's plus more, keep that copy: tags were added to it.
 * Other metadata that differs goes with it; the note names those fields.
 */
function applyAddedKeywordsRule(review, i, m) {
  const c = review.changes[i];
  const r = m?.result;
  if (!c.conflict || !r || r.first.error || r.second.error) return;
  if (r.identical || r.same_image !== true) return;
  const a = new Set(r.first.keywords), b = new Set(r.second.keywords);
  const covers = (x, y) => x.size > y.size && [...y].every((k) => x.has(k));
  let keep, lose, added;
  if (covers(a, b)) [keep, lose, added] = ["first", "second", [...a].filter((k) => !b.has(k))];
  else if (covers(b, a)) [keep, lose, added] = ["second", "first", [...b].filter((k) => !a.has(k))];
  else return;
  const dir = keep === "first" ? "to_second" : "to_first";
  const quoted = added.map((k) => `"${k}"`).join(", ");
  const others = replacedFields(r, lose);
  let why = `Suggested: keep the ${SIDE[keep]}'s copy. The image is identical and it adds the ` +
    `${added.length === 1 ? "keyword" : "keywords"} ${quoted}.`;
  if (others.length) why += ` The ${SIDE[lose]}'s ${others.join(", ")} will be replaced or removed.`;
  review.suggested[i] = dir;
  review.notes[i] = why;
  review.rule[i] = "added-keywords";
  if (!review.touched[i]) review.choice[i] = dir;
}

/**
 * A conflict where both copies have the same contents and permissions and only
 * the modification time differs. Returns the direction that keeps the OLDER
 * date (copying it over the newer one), or null if it isn't such a conflict.
 */
function dateOnlyConflict(c) {
  if (!c.conflict) return null;
  // Unison says "changed props" only when the contents are unchanged since the last sync.
  const sameContents = (x) => /^(changed props|unchanged)/.test(x.detail);
  if (!sameContents(c.first) || !sameContents(c.second)) return null;
  if (c.first.perms && c.second.perms && c.first.perms !== c.second.perms) return null;
  if (c.first.size != null && c.second.size != null && c.first.size !== c.second.size) return null;
  const a = parseStamp(c.first.modified), b = parseStamp(c.second.modified);
  if (!a || !b || +a === +b) return null;
  return a < b ? "to_second" : "to_first";
}

/**
 * Rule: if only the date differs (and, for photos, the EXIF and XMP tags are
 * identical), keep the older date, assuming the newer one was changed by accident.
 * `m` is the metadata comparison for photos, or null for other files.
 */
function applyOlderDateRule(review, i, m) {
  const c = review.changes[i];
  const dir = dateOnlyConflict(c);
  if (!dir) return;
  let why;
  if (m) {
    const r = m.result;
    if (!r || r.first.error || r.second.error) return;           // couldn't check the tags
    if (!r.identical && r.differences.length) return;            // tags differ: leave it to the user
    why = "Suggested: keep the older date. The contents, EXIF and XMP are identical; only the modification time differs.";
  } else {
    why = "Suggested: keep the older date. The contents are identical; only the modification time differs.";
  }
  review.suggested[i] = dir;
  review.notes[i] = why;
  review.rule[i] = "older-date";
  if (!review.touched[i]) review.choice[i] = dir;
}

/** After a preview: compare tags for photo conflicts and apply the older-date rule. */
async function autoResolveConflicts(id, review) {
  const photos = [];
  review.changes.forEach((c, i) => {
    if (!c.conflict) return;
    if (canCompareMetadata(c)) photos.push(i);
    else applyOlderDateRule(review, i, null);
  });
  review.auto = { total: photos.length, done: 0 };
  const queue = [...photos];
  const worker = async () => {
    while (queue.length && S.reviews.get(id) === review) {
      const i = queue.shift();
      if (review.meta[i]?.result) { review.auto.done++; continue; }   // already compared by hand
      const m = await runMetadataCompare(id, review, i);
      applyPhotoRules(review, i, m);
      review.auto.done++;
      refreshReviewRow(id, review, i);
      const el = $("#auto-progress");
      if (el) el.outerHTML = autoProgressHtml(review);
    }
  };
  // A few at a time: each one may open an SSH connection.
  await Promise.all([worker(), worker(), worker()]);
}

function autoProgressHtml(review) {
  const a = review.auto;
  if (!a?.total) return `<span id="auto-progress"></span>`;
  if (a.done >= a.total) return `<span id="auto-progress" class="muted small">Photo tags compared for ${plural(a.total, "conflict")}.</span>`;
  return `<span id="auto-progress" class="small"><span class="outcome running"></span> Comparing photo tags for conflicts: ${a.done} of ${a.total}…</span>`;
}

/** The rows to show (in order) and what the list footer says. */
function reviewListPlan(review) {
  const info = {};
  const idx = visibleIndexes(review, info);
  const shown = idx.slice(0, review.limit ?? MAX_ROWS);
  const rest = idx.length - shown.length;
  const parts = [];
  if (!idx.length && !info.waiting) {
    parts.push(review.collapsed.size && !review.query.trim() && review.filter === "all"
      ? "Everything left is hidden: nothing else needs a look." : "Nothing matches.");
  }
  if (rest > 0) {
    parts.push(`Showing ${shown.length} of ${idx.length}.
      <button type="button" class="btn btn-sm" data-action="more-rows">Show ${Math.min(rest, MAX_ROWS)} more</button>
      ${rest > MAX_ROWS ? `<button type="button" class="btn btn-sm" data-action="all-rows">Show all ${idx.length}</button>` : ""}`);
  }
  if (info.waiting) {
    parts.push(`<span class="muted">${plural(info.waiting, "more photo")} still being compared. Each appears here
      once its tags are compared, unless it matches something you've hidden.</span>`);
  }
  return { shown, footer: parts.join(" ") };
}

function reviewListHtml(review) {
  const { shown, footer } = reviewListPlan(review);
  const rows = shown.map((i) => reviewRowHtml(review, i)).join("");
  return `<div class="changes" id="review-list">${rows}<div class="more" id="review-more" ${footer ? "" : "hidden"}>${footer}</div></div>`;
}

/**
 * Brings the list on screen in line with the plan without rebuilding it: rows
 * that left are removed, rows that now belong are inserted in order, and rows
 * that stay are untouched (so a click in progress on one isn't lost).
 * Batched: background comparisons finish many times a second.
 */
function scheduleListSync(review) {
  if (review.syncTimer) return;
  review.syncTimer = setTimeout(() => {
    review.syncTimer = null;
    if (S.reviews.get(S.view.id) !== review) return;
    syncReviewList(review);
  }, 300);
}

function syncReviewList(review) {
  const list = $("#review-list");
  const more = $("#review-more");
  if (!list || !more) return;
  const { shown, footer } = reviewListPlan(review);
  const want = new Set(shown);
  const existing = new Map();
  for (const el of list.querySelectorAll(":scope > .change")) {
    const i = Number(el.id.slice(4));
    if (want.has(i)) existing.set(i, el);
    else el.remove();
  }
  let prev = null;
  for (const i of shown) {
    let el = existing.get(i);
    if (!el) {
      const t = document.createElement("template");
      t.innerHTML = reviewRowHtml(review, i);
      el = t.content.firstElementChild;
      if (!el) continue;
    }
    const at = prev ? prev.nextElementSibling : list.firstElementChild;
    if (at !== el) list.insertBefore(el, at);
    prev = el;
  }
  if (more.innerHTML !== footer) more.innerHTML = footer;
  more.hidden = !footer;
  const info = $("#collapsed-info");
  const infoHtml = collapsedInfoHtml(review);
  if (info && info.outerHTML !== infoHtml) info.outerHTML = infoHtml;
}

function reviewPlanHtml(n) {
  const applying = n.to_second + n.to_first;
  return `<strong>${plural(applying, "change")}</strong> will be applied${n.skip ? `, ${n.skip} skipped` : ""}.
      ${n.destructive ? `<span class="warn">${plural(n.destructive, "item")} will be deleted or overwritten.</span>` : ""}`;
}

function reviewFootHtml(review) {
  const n = reviewCounts(review);
  const applying = n.to_second + n.to_first;
  return `<div class="review-foot" id="review-foot">
    <span class="plan" id="review-plan">${reviewPlanHtml(n)}</span>
    <button class="btn" data-action="cancel-review">Cancel</button>
    <button class="btn btn-primary" data-action="apply" id="review-apply" ${applying ? "" : "disabled"}>Apply ${plural(applying, "change")}</button>
  </div>`;
}

function reviewHtml(p, review) {
  if (review.error || !review.changes.length) {
    return `<section class="card activity" id="activity">
      <div class="card-head"><h2>${review.error ? "Couldn't check for changes" : "Review changes"}</h2>
        <div class="actions">
          ${review.error ? `<button class="btn" data-action="preview" data-id="${esc(p.id)}">Try again</button>` : ""}
          <button class="btn" data-action="cancel-review">Done</button></div></div>
      ${messagesHtml(review.messages)}
      ${review.error ? "" : inStepHtml()}
      ${rawHtml(review.raw, false)}
    </section>`;
  }
  const n = reviewCounts(review);
  const f = (key, label, count) =>
    `<button class="filter" data-action="filter" data-filter="${key}" aria-pressed="${review.filter === key}">${label}<span class="n">${count}</span></button>`;
  return `<section class="card activity" id="activity">
    <div class="card-head">
      <div class="activity-title"><h2>Review ${plural(n.all, "change")}</h2>
        ${n.conflicts ? `<span class="chip skipped">${plural(n.conflicts, "conflict")}</span>` : ""}</div>
      <span class="muted small">Nothing has been copied yet. Choose what happens to each item, then apply.</span>
    </div>
    <div class="toolbar">${autoProgressHtml(review)}
    </div>
    ${messagesHtml(review.messages)}
    <div class="toolbar">
      ${f("all", "All", n.all)}
      ${n.conflicts ? f("conflicts", "Conflicts", n.conflicts) : ""}
      ${f("to_second", "Keep first", n.to_second)}
      ${f("to_first", "Keep second", n.to_first)}
      ${f("skip", "Skipped", n.skip)}
      <span class="spacer"></span>
      <input type="text" class="search" id="review-search" placeholder="Filter by path" value="${esc(review.query)}" />
    </div>
    <div class="toolbar">
      <span class="muted small">For the items shown:</span>
      <button class="btn btn-sm" data-action="bulk" data-dir="suggested">Use suggestions</button>
      <button class="btn btn-sm" data-action="bulk" data-dir="to_second">Keep first for all</button>
      <button class="btn btn-sm" data-action="bulk" data-dir="skip">Skip all</button>
      <button class="btn btn-sm" data-action="bulk" data-dir="to_first">Keep second for all</button>
      <span class="spacer"></span>
      ${collapsedInfoHtml(review)}
    </div>
    ${reviewListHtml(review)}
    ${reviewFootHtml(review)}
  </section>`;
}

function refreshReview(all = false) {
  const review = S.reviews.get(S.view.id);
  if (!review) return;
  if (all) {
    const p = profileById(S.view.id);
    $("#activity").outerHTML = reviewHtml(p, review);
    return;
  }
  // Update the footer in place: replacing its buttons while background tag
  // comparisons finish would swallow clicks (mousedown and mouseup must land
  // on the same element).
  const n = reviewCounts(review);
  const applying = n.to_second + n.to_first;
  const plan = $("#review-plan");
  const html = reviewPlanHtml(n);
  if (plan && plan.innerHTML !== html) plan.innerHTML = html;
  const apply = $("#review-apply");
  if (apply) {
    apply.disabled = !applying;
    apply.textContent = `Apply ${plural(applying, "change")}`;
  }
  // Filter counts change too.
  document.querySelectorAll(".filter").forEach((b) => {
    const k = b.dataset.filter;
    const v = { all: n.all, conflicts: n.conflicts, to_second: n.to_second, to_first: n.to_first, skip: n.skip }[k];
    b.querySelector(".n").textContent = v;
  });
}

// ---------- edit & prefs ----------

function editView(p) {
  const isNew = !p.id;
  const policy = Object.entries(POLICIES)
    .map(([k, v]) => `<label class="choice"><input type="radio" name="conflict" value="${k}" ${p.conflict === k ? "checked" : ""} />
      <span><div class="t">${v.t}</div><div class="d">${v.d}</div></span></label>`)
    .join("");

  return `<div class="page-head">
    <div><h1>${isNew ? "New sync" : `Edit “${esc(p.name)}”`}</h1>
      <div class="subtitle">The conflict rule applies to “Sync now” and scheduled runs. With “Review changes” you decide each item yourself.</div></div>
  </div>
  <form id="edit-form" class="card" data-id="${esc(p.id)}">
    <div class="field">
      <label for="f-name">Name</label>
      <input type="text" id="f-name" value="${esc(p.name)}" placeholder="e.g. Documents ⇄ NAS" autocomplete="off" />
    </div>
    <div class="field">
      <label for="f-root1">First folder</label>
      <div class="with-button"><input type="text" id="f-root1" class="mono" value="${esc(p.root1)}" placeholder="/Users/me/Documents" />
        <button type="button" class="btn" data-action="browse" data-target="f-root1">Choose…</button></div>
    </div>
    <div class="field">
      <label for="f-root2">Second folder</label>
      <div class="with-button"><input type="text" id="f-root2" class="mono" value="${esc(p.root2)}" placeholder="/Volumes/Backup/Documents  or  ssh://user@host//home/me/Documents" />
        <button type="button" class="btn" data-action="browse" data-target="f-root2">Choose…</button></div>
      <div class="hint">For another machine, use <code>ssh://user@host//absolute/path</code>. It needs Unison installed (same version) and SSH key login, since scheduled runs can't type a password.</div>
    </div>
    <div class="field">
      <div class="label">When a file changed on both sides</div>
      <div class="choices">${policy}</div>
    </div>
    <div class="field">
      <label for="f-ignore">Ignore</label>
      <textarea id="f-ignore" class="mono" placeholder="Name .DS_Store">${esc(p.ignore.join("\n"))}</textarea>
      <div class="hint">One per line. A bare pattern like <code>*.tmp</code> matches file names anywhere. Use <code>Path some/folder</code> for a path relative to the sync root, or <code>Regex …</code>.</div>
    </div>
    <div class="grid-2">
      <label class="check"><input type="checkbox" id="f-times" ${p.preserve_times ? "checked" : ""} />
        <span><strong>Keep modification times</strong><div class="hint muted small">Needed for “Newest copy wins” to work well.</div></span></label>
      <label class="check"><input type="checkbox" id="f-fastcheck" ${p.fastcheck ? "checked" : ""} />
        <span><strong>Fast change detection</strong><div class="hint muted small">Trust size and timestamps instead of reading every file.</div></span></label>
    </div>
    <div class="field">
      <div class="label">Schedule</div>
      <div class="schedule-row">
        <label class="switch"><input type="checkbox" id="f-sched" ${p.schedule.enabled ? "checked" : ""} /><span class="track"></span> Sync every day</label>
        <span>at</span><input type="time" id="f-time" value="${timeStr(p.schedule)}" />
      </div>
    </div>
    <details class="field">
      <summary class="label" style="cursor:pointer">Advanced</summary>
      <label for="f-extra" class="small muted" style="display:block;margin:10px 0 6px">Extra Unison arguments</label>
      <input type="text" id="f-extra" class="mono" value="${esc(p.extra_args)}" placeholder="-perms 0 -sshargs '-p 2222'" />
    </details>
    <div class="actions">
      <button type="submit" class="btn btn-primary">${isNew ? "Create sync" : "Save changes"}</button>
      <button type="button" class="btn" data-action="cancel-edit">Cancel</button>
      ${isNew ? "" : `<span style="flex:1"></span><button type="button" class="btn btn-danger" data-action="delete" data-id="${esc(p.id)}">Delete sync</button>`}
    </div>
  </form>`;
}

function prefsView() {
  const u = S.snap.unison;
  return `<div class="page-head"><div><h1>Preferences</h1></div></div>
  <section class="card">
    <div class="card-head"><h2>Unison</h2></div>
    <div class="field">
      <label for="p-unison">Unison program</label>
      <div class="with-button">
        <input type="text" id="p-unison" class="mono" value="${esc(u.configured ?? "")}" placeholder="Auto-detect${u.path && !u.configured ? ` (found ${u.path})` : ""}" />
        <button class="btn" data-action="browse-unison">Choose…</button>
        <button class="btn" data-action="save-unison">Save</button>
      </div>
      <div class="hint">${u.path ? `Using <code>${esc(u.path)}</code> · ${esc(u.version ?? "unknown version")}` : "<span style='color:var(--bad)'>Not found.</span>"} Leave empty to auto-detect.</div>
    </div>
  </section>
  <section class="card">
    <div class="card-head"><h2>About this installation</h2><button class="btn btn-sm" data-action="open-data">Open data folder</button></div>
    <dl class="facts">
      <dt>Syntrix version</dt><dd>${esc(S.snap.app_version)}</dd>
      <dt>Scheduler</dt><dd>${esc(S.snap.scheduler)}</dd>
      <dt>Settings file</dt><dd class="mono">${esc(S.snap.config_file)}</dd>
      <dt>Logs &amp; history</dt><dd class="mono">${esc(S.snap.data_dir)}</dd>
    </dl>
    ${S.snap.platform === "macos" ? `<p class="muted small" style="margin-bottom:0">Syncing folders like Documents, Desktop or external drives on a schedule may need Full Disk Access for Syntrix (System Settings › Privacy &amp; Security).</p>` : ""}
  </section>`;
}

// ---------- actions ----------

function readForm(form) {
  const base = form.dataset.id ? profileById(form.dataset.id) : S.snap.new_profile;
  const [hh, mm] = ($("#f-time").value || "09:00").split(":").map(Number);
  return {
    ...base,
    name: $("#f-name").value,
    root1: $("#f-root1").value,
    root2: $("#f-root2").value,
    conflict: form.querySelector("input[name=conflict]:checked")?.value ?? "skip",
    ignore: $("#f-ignore").value.split("\n").map((l) => l.trim()).filter(Boolean),
    preserve_times: $("#f-times").checked,
    fastcheck: $("#f-fastcheck").checked,
    extra_args: $("#f-extra").value,
    schedule: { enabled: $("#f-sched").checked, hour: hh, minute: mm }
  };
}

async function saveProfile(profile) {
  const res = await call("save_profile", { profile });
  if (res.schedule_error) toast(`Saved, but the schedule couldn't be set: ${res.schedule_error}`, "error", 9000);
  await refresh();
  return res.profile;
}

async function start(id, cmd, args = {}) {
  S.reviews.delete(id);
  newRun(id, cmd === "preview_profile");
  render();
  try {
    await call(cmd, { id, ...args });
  } catch {
    S.runs.delete(id);
    render();
  }
}

async function showDetails(profileId, started) {
  const r = await call("get_run", { profileId, started });
  $("#log-title").textContent = `${r.profile_name} · ${fmtDate(r.started)} · ${TRIGGER[r.trigger] ?? r.trigger}`;
  const more = r.changes_total > r.changes.length ? `<p class="muted small">Showing ${r.changes.length} of ${r.changes_total} items; the raw log has them all.</p>` : "";
  $("#log-body").innerHTML = `
    <p><span class="chip ${r.status}">${STATUS[r.status]}</span> ${esc(r.summary)} <span class="muted">· took ${duration(r)}</span></p>
    ${messagesHtml(r.messages)}
    ${r.changes.length ? resultsListHtml(r.changes) : ""}
    ${more}
    ${r.log_path ? `<details class="raw" data-log="${esc(r.log_path)}" ${r.changes.length || r.messages.length ? "" : "open"}>
      <summary>Raw Unison output</summary><pre class="console">Loading…</pre></details>` : ""}`;
  const det = $("#log-body details[data-log]");
  const load = async () => {
    try { det.querySelector("pre").textContent = await invoke("read_log", { path: det.dataset.log }); }
    catch (e) { det.querySelector("pre").textContent = String(e); }
  };
  if (det) {
    if (det.open) load();
    else det.addEventListener("toggle", load, { once: true });
  }
  $("#log-dialog").showModal();
}

document.addEventListener("click", async (e) => {
  const el = e.target.closest("[data-action]");
  if (!el || el.tagName === "INPUT") return;
  const { action, id } = el.dataset;
  const review = S.reviews.get(S.view.id);
  switch (action) {
    case "select": S.view = { kind: "detail", id }; render(); break;
    case "new": S.view = { kind: "edit", id: null }; render(); $("#f-name")?.focus(); break;
    case "edit": S.view = { kind: "edit", id }; render(); break;
    case "prefs": S.view = { kind: "prefs" }; render(); break;
    case "cancel-edit": S.view = { kind: "detail", id: S.view.id ?? profiles()[0]?.id ?? null }; render(); break;
    case "run": start(id, "run_profile"); break;
    case "preview": start(id, "preview_profile"); break;
    case "stop": {
      const run = S.runs.get(id);
      if (run) { run.stopping = true; render(); }
      try { await call("cancel_run", { id }); }
      catch { if (run) { run.stopping = false; render(); } }
      break;
    }
    case "dismiss": S.runs.delete(id); render(); break;
    case "details": showDetails(id, el.dataset.started); break;
    case "close-log": $("#log-dialog").close(); break;
    case "open-data": call("open_data_folder"); break;

    case "choose": {
      const i = Number(el.dataset.i);
      review.choice[i] = el.dataset.dir;
      review.touched[i] = true;
      $(`#row-${i}`).outerHTML = reviewRowHtml(review, i);
      refreshReview();
      scheduleListSync(review);
      break;
    }
    case "compare-meta": compareMetadata(Number(el.dataset.i)); break;
    case "kw": {
      const i = Number(el.dataset.i);
      const pick = el.dataset.pick;
      const k = keywordClash(review.changes[i], review.meta[i]);
      setKeywordPick(review, i, pick);
      review.kwByHand[i] = true;
      delete review.kwFrom[i];
      // Every other photo with the same discrepancy follows this choice.
      const sig = clashSignature(k);
      const kept = pick === "first" ? k.onlyFirst : k.onlySecond;
      review.kwDecisions.set(sig, { keep: pick === "both" ? "both" : keywordSetKey(kept), from: review.changes[i].path });
      const changed = [i];
      review.changes.forEach((c, j) => {
        if (j === i) return;
        const kj = keywordClash(c, review.meta[j]);
        if (kj && clashSignature(kj) === sig && followKeywordDecision(review, j)) changed.push(j);
      });
      for (const j of changed) {
        const row = $(`#row-${j}`);
        if (row) row.outerHTML = reviewRowHtml(review, j);
      }
      scheduleListSync(review);
      if (changed.length > 1) toast(`Applied to ${plural(changed.length - 1, "other photo")} with the same keyword difference.`);
      refreshReview();
      break;
    }
    case "fold": {
      // Hides this row and every row like it; the rows after them move up.
      const i = Number(el.dataset.i);
      const spread = spreadOneSidedDecision(review, i);
      review.collapsed.add(ruleKey(review, i));
      syncReviewList(review);
      if (spread) {
        refreshReview();
        toast(`${choiceLabels(review.changes[i])[review.choice[i]] ?? "Skip"}: also set for ${plural(spread, "other change")} like it, now hidden too.`);
      }
      break;
    }
    case "unfold-all":
      review.collapsed.clear();
      syncReviewList(review);
      break;
    case "more-rows":
      review.limit = (review.limit ?? MAX_ROWS) + MAX_ROWS;
      syncReviewList(review);
      break;
    case "all-rows":
      review.limit = Infinity;
      syncReviewList(review);
      break;
    case "bulk": {
      for (const i of visibleIndexes(review)) {
        if (el.dataset.dir === "suggested") {
          review.choice[i] = review.suggested[i];
          delete review.touched[i];
        } else {
          review.choice[i] = el.dataset.dir;
          review.touched[i] = true;
        }
      }
      refreshReview(true);
      break;
    }
    case "filter": review.filter = el.dataset.filter; refreshReview(true); break;
    case "cancel-review": S.reviews.delete(S.view.id); render(); break;
    case "apply": {
      const n = reviewCounts(review);
      if (n.destructive) {
        const ok = await dialog.ask(
          `${plural(n.destructive, "item")} will be deleted or overwritten. Apply ${plural(n.to_first + n.to_second, "change")}?`,
          { title: "Apply changes", kind: "warning", okLabel: "Apply", cancelLabel: "Go back" });
        if (!ok) return;
      }
      const choices = review.changes
        .map((c, i) => {
          const choice = { path: c.path, direction: review.choice[i] };
          if (keywordPick(review, i) === "both") choice.keywords = keywordClash(c, review.meta[i]).both;
          return choice;
        })
        .filter((c) => c.direction !== "skip");
      start(S.view.id, "apply_changes", { choices });
      break;
    }

    case "browse": {
      const dir = await dialog.open({ directory: true, multiple: false });
      if (dir) $(`#${el.dataset.target}`).value = dir;
      break;
    }
    case "browse-unison": {
      const file = await dialog.open({ directory: false, multiple: false });
      if (file) $("#p-unison").value = file;
      break;
    }
    case "save-unison":
      await call("set_unison_path", { path: $("#p-unison").value || null });
      await refresh(); render(); toast("Unison location saved.");
      break;
    case "delete": {
      const p = profileById(id);
      const ok = await dialog.ask(`Delete “${p.name}”? Its schedule is removed too. Your files are not touched.`, { title: "Delete sync", kind: "warning" });
      if (!ok) return;
      await call("delete_profile", { id });
      S.runs.delete(id);
      S.reviews.delete(id);
      await refresh();
      S.view = { kind: "detail", id: profiles()[0]?.id ?? null };
      render();
      toast("Sync deleted.");
      break;
    }
  }
});

document.addEventListener("input", (e) => {
  if (e.target.id !== "review-search") return;
  const review = S.reviews.get(S.view.id);
  review.query = e.target.value;
  $("#review-list").outerHTML = reviewListHtml(review);
});

// Remember whether the raw output is expanded across re-renders.
document.addEventListener("toggle", (e) => {
  if (!e.target.matches?.("details[data-raw]")) return;
  const run = S.runs.get(S.view.id);
  if (run) run.rawOpen = e.target.open;
  if (e.target.open) scrollRaw();
}, true);

document.addEventListener("change", async (e) => {
  if (e.target.dataset.action !== "sched") return;
  const p = profileById(e.target.dataset.id);
  const [hh, mm] = ($("#sched-time").value || timeStr(p.schedule)).split(":").map(Number);
  const enabled = $("#sched-enabled").checked;
  try {
    await saveProfile({ ...p, schedule: { enabled, hour: hh, minute: mm } });
    toast(enabled ? `Will sync daily at ${pad(hh)}:${pad(mm)}.` : "Daily sync turned off.");
  } catch { /* toast already shown */ }
  render();
});

document.addEventListener("submit", async (e) => {
  if (e.target.id !== "edit-form") return;
  e.preventDefault();
  try {
    const saved = await saveProfile(readForm(e.target));
    S.view = { kind: "detail", id: saved.id };
    render();
    toast("Saved.");
  } catch { /* toast already shown */ }
});

// ---------- events from the backend ----------

listen("sync-output", ({ payload }) => {
  const run = S.runs.get(payload.profile_id);
  if (!run) return;
  run.raw.push(payload.line);
  if (run.raw.length > MAX_RAW_LINES) run.raw.splice(0, run.raw.length - MAX_RAW_LINES);
  if (run.rawOpen) renderActivitySoon(payload.profile_id);
});

listen("sync-event", ({ payload }) => {
  const { profile_id: id, event } = payload;
  const run = S.runs.get(id) ?? newRun(id, payload.preview);
  switch (event.type) {
    case "phase": run.phase = event.phase; break;
    case "message": run.messages.push(event.message); break;
    case "change": {
      const i = run.index.get(event.change.path);
      if (i == null) {
        run.index.set(event.change.path, run.changes.length);
        run.changes.push(event.change);
      } else {
        run.changes[i] = event.change;
      }
      break;
    }
    case "update": {
      const i = run.index.get(event.path);
      if (i != null) Object.assign(run.changes[i], { outcome: event.outcome, reason: event.reason });
      break;
    }
  }
  renderActivitySoon(id);
});

listen("sync-finished", async ({ payload }) => {
  const { preview, record } = payload;
  const id = record.profile_id;
  const run = S.runs.get(id) ?? newRun(id, preview);
  if (preview) {
    S.runs.delete(id);
    if (record.status !== "cancelled") {
      const review = {
        changes: record.changes,
        choice: record.changes.map((c) => c.direction),
        suggested: record.changes.map((c) => c.direction),
        touched: {},   // rows the user chose by hand: never overridden
        notes: {},     // why Syntrix changed a row's suggestion
        rule: {},      // which of Syntrix's rules made that suggestion
        firstSync: record.first_sync,   // Unison has no archive yet: one-sided items may be new or deleted
        kw: {},        // "both": merge both copies' keywords into the kept copy
        kwByHand: {},  // rows whose keyword option the user picked on that row
        kwFrom: {},    // rows following another row's keyword choice: that row's path
        kwDecisions: new Map(),   // clash signature -> { keep: "both" | keyword set, from: path }
        collapsed: new Set(),   // rule keys whose rows have their details hidden
        meta: {},
        messages: record.messages,
        error: record.status === "failed",
        raw: run.raw,
        filter: "all",
        query: ""
      };
      S.reviews.set(id, review);
      autoResolveConflicts(id, review);
    }
  } else {
    Object.assign(run, { record, changes: record.changes, messages: record.messages });
    const kind = record.status === "failed" ? "error" : "info";
    if (S.view.kind !== "detail" || S.view.id !== id) toast(`${record.profile_name}: ${STATUS[record.status]}. ${record.summary}`, kind, 7000);
  }
  await refresh();
  if (S.view.kind === "detail") render(); else renderSidebar();
});

// Pick up runs started by the OS scheduler while the window is open.
async function poll() {
  const before = JSON.stringify([S.snap?.running, S.history[0]?.started]);
  try { await refresh(); } catch { return; }
  const after = JSON.stringify([S.snap.running, S.history[0]?.started]);
  if (before !== after) {
    // Don't disturb a review in progress.
    if (S.view.kind === "detail" && !S.reviews.has(S.view.id)) render(); else renderSidebar();
  }
}
setInterval(poll, 15000);
window.addEventListener("focus", poll);

(async () => {
  await refresh();
  S.view = { kind: "detail", id: profiles()[0]?.id ?? null };
  render();
})();
