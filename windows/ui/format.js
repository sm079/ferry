// Shared wording and number formatting for the panel and Settings.
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);

function size(bytes) {
  if (bytes == null) return "";
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let n = bytes, i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1000; i++; }
  if (i === 0) return `${n} ${n === 1 ? "byte" : "bytes"}`;
  return `${n >= 100 || Number.isInteger(n) ? Math.round(n) : n.toFixed(1)} ${units[i]}`;
}

function plural(n, one, many) { return `${n} ${n === 1 ? one : (many || one + "s")}`; }

/** "2 min ago" from seconds since the epoch, or an ISO date. */
function ago(when) {
  const t = typeof when === "number" ? when * 1000 : Date.parse(when);
  const s = Math.max(0, (Date.now() - t) / 1000);
  if (s < 45) return "just now";
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} days ago`;
}

/** "16:27", "Yesterday" or "28 Nov" for a history entry. */
function clock(iso) {
  const d = new Date(iso), now = new Date();
  const day = x => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const diff = (day(now) - day(d)) / 86400000;
  if (diff === 0) return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  if (diff === 1) return "Yesterday";
  return d.toLocaleDateString([], { day: "numeric", month: "short" });
}

function timeLeft(seconds) {
  if (seconds < 60) return "less than a minute left";
  const m = Math.round(seconds / 60);
  if (m < 60) return `about ${m} min left`;
  return `about ${(m / 60).toFixed(1)} h left`;
}

/** The same words as the old notifications: "1 to iPhone, 2 deleted". */
function describe(summary) {
  const parts = [];
  for (const [key, label] of [["to_phone", "to iPhone"], ["to_pc", "to PC"], ["updated", "updated"],
                              ["conflicts", "kept both"], ["moved", "moved"], ["deleted", "deleted"]]) {
    if (summary && summary[key]) parts.push(`${summary[key]} ${label}`);
  }
  if (summary && summary.failed) parts.push(`${summary.failed} failed`);
  return parts.join(", ");
}

const routeWords = route => route === "cable" ? "over the cable" : "over Wi-Fi";

function esc(text) {
  return String(text ?? "").replace(/[&<>"]/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));
}

// keep the webview from acting like a browser
document.addEventListener("contextmenu", e => e.preventDefault());
document.addEventListener("keydown", e => {
  if (e.key === "F5" || (e.ctrlKey && ["r", "p", "f", "+", "-", "="].includes(e.key.toLowerCase()))) e.preventDefault();
});
