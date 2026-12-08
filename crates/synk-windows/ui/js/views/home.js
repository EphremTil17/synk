import { icons } from "../icons.js";

export function renderHomeView(snapshot, handlers) {
  const peer = snapshot.connected_peer;
  const clip = snapshot.config.clipboard;
  const input = snapshot.config.input;

  const heroTitle = peer ? peer.device_name : "Ready on LAN";
  const heroSub = peer
    ? `Connected · ${peer.ip} · mTLS 1.3 + ChaCha20`
    : `${snapshot.host_name} · Listening on port ${snapshot.control_port}`;

  const peerRows = snapshot.trusted_peers.length
    ? snapshot.trusted_peers
        .map(
          (d) => `
          <div class="row-item">
            <div class="row-left">
              <div class="row-icon">${icons.phone}</div>
              <div class="row-text">
                <div class="row-title">${escapeHtml(d.device_name)}</div>
                <div class="row-subtitle">Pinned · ${d.fingerprint_hex.slice(0, 12)}</div>
              </div>
            </div>
            <div class="row-right">
              <button class="danger-link" data-remove-peer="${escapeHtml(d.device_id)}" type="button">Forget</button>
            </div>
          </div>`
        )
        .join("")
    : `<div class="empty-note">No paired devices yet. Enable pairing mode to link your phone.</div>`;

  const activityRows = snapshot.recent_activity.length
    ? snapshot.recent_activity
        .slice(0, 4)
        .map(
          (item) => `
          <div class="row-item">
            <div class="row-left">
              <div class="row-icon">${iconForActivity(item.kind)}</div>
              <div class="row-text">
                <div class="row-title">${escapeHtml(item.summary)}</div>
              </div>
            </div>
            <span class="activity-time">${formatRelativeTime(item.timestamp_unix)}</span>
          </div>`
        )
        .join("")
    : `<div class="empty-note">Clipboard updates and file transfers will appear here.</div>`;

  const html = `
    <div class="page-header">
      <h1 class="page-title">Devices</h1>
      <button id="btn-open-settings" class="icon-action-btn" type="button">
        ${icons.sliders}
        <span>Settings</span>
      </button>
    </div>

    <section class="hero-card">
      <div class="hero-top">
        <div class="hero-device-name">${escapeHtml(heroTitle)}</div>
        <span class="value-pill">${input.target_polling_hz} Hz</span>
      </div>
      <div class="hero-sub">${escapeHtml(heroSub)}</div>
      <div class="hero-stats">
        <span>UDP input port ${snapshot.input_udp_port}</span>
        <span>${peer ? `${peer.udp_packets_received.toLocaleString()} packets` : "Encrypted LAN"}</span>
      </div>
    </section>

    <section class="section">
      <div class="section-label">Quick controls</div>
      <div class="row-list">
        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.clipboard}</div>
            <div class="row-text">
              <div class="row-title">Clipboard sync</div>
              <div class="row-subtitle">Text, OTPs, and sanitized images</div>
            </div>
          </div>
          <button
            class="toggle"
            type="button"
            role="switch"
            aria-checked="${clip.receive_enabled}"
            data-toggle="clipboard"
          ></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.pointer}</div>
            <div class="row-text">
              <div class="row-title">Remote mouse &amp; keyboard</div>
              <div class="row-subtitle">Low-latency UDP trackpad input</div>
            </div>
          </div>
          <button
            class="toggle"
            type="button"
            role="switch"
            aria-checked="${input.remote_input_enabled}"
            data-toggle="input"
          ></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.radio}</div>
            <div class="row-text">
              <div class="row-title">Allow new device pairing</div>
              <div class="row-subtitle">Requires 6-digit code confirmation</div>
            </div>
          </div>
          <button
            class="toggle"
            type="button"
            role="switch"
            aria-checked="${snapshot.pairing_mode}"
            data-toggle="pairing"
          ></button>
        </div>

        <div class="row-item clickable" id="btn-downloads">
          <div class="row-left">
            <div class="row-icon">${icons.folder}</div>
            <div class="row-text">
              <div class="row-title">Received files</div>
              <div class="row-subtitle">Open Downloads\\Synk</div>
            </div>
          </div>
          <div class="row-right">
            <span class="chevron">${icons.chevron}</span>
          </div>
        </div>
      </div>
    </section>

    <section class="section">
      <div class="section-label">Paired devices</div>
      <div class="row-list">${peerRows}</div>
    </section>

    <section class="section">
      <div class="section-label">Recent activity</div>
      <div class="row-list">${activityRows}</div>
    </section>
  `;

  return {
    html,
    bind(root) {
      root.querySelector("#btn-open-settings")?.addEventListener("click", handlers.openSettings);
      root.querySelector("#btn-downloads")?.addEventListener("click", handlers.openDownloads);

      root.querySelector('[data-toggle="clipboard"]')?.addEventListener("click", () => {
        const next = !clip.receive_enabled;
        handlers.updateSettings({ receive_enabled: next, send_enabled: next });
      });

      root.querySelector('[data-toggle="input"]')?.addEventListener("click", () => {
        handlers.updateSettings({ remote_input_enabled: !input.remote_input_enabled });
      });

      root.querySelector('[data-toggle="pairing"]')?.addEventListener("click", () => {
        handlers.setPairingMode(!snapshot.pairing_mode);
      });

      root.querySelectorAll("[data-remove-peer]").forEach((btn) => {
        btn.addEventListener("click", () => {
          handlers.removePeer(btn.getAttribute("data-remove-peer"));
        });
      });
    },
  };
}

function iconForActivity(kind) {
  if (kind === "image") return icons.image;
  if (kind === "file") return icons.folder;
  if (kind === "clipboard") return icons.clipboard;
  return icons.phone;
}

function formatRelativeTime(unixSecs) {
  if (!unixSecs) return "";
  const diff = Math.max(0, Math.floor(Date.now() / 1000) - unixSecs);
  if (diff < 60) return "now";
  if (diff < 3600) return `${Math.floor(diff / 60)}m ago`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h ago`;
  return `${Math.floor(diff / 86400)}d ago`;
}

function escapeHtml(str) {
  return String(str)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}
