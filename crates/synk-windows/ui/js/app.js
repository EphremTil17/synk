import { api } from "./api.js";
import { createActivityView } from "./views/activity.js";
import { createHomeView } from "./views/home.js";
import { createPairingModal } from "./views/pairing_modal.js";
import { createSettingsView } from "./views/settings.js";
import { IN_PROGRESS } from "./views/transfer_row.js";

const MAX_TRANSFERS = 200;

const viewRoot = document.getElementById("view-root");
const statusDot = document.getElementById("status-dot");
const titlebar = document.querySelector(".titlebar");
const toast = document.getElementById("toast");

// A view scrolls inside its own .view-scroll; the hairline goes under whatever stays fixed above it.
viewRoot.addEventListener(
  "scroll",
  (event) => {
    const head = event.target.closest?.(".view")?.querySelector(".view-head");
    (head || titlebar).classList.toggle("scrolled", event.target.scrollTop > 4);
  },
  true
);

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

// One line at the bottom for 6 s: red for what went wrong, neutral (`info`) for what was done.
function showToast(text, info) {
  toast.textContent = text;
  toast.classList.toggle("is-info", info);
  toast.setAttribute("role", info ? "status" : "alert");
  toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toast.hidden = true;
  }, 6000);
}

function showError(error, context) {
  const message = typeof error === "string" ? error : (error && error.message) || String(error);
  showToast(context ? `${context}: ${message}` : message, false);
}

// Run an IPC call; surface a failure to the user instead of swallowing it. Resolves to the call's result,
// or to undefined when it failed (commands that succeed with nothing resolve to null).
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

const ACTION_ERRORS = {
  pause: "Could not pause",
  resume: "Could not resume",
  cancel: "Could not cancel",
  retry: "Could not retry",
  remove: "Could not remove",
  open: "Could not open the file",
  reveal: "Could not show the file",
  copy: "Could not copy",
};

// A delete is running.
let deleting = false;

// Removes rows from the local list after the daemon confirmed, so the view does not wait for a push.
function dropTransfers(keep) {
  if (!snapshot) return;
  snapshot.transfers = snapshot.transfers.filter(keep);
  view.update(snapshot);
}

async function sendDropped(paths) {
  if (!paths?.length || !snapshot) return;
  if (snapshot.trusted_peers.length === 0) {
    showError("Pair your phone before sending files");
    return;
  }
  const sent = await guarded(api.sendPaths(paths), "Could not send");
  if (sent !== undefined) view.dropped?.(paths.length);
}

const handlers = {
  openSettings: () => showView("settings", "forward"),
  openAdminHelper: () => showView("settings", "forward", "#tgl-admin-helper"),
  openRemoteInput: () => showView("settings", "forward", '[data-setting="remote_input_enabled"]'),
  openActivity: () => {
    showView("activity", "forward");
    markViewed();
  },
  transfersShown: () => markViewed(),
  goHome: () => showView("home", "back"),
  updateSettings: (patch) => applyResult(api.updateSettings(patch), "Could not save the setting"),
  setPairingMode: (enabled) => applyResult(api.setPairingMode(enabled)),
  removePeer: (deviceId) => applyResult(api.removePeer(deviceId)),
  setAutostart: (enabled) => applyResult(api.setAutostart(enabled)),
  openDownloads: () => guarded(api.openDownloads(), "Could not open the folder"),
  exportBugReport: () => guarded(api.exportBugReport()),
  openLink: (which) => guarded(api.openLink(which), "Could not open the link"),
  pickAndSend: (folder) => guarded(api.pickAndSend(folder), "Could not send"),
  transferAction: async (id, action) => {
    const done = await guarded(api.transferAction(id, action), ACTION_ERRORS[action]);
    if (done === undefined) return;
    if (action === "remove") dropTransfers((t) => t.id !== id);
    if (action === "copy") showToast(`Copied ${snapshot.transfers.find((t) => t.id === id)?.name ?? ""}`, true);
  },
  // What finished rows received goes to the Recycle Bin with `recycle`; the rows leave the list. One at a time:
  // a call while one runs (a double click) does nothing. Resolves to the daemon's { removed, kept, notice },
  // or undefined when the call failed or did not run.
  deleteTransfers: async (ids, recycle) => {
    if (deleting) return undefined;
    deleting = true;
    try {
      const done = await guarded(api.deleteTransfers(ids, recycle), recycle ? "Could not delete" : "Could not remove");
      if (done) {
        const removed = new Set(done.removed);
        dropTransfers((t) => !removed.has(t.id));
        if (done.notice) showToast(done.notice, done.kept.length === 0);
      }
      return done;
    } finally {
      deleting = false;
    }
  },
  clearTransfers: async () => {
    const done = await guarded(api.clearTransfers(), "Could not clear the list");
    if (done !== undefined) dropTransfers((t) => IN_PROGRESS.has(t.state));
  },
  pickSaveDir: async () => {
    if (await guarded(api.pickSaveDir(), "Could not change the folder")) refresh();
  },
  resetSaveDir: async () => {
    if (await guarded(api.resetSaveDir(), "Could not change the folder")) refresh();
  },
  clearActivity: () => applyResult(api.clearActivity(), "Could not clear the list"),
  openNetworkSettings: () => guarded(api.openNetworkSettings(), "Could not open the network settings"),
  // Resolves to Windows' refusal as text when the rule was not changed, otherwise to undefined.
  fixFirewallRule: async () => {
    try {
      apply(await api.fixFirewallRule());
      return undefined;
    } catch (error) {
      return typeof error === "string" ? error : (error && error.message) || String(error);
    }
  },
  dismissCrashNotice: () => applyResult(api.dismissCrashNotice()),
  dismissNotepadNotice: () => applyResult(api.dismissNotepadNotice()),
  updateInstall: () => applyResult(api.updateInstall(), "Could not start the update"),
  updateDismiss: (version) => applyResult(api.updateDismiss(version)),
  setAdminHelper: (enabled) => applyResult(api.setAdminHelper(enabled), "Could not change the setting"),
};

const modal = createPairingModal(
  document.getElementById("modal-root"),
  (requestId, approve) => applyResult(api.respondPairing(requestId, approve)),
  countdowns
);

const VIEWS = { home: createHomeView, activity: createActivityView, settings: createSettingsView };

let snapshot = null;
let view = { tick() {}, update() {} };
let current = null;

// `direction` picks the entrance: forward slides in from the right, back from the left. Going back puts
// focus on the control that opened the view; opening a view puts it on the back button, or on `focus` (a
// selector) when given, scrolled into view. The pairing dialog keeps the focus: a notification can open a view
// behind it.
function showView(name, direction, focus) {
  const from = current;
  current = name;
  view.destroy?.();
  view = VIEWS[name](handlers, countdowns);
  view.el.classList.add(`enter-${direction || "fade"}`);
  viewRoot.replaceChildren(view.el);
  titlebar.classList.remove("scrolled");
  if (snapshot) view.update(snapshot);
  const target = focus && view.el.querySelector(focus);
  const focusTarget = target || (name === "home" ? view.el.querySelector(`[data-opens="${from}"]`) : view.el.querySelector(".back-btn"));
  if (direction && !modal.open()) focusTarget?.focus();
  target?.scrollIntoView({ block: "center" });
}

// While the user looks at the transfers, nothing in them is new and the notifications about them go.
function markViewed() {
  if (view.showsTransfers?.() && document.hasFocus()) guarded(api.markTransfersViewed());
}

window.addEventListener("focus", markViewed);

// A notification asked for the transfers. The daemon keeps the request until it is taken here, so it reaches a
// window that is only just starting too: that one opens on them, an open one goes there as with the Activity button.
async function goWhereAsked() {
  if (!(await guarded(api.takeTransfersAsked()))) return;
  if (current !== "activity") showView("activity", current && "forward");
  view.showTransfers();
  markViewed();
}

function apply(next) {
  next.transfers = (next.transfers || []).slice(0, MAX_TRANSFERS);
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

// One TransferRow from synk://transfer: replace it by id (or add it on top) and let the view patch it.
function patchTransfer(row) {
  if (!snapshot || !row?.id) return;
  const list = snapshot.transfers;
  const index = list.findIndex((t) => t.id === row.id);
  if (index === -1) {
    list.unshift(row);
    if (list.length > MAX_TRANSFERS) list.length = MAX_TRANSFERS;
  } else {
    list[index] = row;
  }
  view.transfer?.(row, snapshot, index === -1);
  if (row.state === "done") markViewed();
}

async function refresh() {
  const fresh = await guarded(api.getSnapshot());
  if (fresh) apply(fresh);
  return fresh;
}

// Escape answers the pairing dialog with Reject when it is open; otherwise the view takes its keys first (the
// Activity selection), and Escape leaves a sub-view. On a focused select keys stay with the dropdown.
document.addEventListener("keydown", (event) => {
  if (event.defaultPrevented || event.target.tagName === "SELECT") return;
  if (modal.open()) {
    if (event.key === "Escape") modal.dismiss();
    return;
  }
  if (view.keydown?.(event)) event.preventDefault();
  else if (event.key === "Escape" && current !== "home") handlers.goHome();
});

// The web page's own menu (Refresh, Print, Save as) has no place in an app. Activity opens its own.
document.addEventListener("contextmenu", (event) => event.preventDefault());

// Files dragged over the window: Tauri reports them as window events (the webview sees no DOM drag
// events). Only Home takes a drop.
const onHome = () => current === "home";
guarded(api.listen("tauri://drag-enter", (payload) => onHome() && view.dragState(payload?.paths || [])));
guarded(api.listen("tauri://drag-leave", () => onHome() && view.dragState(null)));
guarded(
  api.listen("tauri://drag-drop", (payload) => {
    if (!onHome()) return;
    view.dragState(null);
    sendDropped(payload?.paths);
  })
);

// Event-driven updates; the only timer is the countdown ticker above.
await guarded(api.listen("synk://show-transfers", goWhereAsked));
await goWhereAsked();
if (!current) {
  const start = new URLSearchParams(location.search).get("view");
  showView(VIEWS[start] ? start : "home");
}
refresh().then(markViewed);
guarded(api.listen("synk://state", apply));
guarded(api.listen("synk://transfer", patchTransfer));
