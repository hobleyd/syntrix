"use strict";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const dialog = window.__TAURI__.dialog;

const MAX_LIVE_LINES = 3000;

const S = {
  snap: null,          // state snapshot from the backend
  history: [],         // all runs, newest first
  view: { kind: "detail", id: null },
  live: new Map(),     // profile id -> output lines of the latest run from this window
  localRuns: new Set() // profile ids started from this window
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
  skipped: "Conflicts skipped",
  partial: "Some failures",
  failed: "Failed",
  cancelled: "Cancelled"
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
const isRunning = (id) => S.snap?.running.includes(id) || S.localRuns.has(id);
const lastRun = (id) => S.history.find((r) => r.profile_id === id);
const timeStr = (s) => `${pad(s.hour)}:${pad(s.minute)}`;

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
  const isToday = next.toDateString() === now.toDateString();
  return `${isToday ? "today" : "tomorrow"} at ${timeStr(schedule)}`;
}

function shortPath(p) {
  const parts = p.replace(/[\\/]+$/, "").split(/[\\/]/);
  return parts[parts.length - 1] || p;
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

// ---------- rendering ----------

function renderSidebar() {
  $("#profile-list").innerHTML = profiles()
    .map((p) => {
      const last = lastRun(p.id);
      const dot = isRunning(p.id) ? "running" : last?.status ?? "";
      const sub = isRunning(p.id) ? "Syncing…" : p.schedule.enabled ? `Daily at ${timeStr(p.schedule)}` : "Manual only";
      const active = (S.view.kind === "detail" || S.view.kind === "edit") && S.view.id === p.id;
      return `<button class="profile-item ${active ? "active" : ""}" data-action="select" data-id="${esc(p.id)}">
        <span class="dot ${dot}"></span>
        <span><div class="name">${esc(p.name)}</div><div class="sub">${sub}</div></span>
      </button>`;
    })
    .join("");

  const u = S.snap.unison;
  const el = $("#unison-status");
  el.classList.toggle("missing", !u.path);
  el.textContent = u.path ? u.version || "Unison found" : "Unison not found";
}

function render() {
  if (!S.snap) return;
  renderSidebar();
  const main = $("#main");
  if (S.view.kind === "prefs") main.innerHTML = prefsView();
  else if (S.view.kind === "edit") main.innerHTML = editView(S.view.id ? profileById(S.view.id) : S.snap.new_profile);
  else if (!S.view.id) main.innerHTML = emptyView();
  else {
    main.innerHTML = detailView(profileById(S.view.id));
    const con = $("#live-console");
    if (con) con.scrollTop = con.scrollHeight;
  }
}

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
       choose how conflicts are handled, and let it sync every day.</p>
    <button class="btn btn-primary" data-action="new">Create your first sync</button>
  </div>`;
}

function detailView(p) {
  const running = isRunning(p.id);
  const runs = S.history.filter((r) => r.profile_id === p.id).slice(0, 25);
  const live = S.live.get(p.id);
  const canStop = S.localRuns.has(p.id);

  return `${unisonBanner()}
  <div class="page-head">
    <div>
      <h1>${esc(p.name)}</h1>
      <div class="subtitle">${running ? "Syncing now…" : lastRun(p.id) ? `Last synced ${fmtDate(lastRun(p.id).finished)} · ${STATUS[lastRun(p.id).status]}` : "Never synced"}</div>
    </div>
    <div class="actions">
      ${running
        ? `<button class="btn" data-action="stop" data-id="${esc(p.id)}" ${canStop ? "" : "disabled title='Started by the scheduler'"}>Stop</button>`
        : `<button class="btn btn-primary" data-action="run" data-id="${esc(p.id)}" ${S.snap.unison.path ? "" : "disabled"}>Sync now</button>`}
      <button class="btn" data-action="edit" data-id="${esc(p.id)}">Edit</button>
    </div>
  </div>

  <section class="card">
    <div class="roots">
      <div class="root"><div class="label">First folder</div><div class="path mono">${esc(p.root1)}</div></div>
      <div class="arrows" aria-label="kept in sync with">⇄</div>
      <div class="root"><div class="label">Second folder</div><div class="path mono">${esc(p.root2)}</div></div>
    </div>
    <div class="policy">Conflicts: <strong>${POLICIES[p.conflict].t}</strong>${p.ignore.length ? ` · Ignoring ${p.ignore.length} pattern${p.ignore.length > 1 ? "s" : ""}` : ""}</div>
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
      <span class="muted small">${p.schedule.enabled ? `Next run ${nextRun(p.schedule)}. Runs even when Syntrix is closed; if the computer is asleep, it runs when it wakes.` : "Off: this sync only runs when you click Sync now."}</span>
    </div>
  </section>

  ${live || running ? `<section class="card">
    <div class="card-head"><h2>${running ? "Live output" : "Output from last run"}</h2>
      ${!running && live ? `<button class="btn btn-sm" data-action="clear-live" data-id="${esc(p.id)}">Clear</button>` : ""}</div>
    <pre class="console" id="live-console">${live ? esc(live.join("\n")) : "Started by the scheduler. The log will appear in the history below when it finishes."}</pre>
  </section>` : ""}

  <section class="card">
    <div class="card-head"><h2>History</h2></div>
    ${runs.length ? `<table>
      <thead><tr><th>When</th><th>Result</th><th>Summary</th><th>Took</th><th></th></tr></thead>
      <tbody>${runs.map((r) => `<tr>
        <td>${fmtDate(r.started)}<div class="muted small">${r.trigger === "scheduled" ? "Scheduled" : "Manual"}</div></td>
        <td><span class="chip ${r.status}">${STATUS[r.status]}</span></td>
        <td class="summary" title="${esc(r.summary)}">${esc(r.summary)}</td>
        <td class="muted">${duration(r)}</td>
        <td>${r.log_path ? `<button class="btn btn-sm" data-action="log" data-path="${esc(r.log_path)}" data-title="${esc(`${p.name} · ${fmtDate(r.started)}`)}">Log</button>` : ""}</td>
      </tr>`).join("")}</tbody></table>`
      : `<p class="muted">No runs yet.</p>`}
  </section>`;
}

function editView(p) {
  const isNew = !p.id;
  const policy = Object.entries(POLICIES)
    .map(([k, v]) => `<label class="choice"><input type="radio" name="conflict" value="${k}" ${p.conflict === k ? "checked" : ""} />
      <span><div class="t">${v.t}</div><div class="d">${v.d}</div></span></label>`)
    .join("");

  return `<div class="page-head">
    <div><h1>${isNew ? "New sync" : `Edit “${esc(p.name)}”`}</h1>
      <div class="subtitle">Syntrix runs Unison non-interactively, so pick how conflicts are handled up front.</div></div>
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

async function runProfile(id) {
  S.live.set(id, []);
  S.localRuns.add(id);
  render();
  try {
    await call("run_profile", { id });
  } catch {
    S.localRuns.delete(id);
    S.live.delete(id);
    render();
  }
}

async function showLog(path, title) {
  const text = await call("read_log", { path });
  $("#log-title").textContent = title;
  $("#log-body").textContent = text;
  $("#log-dialog").showModal();
}

document.addEventListener("click", async (e) => {
  const el = e.target.closest("[data-action]");
  if (!el || el.tagName === "INPUT") return;
  const { action, id } = el.dataset;
  switch (action) {
    case "select": S.view = { kind: "detail", id }; render(); break;
    case "new": S.view = { kind: "edit", id: null }; render(); $("#f-name")?.focus(); break;
    case "edit": S.view = { kind: "edit", id }; render(); break;
    case "prefs": S.view = { kind: "prefs" }; render(); break;
    case "cancel-edit": S.view = { kind: "detail", id: S.view.id ?? profiles()[0]?.id ?? null }; render(); break;
    case "run": runProfile(id); break;
    case "stop": call("cancel_run", { id }); break;
    case "clear-live": S.live.delete(id); render(); break;
    case "log": showLog(el.dataset.path, el.dataset.title); break;
    case "close-log": $("#log-dialog").close(); break;
    case "open-data": call("open_data_folder"); break;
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
      S.live.delete(id);
      await refresh();
      S.view = { kind: "detail", id: profiles()[0]?.id ?? null };
      render();
      toast("Sync deleted.");
      break;
    }
  }
});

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
  const lines = S.live.get(payload.profile_id) ?? [];
  lines.push(payload.line);
  if (lines.length > MAX_LIVE_LINES) lines.splice(0, lines.length - MAX_LIVE_LINES);
  S.live.set(payload.profile_id, lines);
  const con = $("#live-console");
  if (con && S.view.kind === "detail" && S.view.id === payload.profile_id) {
    const atBottom = con.scrollTop + con.clientHeight >= con.scrollHeight - 30;
    con.textContent = lines.join("\n");
    if (atBottom) con.scrollTop = con.scrollHeight;
  }
});

listen("sync-finished", async ({ payload }) => {
  S.localRuns.delete(payload.profile_id);
  await refresh();
  if (S.view.kind === "detail") render(); else renderSidebar();
  const kind = payload.status === "failed" ? "error" : "info";
  toast(`${payload.profile_name}: ${STATUS[payload.status]}. ${payload.summary}`, kind, 7000);
});

// Pick up runs started by the OS scheduler while the window is open.
async function poll() {
  const before = JSON.stringify([S.snap?.running, S.history[0]?.started]);
  try { await refresh(); } catch { return; }
  const after = JSON.stringify([S.snap.running, S.history[0]?.started]);
  if (before !== after) {
    if (S.view.kind === "detail") render(); else renderSidebar();
  }
}
setInterval(poll, 15000);
window.addEventListener("focus", poll);

(async () => {
  await refresh();
  S.view = { kind: "detail", id: profiles()[0]?.id ?? null };
  render();
})();
