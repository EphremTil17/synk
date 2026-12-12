import { icons } from "../icons.js";
import { SEP, formatCountdown, html, reconcile, setParts, setText } from "../dom.js";
import { formatRate } from "./transfer_row.js";

const FLASH_MS = 2400;

function rttParts(micros) {
  if (!micros) return ["RTT —"];
  return ["RTT ", [micros < 1000 ? `${micros} µs` : `${(micros / 1000).toFixed(1)} ms`]];
}

function packetParts(peer) {
  const received = [[(peer.udp_packets_received ?? 0).toLocaleString()], " packets"];
  return Number.isFinite(peer.udp_packets_lost)
    ? [...received, SEP, [peer.udp_packets_lost.toLocaleString()], " lost"]
    : received;
}

const items = (count) => (count === 1 ? "1 item" : `${count} items`);

// The live phone: the daemon marks it `active`; a daemon without that field is matched by connected_peer.
function isActive(peer, snapshot) {
  return peer.active ?? peer.device_id === snapshot.connected_peer?.device_id;
}

// What the Activity button says about transfers that are not finished, as setParts parts.
function transferSummary(transfers) {
  let active = 0;
  let rate = 0;
  let queued = 0;
  let paused = 0;
  for (const t of transfers) {
    if (t.state === "active") {
      active += 1;
      rate += t.bytes_per_sec || 0;
    } else if (t.state === "queued") queued += 1;
    else if (t.state === "paused") paused += 1;
  }
  if (active) return [[String(active)], " active", SEP, [formatRate(rate)]];
  if (queued) return [[String(queued)], " waiting"];
  if (paused) return [[String(paused)], " paused"];
  return [];
}

function createPeerRow(handlers) {
  const row = html(`
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icons.phone}</div>
        <div class="row-text">
          <div class="row-title is-clipped" data-field="name"></div>
          <div class="row-subtitle" data-field="status"></div>
        </div>
      </div>
      <button class="btn-text is-danger" type="button">Forget</button>
    </div>`);
  row.querySelector("button").addEventListener("click", () => handlers.removePeer(row.dataset.deviceId));
  return row;
}

function createPairingRow(handlers) {
  const row = html(`
    <div class="row-item is-pairing">
      <div class="row-left">
        <div class="row-icon">${icons.radio}</div>
        <div class="row-text">
          <div class="row-title" data-field="title"></div>
          <div class="row-subtitle" data-field="hint"></div>
        </div>
      </div>
      <button class="btn-secondary" type="button">Stop</button>
    </div>`);
  row.querySelector("button").addEventListener("click", () => handlers.setPairingMode(false));
  return row;
}

export function createHomeView(handlers, countdowns) {
  const el = html(`
    <div class="view">
      <div class="view-scroll">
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

        <section class="drop-tile" id="drop-tile">
          <div class="drop-body">
            <div class="drop-icon">${icons.upload}</div>
            <div class="drop-title" id="drop-title"></div>
            <div class="drop-sub" id="drop-sub"></div>
          </div>
          <div class="drop-actions">
            <button class="btn-secondary" type="button" id="btn-pick-files">Choose files</button>
            <button class="btn-secondary" type="button" id="btn-pick-folder">Choose folder</button>
          </div>
        </section>

        <section class="section">
          <div class="section-head">
            <div class="section-label">Paired devices</div>
            <button class="btn-text" type="button" id="btn-pair">${icons.plus}<span>Pair new phone</span></button>
          </div>
          <div class="row-list" id="peer-list"></div>
          <div class="empty-block" id="peer-empty">
            <p>Pair your phone to use it as a trackpad and to send files both ways.</p>
            <button class="btn-primary" type="button" id="btn-pair-first">Pair a phone</button>
          </div>
        </section>
      </div>

      <footer class="view-bar">
        <button class="bar-btn" type="button" id="btn-activity" data-opens="activity">
          ${icons.history}
          <span>Activity</span>
          <span class="bar-summary" id="activity-summary"></span>
        </button>
        <button class="icon-btn" type="button" id="btn-settings" data-opens="settings" aria-label="Settings" title="Settings">
          ${icons.settings}
        </button>
      </footer>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const tile = $("#drop-tile");
  const peerList = $("#peer-list");
  const summary = $("#activity-summary");
  let last = null;
  let dragging = null;
  let flash = null;
  let flashTimer = null;

  $("#btn-settings").addEventListener("click", handlers.openSettings);
  $("#btn-activity").addEventListener("click", handlers.openActivity);
  $("#btn-pick-files").addEventListener("click", () => handlers.pickAndSend(false));
  $("#btn-pick-folder").addEventListener("click", () => handlers.pickAndSend(true));
  $("#btn-pair").addEventListener("click", () => handlers.setPairingMode(true));
  $("#btn-pair-first").addEventListener("click", () => handlers.setPairingMode(true));

  function renderPairingRow() {
    const row = peerList.querySelector(".is-pairing");
    if (!row || !last) return;
    const left = countdowns.pairingMode();
    setParts(row.querySelector('[data-field="title"]'), left === null ? ["Ready to pair"] : ["Ready to pair", SEP, [formatCountdown(left)]]);
    setText(
      row.querySelector('[data-field="hint"]'),
      `On the phone, open Devices and tap Pair next to ${last.config.device.name}`
    );
  }

  // The drop tile names where files go: the live phone, or the phone they will wait for.
  function renderTile() {
    if (!last) return;
    const peers = last.trusted_peers;
    const live = peers.find((p) => isActive(p, last));
    const waitFor = peers.length === 1 ? peers[0].device_name : "your phone";
    tile.classList.toggle("is-over", dragging !== null);
    tile.classList.toggle("is-offline", !live);
    let title = "Drop files or folders here";
    let sub = live ? `They go straight to ${live.device_name}` : `They send when ${waitFor} connects`;
    if (dragging !== null) {
      title = dragging.length ? `Release to send ${items(dragging.length)}` : "Release to send";
      sub = live ? `to ${live.device_name}` : `They wait for ${waitFor}`;
    } else if (flash !== null) {
      title = live ? `Sending ${items(flash)}` : `${items(flash)} waiting for ${waitFor}`;
      sub = "Follow them in Activity";
    }
    setText($("#drop-title"), title);
    setText($("#drop-sub"), sub);
  }

  return {
    el,

    update(snapshot) {
      last = snapshot;
      const peer = snapshot.connected_peer;
      const { device, network } = snapshot.config;
      const error = snapshot.listen_error;

      // Every figure comes from this snapshot, so each push re-renders the connected card.
      $(".hero-card").classList.toggle("has-error", Boolean(error));
      const heroName = peer ? peer.device_name : error ? "Not listening" : "Ready on LAN";
      setText($("#hero-name"), heroName);
      $("#hero-name").title = heroName;
      setParts($("#hero-pill"), peer ? rttParts(peer.last_rtt_us) : [error ? "Error" : "Idle"]);
      setParts(
        $("#hero-sub"),
        error
          ? [error]
          : peer
            ? ["Connected", SEP, peer.ip, SEP, "mTLS 1.3 + ChaCha20"]
            : [device.name, SEP, `Listening on port ${network.control_port}`]
      );
      setParts($("#hero-stat-left"), error ? [] : ["UDP input port ", [String(network.input_udp_port)]]);
      setParts($("#hero-stat-right"), peer ? packetParts(peer) : ["Encrypted LAN"]);

      const peers = snapshot.trusted_peers;
      tile.hidden = peers.length === 0;
      renderTile();

      const pairing = snapshot.pairing_mode;
      const rows = pairing ? [{ pairing: true }, ...peers] : peers;
      reconcile(
        peerList,
        rows,
        (d) => (d.pairing ? "pairing" : d.device_id),
        (d) => (d.pairing ? createPairingRow(handlers) : createPeerRow(handlers)),
        (row, d) => {
          if (d.pairing) return;
          const active = isActive(d, snapshot);
          row.dataset.deviceId = d.device_id;
          setText(row.querySelector('[data-field="name"]'), d.device_name);
          row.querySelector('[data-field="name"]').title = d.device_name;
          setParts(
            row.querySelector('[data-field="status"]'),
            active ? ["Connected now"] : ["Paired", SEP, (d.fingerprint_hex || "").slice(0, 12)]
          );
          row.classList.toggle("is-active", active);
          row.querySelector("button").setAttribute("aria-label", `Forget ${d.device_name}`);
        }
      );
      renderPairingRow();
      peerList.hidden = rows.length === 0;
      $("#peer-empty").hidden = rows.length > 0;
      $("#btn-pair").hidden = pairing || peers.length === 0;

      setParts(summary, transferSummary(snapshot.transfers));
    },

    transfer(_row, snapshot) {
      setParts(summary, transferSummary(snapshot.transfers));
    },

    dragState(paths) {
      dragging = paths;
      renderTile();
    },

    dropped(count) {
      flash = count;
      clearTimeout(flashTimer);
      flashTimer = setTimeout(() => {
        flash = null;
        renderTile();
      }, FLASH_MS);
      renderTile();
    },

    tick: renderPairingRow,
  };
}
