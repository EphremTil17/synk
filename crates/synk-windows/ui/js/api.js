// Thin Tauri IPC bridge. Outside Tauri (a plain browser) every call rejects, so the UI shows its error toast;
// UI QA injects a window.__TAURI__ stub before load instead.

const tauri = window.__TAURI__;

function invoke(cmd, args = {}) {
  if (!tauri?.core) return Promise.reject("Synk's background service is not available");
  return tauri.core.invoke(cmd, args);
}

// Subscribes to a Tauri event; resolves to the unlisten function.
function listen(event, handler) {
  if (!tauri?.event) return Promise.resolve(() => {});
  return tauri.event.listen(event, (message) => handler(message.payload));
}

export const api = {
  getSnapshot: () => invoke("get_snapshot"),
  updateSettings: (patch) => invoke("update_settings", { patch }),
  setPairingMode: (enabled) => invoke("set_pairing_mode", { enabled }),
  respondPairing: (requestId, approve) => invoke("respond_pairing", { requestId, approve }),
  removePeer: (deviceId) => invoke("remove_peer", { deviceId }),
  setAutostart: (enabled) => invoke("set_autostart", { enabled }),
  openDownloads: () => invoke("open_downloads_folder"),
  exportBugReport: () => invoke("export_bug_report"),
  sendPaths: (paths) => invoke("send_paths", { paths }),
  pickAndSend: (folder) => invoke("pick_and_send", { folder }),
  transferAction: (id, action) => invoke("transfer_action", { id, action }),
  deleteTransfers: (ids, recycle) => invoke("delete_transfers", { ids, recycle }),
  clearTransfers: () => invoke("clear_transfers"),
  markTransfersViewed: () => invoke("mark_transfers_viewed"),
  takeTransfersAsked: () => invoke("take_transfers_asked"),
  pickSaveDir: () => invoke("pick_save_dir"),
  resetSaveDir: () => invoke("reset_save_dir"),
  clearActivity: () => invoke("clear_activity"),
  openNetworkSettings: () => invoke("open_network_settings"),
  fixFirewallRule: () => invoke("fix_firewall_rule"),
  dismissCrashNotice: () => invoke("dismiss_crash_notice"),
  dismissNotepadNotice: () => invoke("dismiss_notepad_notice"),
  updateInstall: () => invoke("update_install"),
  updateDismiss: (version) => invoke("update_dismiss", { version }),
  setAdminHelper: (enabled) => invoke("set_admin_helper", { enabled }),
  openLink: (which) => invoke("open_link", { which }),
  minimizeWindow: () => tauri?.window?.getCurrentWindow().minimize(),
  closeToTray: () => tauri?.window?.getCurrentWindow().close(),
  listen,
};
