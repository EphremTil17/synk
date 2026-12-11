import { icons } from "../icons.js";
import { formatClock, formatCountdown, html, onActivate, reconcile, setText } from "../dom.js";
import { flipSwitch, rowToggles, setSwitch } from "../switch.js";

function iconForActivity(kind) {
  if (kind === "image") return icons.image;
  if (kind === "file") return icons.download;
  if (kind === "clipboard") return icons.clipboard;
  return icons.phone;
}

function formatRtt(micros) {
  if (!micros) return "RTT —";
  return micros < 1000 ? `RTT ${micros} µs` : `RTT ${(micros / 1000).toFixed(1)} ms`;
}

function packetSummary(peer) {
  const received = `${(peer.udp_packets_received ?? 0).toLocaleString()} packets`;
  return Number.isFinite(peer.udp_packets_lost)
    ? `${received} · ${peer.udp_packets_lost.toLocaleString()} lost`
    : received;
}

function toggleRow(icon, title, subtitle, toggleName) {
  return `
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icon}</div>
        <div class="row-text">
          <div class="row-title">${title}</div>
          <div class="row-subtitle" data-sub="${toggleName}">${subtitle}</div>
        </div>
      </div>
      <button class="toggle" type="button" role="switch" aria-checked="false" aria-label="${title}" data-toggle="${toggleName}"></button>
    </div>`;
}

function createPeerRow(handlers) {
  const row = html(`
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icons.phone}</div>
        <div class="row-text">
          <div class="row-title" data-field="name"></div>
          <div class="row-subtitle" data-field="pin"></div>
        </div>
      </div>
      <div class="row-right">
        <button class="btn-secondary is-danger" type="button">Forget</button>
      </div>
    </div>`);
  row.querySelector("button").addEventListener("click", () => handlers.removePeer(row.dataset.deviceId));
  return row;
}

function createActivityRow(kind) {
  return html(`
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${iconForActivity(kind)}</div>
        <div class="row-text">
          <div class="row-title" data-field="summary"></div>
        </div>
      </div>
      <span class="activity-time" data-field="time"></span>
    </div>`);
}

export function createHomeView(handlers, countdowns) {
  const el = html(`
    <div>
      <div class="page-header">
        <h1 class="page-title">Devices</h1>
        <button id="btn-open-settings" class="btn-secondary" type="button">
          ${icons.settings}
          <span>Settings</span>
        </button>
      </div>

      <section class="hero-card">
        <div class="hero-top">
          <div class="hero-device-name" id="hero-name"></div>
          <span class="value-pill" id="hero-pill"></span>
        </div>
        <div class="hero-sub" id="hero-sub"></div>
        <div class="hero-stats">
          <span id="hero-stat-left"></span>
          <span id="hero-stat-right"></span>
        </div>
      </section>

      <section class="section">
        <div class="section-label">Quick controls</div>
        <div class="row-list">
          ${toggleRow(icons.clipboard, "Receive clipboard", "Text, OTPs, and sanitized images from the phone", "receive")}
          ${toggleRow(icons.clipboard, "Send clipboard", "Windows copies go to the phone", "send")}
          ${toggleRow(icons.pointer, "Remote mouse &amp; keyboard", "Low-latency UDP trackpad input", "input")}
          ${toggleRow(icons.radio, "Allow new device pairing", "Requires 6-digit code confirmation", "pairing")}
          <div class="row-item clickable" id="btn-downloads">
            <div class="row-left">
              <div class="row-icon">${icons.download}</div>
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
        <div class="row-list" id="peer-list"></div>
        <div class="empty-note" id="peer-empty">Turn on pairing above to link your phone.</div>
      </section>

      <section class="section">
        <div class="section-label">Recent activity</div>
        <div class="row-list" id="activity-list"></div>
        <div class="empty-note" id="activity-empty">Clipboard updates and file transfers will appear here.</div>
      </section>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const receiveToggle = $('[data-toggle="receive"]');
  const sendToggle = $('[data-toggle="send"]');
  const inputToggle = $('[data-toggle="input"]');
  const pairingToggle = $('[data-toggle="pairing"]');
  const pairingSub = $('[data-sub="pairing"]');
  const peerList = $("#peer-list");
  const activityList = $("#activity-list");
  let pairingModeOn = false;

  rowToggles(el);
  $("#btn-open-settings").addEventListener("click", handlers.openSettings);
  onActivate($("#btn-downloads"), handlers.openDownloads);
  receiveToggle.addEventListener("click", () => {
    flipSwitch(receiveToggle, (on) => handlers.updateSettings({ receive_enabled: on }));
  });
  sendToggle.addEventListener("click", () => {
    flipSwitch(sendToggle, (on) => handlers.updateSettings({ send_enabled: on }));
  });
  inputToggle.addEventListener("click", () => {
    flipSwitch(inputToggle, (on) => handlers.updateSettings({ remote_input_enabled: on }));
  });
  pairingToggle.addEventListener("click", () => {
    flipSwitch(pairingToggle, handlers.setPairingMode);
  });

  function renderPairingSubtitle() {
    const left = pairingModeOn ? countdowns.pairingMode() : null;
    setText(
      pairingSub,
      left === null ? "Requires 6-digit code confirmation" : `Open · ${formatCountdown(left)} left`
    );
  }

  return {
    el,

    update(snapshot) {
      const peer = snapshot.connected_peer;
      const { clipboard, device, network } = snapshot.config;
      const error = snapshot.listen_error;

      // Every figure comes from this snapshot, so each push re-renders the connected card.
      $(".hero-card").classList.toggle("has-error", Boolean(error));
      const heroName = peer ? peer.device_name : error ? "Not listening" : "Ready on LAN";
      setText($("#hero-name"), heroName);
      $("#hero-name").title = heroName;
      setText($("#hero-pill"), peer ? formatRtt(peer.last_rtt_us) : error ? "Error" : "Idle");
      setText(
        $("#hero-sub"),
        error
          ? error
          : peer
            ? `Connected · ${peer.ip} · mTLS 1.3 + ChaCha20`
            : `${device.name} · Listening on port ${network.control_port}`
      );
      setText($("#hero-stat-left"), error ? "" : `UDP input port ${network.input_udp_port}`);
      setText($("#hero-stat-right"), peer ? packetSummary(peer) : "Encrypted LAN");

      setSwitch(receiveToggle, clipboard.receive_enabled);
      setSwitch(sendToggle, clipboard.send_enabled);
      setSwitch(inputToggle, snapshot.config.input.remote_input_enabled);
      setSwitch(pairingToggle, snapshot.pairing_mode);
      pairingModeOn = snapshot.pairing_mode;
      renderPairingSubtitle();

      reconcile(
        peerList,
        snapshot.trusted_peers,
        (d) => d.device_id,
        () => createPeerRow(handlers),
        (row, d) => {
          row.dataset.deviceId = d.device_id;
          setText(row.querySelector('[data-field="name"]'), d.device_name);
          setText(row.querySelector('[data-field="pin"]'), `Pinned · ${(d.fingerprint_hex || "").slice(0, 12)}`);
        }
      );
      peerList.hidden = snapshot.trusted_peers.length === 0;
      $("#peer-empty").hidden = snapshot.trusted_peers.length > 0;

      const activity = snapshot.recent_activity.slice(0, 4);
      reconcile(
        activityList,
        activity,
        (item) => `${item.kind}:${item.timestamp_unix}:${item.summary}`,
        (item) => createActivityRow(item.kind),
        (row, item) => {
          setText(row.querySelector('[data-field="summary"]'), item.summary);
          setText(row.querySelector('[data-field="time"]'), formatClock(item.timestamp_unix));
        }
      );
      activityList.hidden = activity.length === 0;
      $("#activity-empty").hidden = activity.length > 0;
    },

    tick: renderPairingSubtitle,
  };
}
