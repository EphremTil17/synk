import { api } from "./api.js";
import { createHomeView } from "./views/home.js";
import { createPairingModal } from "./views/pairing_modal.js";
import { createSettingsView } from "./views/settings.js";

const viewRoot = document.getElementById("view-root");
const statusDot = document.getElementById("status-dot");
const titlebar = document.querySelector(".titlebar");
const toast = document.getElementById("toast");

viewRoot?.addEventListener("scroll", () => {
  titlebar?.classList.toggle("scrolled", viewRoot.scrollTop > 4);
});

document.getElementById("btn-minimize")?.addEventListener("click", () => api.minimizeWindow());
document.getElementById("btn-close")?.addEventListener("click", () => api.closeToTray());

// Countdowns are anchored to the moment a snapshot arrived; the 1 s timer below only runs while one is active.
const deadlines = { pairingMode: null, pending: null };
const remaining = (deadline) => (deadline === null ? null : Math.max(0, Math.ceil((deadline - Date.now()) / 1000)));
const countdowns = {
  pairingMode: () => remaining(deadlines.pairingMode),
  pending: () => remaining(deadlines.pending),
};
const toDeadline = (secs) => (Number.isFinite(secs) ? Date.now() + secs * 1000 : null);

let ticker = null;

// The ticker only counts down the displayed seconds. The daemon closes pairing when its timer fires and
// pushes the new state; the UI never asks for it.
function tick() {
  view.tick();
  modal.tick();
  for (const key of Object.keys(deadlines)) {
    if (deadlines[key] !== null && countdowns[key]() === 0) deadlines[key] = null;
  }
  syncTicker();
}

function syncTicker() {
  const needed = deadlines.pairingMode !== null || deadlines.pending !== null;
  if (needed && ticker === null) ticker = setInterval(tick, 1000);
  if (!needed && ticker !== null) {
    clearInterval(ticker);
    ticker = null;
  }
}

let toastTimer = null;

function showError(error, context) {
  const message = typeof error === "string" ? error : (error && error.message) || String(error);
  toast.textContent = context ? `${context}: ${message}` : message;
  toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toast.hidden = true;
  }, 6000);
}

// Run an IPC call; surface a failure to the user instead of swallowing it.
async function guarded(promise, context) {
  try {
    return await promise;
  } catch (error) {
    showError(error, context);
    return undefined;
  }
}

// A failed call leaves controls showing the value the user just picked. Fetch the saved state and let
// go of focus first, so a focused select is not skipped by the update.
async function applyResult(promise, context) {
  const snapshot = await guarded(promise, context);
  if (snapshot) {
    apply(snapshot);
    return;
  }
  document.activeElement?.blur();
  refresh();
}

const handlers = {
  openSettings: () => showView("settings"),
  goHome: () => showView("home"),
  updateSettings: (patch) => applyResult(api.updateSettings(patch), "Could not save the setting"),
  setPairingMode: (enabled) => applyResult(api.setPairingMode(enabled)),
  removePeer: (deviceId) => applyResult(api.removePeer(deviceId)),
  setAutostart: (enabled) => applyResult(api.setAutostart(enabled)),
  openDownloads: () => guarded(api.openDownloads()),
  exportBugReport: () => guarded(api.exportBugReport()),
};

const modal = createPairingModal(
  document.getElementById("modal-root"),
  (requestId, approve) => applyResult(api.respondPairing(requestId, approve)),
  countdowns
);

let snapshot = null;
let view = { tick() {}, update() {} };

function showView(name) {
  view = name === "settings" ? createSettingsView(handlers, countdowns) : createHomeView(handlers, countdowns);
  viewRoot.replaceChildren(view.el);
  viewRoot.scrollTop = 0;
  viewRoot.style.animation = "none";
  void viewRoot.offsetWidth;
  viewRoot.style.animation = "";
  if (snapshot) view.update(snapshot);
}

function apply(next) {
  snapshot = next;
  deadlines.pairingMode = next.pairing_mode ? toDeadline(next.pairing_mode_expires_in_secs) : null;
  deadlines.pending = next.pending_pairing ? toDeadline(next.pending_pairing.expires_in_secs) : null;

  statusDot.classList.toggle("connected", Boolean(next.connected_peer));
  statusDot.classList.toggle("pairing", !next.connected_peer && !next.listen_error && next.pairing_mode);
  statusDot.classList.toggle("error", Boolean(next.listen_error));
  statusDot.title = next.listen_error
    ? "Not listening"
    : next.connected_peer
      ? `Connected to ${next.connected_peer.device_name}`
      : next.pairing_mode
        ? "Pairing mode active"
        : "Listening on LAN";

  view.update(next);
  modal.update(next.pending_pairing);
  syncTicker();
}

async function refresh() {
  const fresh = await guarded(api.getSnapshot());
  if (fresh) apply(fresh);
}

// Event-driven updates; the only timer is the countdown ticker above.
showView(new URLSearchParams(location.search).get("view") === "settings" ? "settings" : "home");
refresh();
guarded(api.onStatePush(apply));
