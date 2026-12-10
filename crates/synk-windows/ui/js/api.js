// Thin Tauri IPC bridge with a deterministic local mock fallback for browser/Playwright UI QA.

const isTauri = Boolean(window.__TAURI__ && window.__TAURI__.core);

let mockState = {
  listen_error: null,
  pairing_mode: false,
  pairing_mode_expires_in_secs: null,
  autostart_enabled: true,
  connected_peer: {
    device_id: "pixel10proxl",
    device_name: "Pixel 10 Pro XL",
    ip: "192.168.1.36",
    udp_packets_received: 14820,
    udp_packets_lost: 3,
    last_rtt_us: 1420,
  },
  pending_pairing: null,
  trusted_peers: [
    {
      device_id: "pixel10proxl",
      device_name: "Pixel 10 Pro XL",
      fingerprint_hex: "9b41e820f3c7a9114b0c72e6d1109a34",
      paired_at_unix: 1796721000,
    },
  ],
  recent_activity: [
    { kind: "clipboard", summary: "OTP copied to clipboard (auto-clearing)", timestamp_unix: Math.floor(Date.now() / 1000) - 20 },
    { kind: "image", summary: "Image copied to clipboard (412 KB)", timestamp_unix: Math.floor(Date.now() / 1000) - 180 },
    { kind: "file", summary: "Saved IMG_20261208.jpg", timestamp_unix: Math.floor(Date.now() / 1000) - 540 },
  ],
  config: {
    device: { id: "8a4f2c91e0b37d12", name: "STUDIO-PC" },
    network: { control_port: 41721, input_udp_port: 41722 },
    clipboard: {
      receive_enabled: true,
      send_enabled: true,
      allow_images: true,
      max_image_mb: 25,
      otp_auto_clear_secs: 60,
    },
    input: {
      remote_input_enabled: true,
      pointer_sensitivity: 1.2,
    },
    files: { receive_enabled: true, max_file_mb: 4096 },
    logging: { level: "info", color: true, show_targets: false },
  },
};

async function invoke(cmd, args = {}) {
  if (isTauri) {
    return window.__TAURI__.core.invoke(cmd, args);
  }
  return handleMock(cmd, args);
}

function handleMock(cmd, args) {
  if (cmd === "get_snapshot") return structuredClone(mockState);
  if (cmd === "update_settings") {
    const p = args.patch || {};
    if (p.receive_enabled !== undefined) mockState.config.clipboard.receive_enabled = p.receive_enabled;
    if (p.send_enabled !== undefined) mockState.config.clipboard.send_enabled = p.send_enabled;
    if (p.allow_images !== undefined) mockState.config.clipboard.allow_images = p.allow_images;
    if (p.otp_auto_clear_secs !== undefined) mockState.config.clipboard.otp_auto_clear_secs = p.otp_auto_clear_secs;
    if (p.files_receive_enabled !== undefined) mockState.config.files.receive_enabled = p.files_receive_enabled;
    if (p.remote_input_enabled !== undefined) mockState.config.input.remote_input_enabled = p.remote_input_enabled;
    if (p.pointer_sensitivity !== undefined) mockState.config.input.pointer_sensitivity = p.pointer_sensitivity;
    if (p.log_level !== undefined) mockState.config.logging.level = p.log_level;
    return structuredClone(mockState);
  }
  if (cmd === "set_pairing_mode") {
    mockState.pairing_mode = Boolean(args.enabled);
    mockState.pairing_mode_expires_in_secs = mockState.pairing_mode ? 300 : null;
    if (mockState.pairing_mode && new URLSearchParams(location.search).get("demoPair") === "1") {
      mockState.pending_pairing = {
        request_id: 7,
        device_id: "pixel10-new",
        device_name: "Pixel 10 Pro XL",
        sas_code: "482910",
        fingerprint_short: "9b41e820f3c7",
        expires_in_secs: 60,
      };
    } else if (!mockState.pairing_mode) {
      mockState.pending_pairing = null;
    }
    return structuredClone(mockState);
  }
  if (cmd === "respond_pairing") {
    mockState.pending_pairing = null;
    mockState.pairing_mode = false;
    mockState.pairing_mode_expires_in_secs = null;
    return structuredClone(mockState);
  }
  if (cmd === "remove_peer") {
    mockState.trusted_peers = mockState.trusted_peers.filter((d) => d.device_id !== args.deviceId);
    return structuredClone(mockState);
  }
  if (cmd === "set_autostart") {
    mockState.autostart_enabled = Boolean(args.enabled);
    return structuredClone(mockState);
  }
  return structuredClone(mockState);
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
  minimizeWindow: () => {
    if (isTauri) window.__TAURI__.window.getCurrentWindow().minimize();
  },
  closeToTray: () => {
    if (isTauri) window.__TAURI__.window.getCurrentWindow().close();
  },
  onStatePush: (handler) => {
    if (isTauri && window.__TAURI__.event) {
      return window.__TAURI__.event.listen("synk://state", (event) => {
        handler(event.payload);
      });
    }
    return Promise.resolve(() => {});
  },
};
