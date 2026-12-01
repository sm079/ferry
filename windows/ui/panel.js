// The tray panel: routes, the sync in progress, pairing codes and recent history.
const app = document.getElementById("app");
const icons = {
  gear: '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z"/></svg>',
  wifi: '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M5 12.5a10 10 0 0 1 14 0"/><path d="M8.5 16a5 5 0 0 1 7 0"/><path d="M2 9a15 15 0 0 1 20 0"/><circle cx="12" cy="19.5" r="1" fill="currentColor"/></svg>',
  cable: '<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9 2v5M15 2v5M6 7h12v4a6 6 0 0 1-12 0z"/><path d="M12 17v5"/></svg>',
};
const fileMarks = { to_phone: "↓", to_pc: "↑", updated: "⇄", conflict: "⧉", moved: "→", deleted: "✕" };

let status = null;
let history = [];
let showAll = false;
const open = new Set();
let error = "";

function routeTiles(s) {
  const pairing = s.pairing;
  let wifiDot = "", wifiSub = "Not seen yet";
  if (pairing) {
    wifiDot = "orange";
    wifiSub = `${pairing.phone || "iPhone"} · not paired`;
  } else if (s.wifi) {
    const recent = Date.now() / 1000 - s.wifi.seen < 600;
    wifiDot = recent ? "green" : "";
    wifiSub = `${s.wifi.phone} · seen ${ago(s.wifi.seen)}`;
  }
  const c = s.cable || {};
  const phone = c.phone || "iPhone";
  const cable = {
    none: ["", "Not plugged in"],
    plugged: ["green", c.phone ? `${phone} · plugged in` : "Plugged in"],
    syncing: ["blue", `${phone} · syncing`],
    no_service: ["orange", "Needs the Apple Devices app"],
    problem: ["orange", `${phone} · couldn't sync`],
    off: ["", "Turned off in Settings"],
  }[c.state] || ["", "Not plugged in"];
  return `<div class="routes">
    <div class="route"><div class="top"><span class="dot ${wifiDot}"></span>Wi-Fi</div><div class="sub">${esc(wifiSub)}</div></div>
    <div class="route" title="${esc(c.problem || "")}"><div class="top"><span class="dot ${cable[0]}"></span>Cable</div><div class="sub">${esc(cable[1])}</div></div>
  </div>`;
}

function nowCard(s) {
  if (s.paused) {
    return `<div class="card"><div class="title"><span class="dot"></span> Paused</div>
      <div class="meta">Syncing is paused until you turn it back on</div>
      <div class="btns"><button class="btn" data-do="resume">Resume</button></div></div>`;
  }
  const n = s.now;
  if (n) {
    const pct = n.bytes ? Math.round(100 * n.bytes_done / n.bytes) : 0;
    let meta = `${Math.min(n.files_done + 1, n.files)} of ${plural(n.files, "file")} · ${size(n.bytes_done)} of ${size(n.bytes)}`;
    if (n.speed > 0) meta += ` · ${timeLeft((n.bytes - n.bytes_done) / n.speed)}`;
    const cur = n.current
      ? `<div class="file"><span>${n.current.direction === "down" ? "↓" : "↑"} ${esc(n.current.path)}</span><span>${size(n.current.done)} of ${size(n.current.size)}</span></div>`
      : "";
    return `<div class="card"><div class="title"><span class="dot blue"></span> Syncing with ${esc(n.phone)} ${routeWords(n.route)}</div>
      <div class="meta">${meta}</div><div class="bar"><i style="width:${pct}%"></i></div>${cur}
      <div class="btns"><button class="btn" data-do="pause">⏸ Pause</button></div></div>`;
  }
  const files = `${plural(s.files || 0, "file")} · ${size(s.bytes || 0)}`;
  const last = s.last ? `Last synced ${ago(s.last.when)} ${routeWords(s.last.route)} · ` : "";
  return `<div class="card"><div class="title"><span class="tick">✓</span> Up to date</div><div class="meta">${last}${files}</div></div>`;
}

function historyList() {
  if (!history.length) return `<div class="empty">Nothing synced yet.</div>`;
  return history.slice(0, showAll ? history.length : 4).map((h, i) => {
    const failed = h.summary && h.summary.failed;
    const files = open.has(i) && h.files && h.files.length
      ? `<div class="files">${h.files.map(f => `${fileMarks[f.op] || "•"} ${esc(f.path)}${f.to ? " → " + esc(f.to) : ""}`).join("<br>")}${h.more_files ? `<br>and ${h.more_files} more` : ""}</div>`
      : "";
    const title = failed && !describe({ ...h.summary, failed: 0 })
      ? `${plural(failed, "file")} couldn't be synced`
      : `Synced ${routeWords(h.route)}`;
    return `<div class="h" data-entry="${i}">
      <div class="ico ${failed ? "warn" : ""}">${failed ? "!" : (h.route === "cable" ? icons.cable : icons.wifi)}</div>
      <div class="body"><div class="t">${esc(title)}</div><div class="d">${esc(describe(h.summary))}</div>${files}</div>
      <div class="when">${clock(h.when)}</div></div>`;
  }).join("");
}

function header(s) {
  const folder = s && s.folder
    ? `<div class="folder">📁 <span data-do="folder" title="${esc(s.folder)}">${esc(s.folder)}</span></div>` : "";
  return `<div class="head"><img class="logo" src="logo.png" alt="">
    <div><div class="name">Ferry</div>${folder}</div>
    <button class="iconbtn" data-do="settings" title="Settings">${icons.gear}</button></div>`;
}

function render() {
  const s = status || { server: "starting" };
  let body;
  if (s.server === "no_folder") {
    body = `<div class="setup"><div class="q">Choose the folder Ferry syncs</div>
      <div class="s">Ferry keeps a folder on this PC the same as Pages › Ferry on your iPhone. Any folder will do.</div>
      <button class="btn primary" data-do="choose">Choose folder…</button>${error ? `<div class="error">${esc(error)}</div>` : ""}</div>`;
  } else if (s.server !== "running") {
    const msg = s.server === "starting" ? "Starting…" : (s.error || "Ferry's sync isn't running");
    body = `<div class="setup"><div class="q">${esc(msg)}</div></div>`;
  } else if (s.pairing) {
    body = `<div class="pair"><div class="q">${esc(s.pairing.phone || "An iPhone")} wants to sync with this PC</div>
      <div class="s">Type this code in Ferry on the iPhone.</div>
      <div class="code">${s.pairing.code.slice(0, 3)} ${s.pairing.code.slice(3)}</div>
      <div class="expires">Expires in ${Math.floor(s.pairing.expires_in / 60)}:${String(s.pairing.expires_in % 60).padStart(2, "0")}</div></div>
      ${routeTiles(s)}<div style="height:14px"></div>`;
  } else {
    body = `${routeTiles(s)}${nowCard(s)}
      <div class="section"><span>Recent</span>${history.length > 4 ? `<span class="link" data-do="all">${showAll ? "Show less" : "See all"}</span>` : ""}</div>
      <div class="history">${historyList()}</div>
      <div class="foot"><button class="btn" data-do="folder">Open folder</button>
        <button class="btn" data-do="${s.paused ? "resume" : "pause"}">${s.paused ? "Resume syncing" : "Pause syncing"}</button></div>`;
  }
  app.innerHTML = header(s) + body;
  fit();
}

let lastHeight = 0;
function fit() {
  const h = Math.ceil(app.getBoundingClientRect().height) + 2;
  if (Math.abs(h - lastHeight) > 1) {
    lastHeight = h;
    invoke("fit_panel", { height: h });
  }
}

async function refresh() {
  try {
    status = await invoke("status");
    if (status.server === "running") history = (await invoke("history", { limit: showAll ? 50 : 5 })).history || [];
  } catch (e) {
    status = { server: "stopped", error: String(e) };
  }
  render();
}

app.addEventListener("click", async e => {
  const entry = e.target.closest("[data-entry]");
  const action = e.target.closest("[data-do]");
  if (action) {
    const what = action.dataset.do;
    try {
      if (what === "settings") await invoke("open_settings");
      else if (what === "folder") await invoke("open_folder");
      else if (what === "pause" || what === "resume") await invoke("change_settings", { changes: { paused: what === "pause" } });
      else if (what === "all") { showAll = !showAll; }
      else if (what === "choose") { error = ""; await invoke("choose_folder"); }
    } catch (err) {
      error = String(err);
    }
    refresh();
  } else if (entry) {
    const i = Number(entry.dataset.entry);
    open.has(i) ? open.delete(i) : open.add(i);
    render();
  }
});
document.addEventListener("keydown", e => { if (e.key === "Escape") invoke("hide_panel"); });

// called by the app each time the panel opens
window.ferryShown = () => { open.clear(); showAll = false; refresh(); };
setInterval(() => { if (document.visibilityState === "visible") refresh(); }, 1000);
refresh();
