// Settings: the synced folder, start-up, cable, notifications and paired phones.
const $ = id => document.getElementById(id);
let confirming = null;  // the phone whose Forget was clicked once

function showError(id, text) {
  $(id).hidden = !text;
  $(id).textContent = text || "";
}

function phoneRows(devices) {
  if (!devices || !devices.length) return `<div class="empty">No iPhone is paired yet. Open Ferry on the iPhone to pair.</div>`;
  return devices.map(d => {
    const paired = d.paired ? new Date(d.paired).toLocaleDateString([], { day: "numeric", month: "short", year: "numeric" }) : "";
    const seen = d.seen ? ` · last synced ${ago(d.seen)}` : "";
    const sure = confirming === d.id;
    return `<div class="setting"><div class="l">${esc(d.name)}<div class="d">Paired ${esc(paired)}${seen}</div></div>
      <button class="btn ${sure ? "primary" : ""}" data-forget="${esc(d.id)}">${sure ? "Forget?" : "Forget"}</button></div>`;
  }).join("");
}

async function load() {
  let s;
  try {
    s = await invoke("status");
  } catch (e) {
    showError("error", String(e));
    return;
  }
  const running = s.server === "running";
  $("folder").textContent = s.folder
    ? `${s.folder} · ${plural(s.files || 0, "file")} · ${size(s.bytes || 0)}`
    : (s.server === "no_folder" ? "None chosen yet" : "…");
  for (const id of ["cable", "notifications"]) $(id).disabled = !running;
  if (running) {
    $("cable").checked = s.cable_enabled;
    $("notifications").value = s.notifications || "needed";
  }
  $("phones").innerHTML = running ? phoneRows(s.devices) : "";
  $("login").checked = await invoke("login_item");
  showError("error", running ? "" : (s.error || ""));
}

$("change").addEventListener("click", async () => {
  showError("folder-error", "");
  try {
    await invoke("choose_folder");
  } catch (e) {
    showError("folder-error", String(e));
  }
  setTimeout(load, 1500);
});
$("login").addEventListener("change", async e => {
  try {
    e.target.checked = await invoke("set_login_item", { on: e.target.checked });
  } catch (err) {
    showError("error", String(err));
    e.target.checked = !e.target.checked;
  }
});
$("cable").addEventListener("change", e => change({ cable: e.target.checked }));
$("notifications").addEventListener("change", e => change({ notifications: e.target.value }));
$("phones").addEventListener("click", async e => {
  const button = e.target.closest("[data-forget]");
  if (!button) return;
  const id = button.dataset.forget;
  if (confirming !== id) {
    confirming = id;
  } else {
    confirming = null;
    try { await invoke("forget_phone", { deviceId: id }); } catch (err) { showError("error", String(err)); }
  }
  load();
});

async function change(changes) {
  try {
    await invoke("change_settings", { changes });
    showError("error", "");
  } catch (e) {
    showError("error", String(e));
  }
  load();
}

window.ferryShown = () => { confirming = null; load(); };
load();
