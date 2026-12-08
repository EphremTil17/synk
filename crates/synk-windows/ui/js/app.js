import { api } from "./api.js";
import { renderHomeView } from "./views/home.js";
import { renderPairingModal } from "./views/pairing_modal.js";
import { renderSettingsView } from "./views/settings.js";

const viewRoot = document.getElementById("view-root");
const modalRoot = document.getElementById("modal-root");
const statusDot = document.getElementById("status-dot");
const titlebar = document.querySelector(".titlebar");

viewRoot?.addEventListener("scroll", () => {
  titlebar?.classList.toggle("scrolled", viewRoot.scrollTop > 4);
});

let currentView = new URLSearchParams(location.search).get("view") === "settings" ? "settings" : "home";
let latestSnapshot = null;

document.getElementById("btn-minimize")?.addEventListener("click", () => api.minimizeWindow());
document.getElementById("btn-close")?.addEventListener("click", () => api.closeToTray());

async function refresh() {
  latestSnapshot = await api.getSnapshot();
  render();
}

function render() {
  if (!latestSnapshot) return;

  statusDot.classList.remove("connected", "pairing");
  if (latestSnapshot.connected_peer) {
    statusDot.classList.add("connected");
    statusDot.title = `Connected to ${latestSnapshot.connected_peer.device_name}`;
  } else if (latestSnapshot.pairing_mode) {
    statusDot.classList.add("pairing");
    statusDot.title = "Pairing mode active";
  } else {
    statusDot.title = "Listening on LAN";
  }

  const handlers = {
    openSettings: () => {
      currentView = "settings";
      render();
    },
    goHome: () => {
      currentView = "home";
      render();
    },
    updateSettings: async (patch) => {
      latestSnapshot = await api.updateSettings(patch);
      render();
    },
    setPairingMode: async (enabled) => {
      latestSnapshot = await api.setPairingMode(enabled);
      render();
    },
    removePeer: async (deviceId) => {
      latestSnapshot = await api.removePeer(deviceId);
      render();
    },
    setAutostart: async (enabled) => {
      latestSnapshot = await api.setAutostart(enabled, false);
      render();
    },
    openDownloads: () => api.openDownloads(),
    exportBugReport: () => api.exportBugReport(),
  };

  const view =
    currentView === "settings"
      ? renderSettingsView(latestSnapshot, handlers)
      : renderHomeView(latestSnapshot, handlers);

  viewRoot.innerHTML = view.html;
  view.bind(viewRoot);

  const modal = renderPairingModal(latestSnapshot.pending_pairing, async (approve) => {
    latestSnapshot = await api.respondPairing(approve);
    render();
  });
  modalRoot.innerHTML = modal.html;
  modal.bind(modalRoot);
}

// Event-driven updates only (zero background polling timers).
refresh();
api.onStatePush((snapshot) => {
  latestSnapshot = snapshot;
  render();
});
