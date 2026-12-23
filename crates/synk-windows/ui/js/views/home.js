import { icons, sized } from "../icons.js";
import { SEP, formatCountdown, html, keepFocus, reconcile, setParts, setText } from "../dom.js";
import { delayParts, inputBlockText, networkNotices, notepadNoticeText, offersAdminHelper, peerStatusText, updateBanner } from "../status.js";
import { createTransferRow, formatRate, isNew, latestTransfer, updateTransferRow } from "./transfer_row.js";

const FLASH_MS = 2400;

// Whether the connection card shows its details and the update banner its notes, kept while the app runs.
let detailsOpen = false;
let notesOpen = false;

async function guardInFlight(button, state, run) {
  if (state.busy) return;
  state.busy = true;
  button.setAttribute("aria-disabled", "true");
  try {
    await run();
  } finally {
    state.busy = false;
    button.removeAttribute("aria-disabled");
  }
}

const items = (count) => (count === 1 ? "1 item" : `${count} items`);

// The live phone: the daemon marks it `active`; a daemon without that field is matched by connected_peer.
function isActive(peer, snapshot) {
  return peer.active ?? peer.device_id === snapshot.connected_peer?.device_id;
}

// What the Activity button says, as setParts parts: the transfers that are not finished, else (`fresh`) how many
// arrived since the user last looked.
export function transferSummary({ transfers, transfers_viewed_at: viewedAt }) {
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
  if (active) return { parts: [[String(active)], " active", SEP, [formatRate(rate)]] };
  if (queued) return { parts: [[String(queued)], " waiting"] };
  if (paused) return { parts: [[String(paused)], " paused"] };
  const fresh = transfers.filter((t) => isNew(t, viewedAt)).length;
  return fresh ? { parts: [[String(fresh)], " new"], fresh: true } : { parts: [] };
}

function inputParts(snapshot) {
  const peer = snapshot.connected_peer;
  const port = ["UDP ", [String(snapshot.config.network.input_udp_port)]];
  if (!peer) return port;
  const parts = [...port, SEP, [(peer.udp_packets_received ?? 0).toLocaleString()], " packets"];
  return Number.isFinite(peer.udp_packets_lost) ? [...parts, SEP, [peer.udp_packets_lost.toLocaleString()], " lost"] : parts;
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

// A notice box: an icon, a title, a line under it, then whatever `extra` markup holds.
function noticeBox(icon, extra = "", quiet = false) {
  return html(`
    <section class="notice${quiet ? " is-quiet" : ""}">
      <div class="notice-head">
        <span class="notice-icon">${sized(icon, 18)}</span>
        <div class="notice-text">
          <div class="notice-title" data-field="title"></div>
          <div class="notice-body" data-field="body"></div>
          ${extra}
        </div>
      </div>
    </section>`);
}

const NOTICES = {
  input(handlers) {
    const box = noticeBox(
      icons.shieldAlert,
      `<div class="notice-actions">
        <button class="btn-small" type="button" data-field="helper">Control administrator windows</button>
        <button class="btn-small" type="button" data-field="remote-input">Open in Settings</button>
      </div>`
    );
    box.querySelector(".notice-icon").classList.add("is-attention");
    box.querySelector('[data-field="helper"]').addEventListener("click", handlers.openAdminHelper);
    box.querySelector('[data-field="remote-input"]').addEventListener("click", handlers.openRemoteInput);
    return box;
  },

  block_all() {
    return html(`
      <section class="notice">
        <div class="notice-head">
          <span class="notice-icon">${sized(icons.shieldAlert, 18)}</span>
          <div class="notice-text">
            <div class="notice-title">Block all incoming connections is on</div>
            <div class="notice-body">Windows Firewall is set to block all incoming connections, even for allowed apps, so your phone can't reach Synk. Turn off <strong>Block all incoming connections</strong> in Windows Security, under Firewall &amp; network protection.</div>
          </div>
        </div>
      </section>`);
  },

  rule(handlers) {
    const box = noticeBox(
      icons.shieldAlert,
      `<div class="notice-actions">
        <button class="btn-small" type="button" data-field="fix">${sized(icons.shield, 16)}<span>Fix</span></button>
      </div>
      <div class="notice-error" data-field="error" role="alert" hidden></div>`
    );
    const fix = box.querySelector('[data-field="fix"]');
    const label = fix.querySelector("span");
    const error = box.querySelector('[data-field="error"]');
    const fixState = { busy: false };
    fix.setAttribute("aria-describedby", "rule-body");
    box.querySelector('[data-field="body"]').id = "rule-body";
    fix.addEventListener("click", () =>
      guardInFlight(fix, fixState, async () => {
        setText(label, "Waiting for Windows…");
        error.hidden = true;
        try {
          const refused = await handlers.fixFirewallRule();
          if (refused) {
            setText(error, refused);
            error.hidden = false;
          }
        } finally {
          setText(label, "Fix");
        }
      })
    );
    return box;
  },

  public(handlers) {
    const box = html(`
      <section class="notice">
        <div class="notice-head">
          <span class="notice-icon is-attention">${sized(icons.hazard, 18)}</span>
          <div class="notice-text">
            <div class="notice-title" data-field="title"></div>
            <div class="notice-body" data-field="body"></div>
          </div>
        </div>
        <div class="notice-option">
          <div class="notice-option-title">My home network</div>
          <div class="notice-body">Set it to Private. Windows may ask for an administrator. Your phone's hotspot counts as your own network: Windows marks a hotspot Public the first time you join it.</div>
          <button class="btn-small notice-option-btn" type="button">Open network settings</button>
        </div>
        <div class="notice-option">
          <div class="notice-option-title">A shared network: café, hotel, school or office</div>
          <div class="notice-body">Leave it Public. Connect this PC to your phone's hotspot instead.</div>
        </div>
      </section>`);
    box.querySelector("button").addEventListener("click", handlers.openNetworkSettings);
    return box;
  },

  product: () => noticeBox(icons.info, "", true),
  vpn: () => noticeBox(icons.info, "", true),
  managed: () => noticeBox(icons.info, "", true),

  notepad(handlers) {
    const box = noticeBox(
      icons.fileText,
      `<div class="notice-actions">
        <button class="btn-small" type="button" data-field="slower">Type slower</button>
        <button class="btn-text" type="button" data-field="dismiss">Dismiss</button>
      </div>`
    );
    box.querySelector(".notice-icon").classList.add("is-attention");
    const state = { busy: false };
    const answer = (field, run) => {
      const button = box.querySelector(`[data-field="${field}"]`);
      button.addEventListener("click", () => guardInFlight(button, state, run));
    };
    answer("slower", () => handlers.updateSettings({ type_slower: true }));
    answer("dismiss", handlers.dismissNotepadNotice);
    return box;
  },

  crash(handlers) {
    const box = noticeBox(
      icons.bug,
      `<div class="notice-actions">
        <button class="btn-small" type="button" data-field="export">Export bug report</button>
        <button class="btn-text" type="button" data-field="dismiss">Dismiss</button>
      </div>`
    );
    const dismiss = box.querySelector('[data-field="dismiss"]');
    const dismissState = { busy: false };
    box.querySelector('[data-field="export"]').addEventListener("click", handlers.exportBugReport);
    dismiss.addEventListener("click", () => guardInFlight(dismiss, dismissState, handlers.dismissCrashNotice));
    return box;
  },
};

// Title and body of each notice; names from the system are set as text, never as markup.
function noticeText(notice) {
  switch (notice.kind) {
    case "input":
      return [
        notice.text,
        notice.block === 4
          ? "Turn it on in Settings to use your phone as a trackpad."
          : notice.block === 3
            ? "Unlock the PC to use your phone again."
            : "It clears by itself when that window closes.",
      ];
    case "rule":
      if (notice.body) return [notice.title, notice.body];
      return [
        notice.title,
        !notice.fixable
          ? "Your phone may not reach this PC until Synk is allowed in Windows Firewall."
          : notice.rule === "blocked"
            ? "Synk can remove the block rule and allow private networks instead. Windows will ask for an administrator."
            : "Your phone may not reach this PC until it is fixed. Windows will ask for an administrator.",
      ];
    case "public":
      return [notice.title, notice.body];
    case "product":
      return [`${notice.name} may block Synk`, "It is a firewall on this PC. If your phone cannot connect, allow Synk there."];
    case "vpn":
      return [
        `The VPN ${notice.name} is on`,
        "It can carry all traffic away from this network. If your phone cannot connect, turn on its LAN access or split tunnelling.",
      ];
    case "managed":
      return ["Your organization manages this PC's firewall", "Its settings may block Synk. If your phone cannot connect, ask your IT team."];
    case "notepad":
      return notice.text;
    case "crash":
      return ["Synk hit a problem", "A bug report helps fix it; it holds no keys or clipboard contents."];
    default:
      return null;
  }
}

// Notices under the connection card, most pressing first.
function homeNotices(snapshot) {
  const list = [];
  const blocked = inputBlockText(snapshot.input_block);
  if (blocked) list.push({ kind: "input", text: blocked, block: snapshot.input_block });
  const notepad = notepadNoticeText(snapshot.notepad_notice);
  if (notepad) list.push({ kind: "notepad", text: notepad });
  list.push(...networkNotices(snapshot.network, Boolean(snapshot.connected_peer)));
  if (snapshot.crashed_last_run === true) list.push({ kind: "crash" });
  return list;
}

export function createHomeView(handlers, countdowns) {
  const el = html(`
    <div class="view">
      <div class="view-scroll">
        <div class="home-stack">
          <section class="update-banner" id="update" hidden>
            <div class="update-row">
              <span class="update-icon">${icons.update}</span>
              <div class="update-text">
                <div class="update-title" id="update-title"></div>
                <button class="btn-link" type="button" id="btn-notes" aria-expanded="false" aria-controls="update-notes">What's new</button>
                <div class="update-sub" id="update-sub"></div>
                <div class="update-bar" id="update-bar" aria-hidden="true"><div class="update-fill"></div></div>
              </div>
              <button class="btn-text" type="button" id="btn-later">Skip this version</button>
              <button class="btn-attention" type="button" id="btn-install">Update</button>
            </div>
            <div class="update-notes" id="update-notes" hidden>
              <div class="update-notes-text" id="update-notes-text"></div>
              <button class="btn-link update-notes-link" type="button" id="btn-release-notes">See release notes${sized(icons.open, 14)}</button>
            </div>
          </section>

          <section class="conn-card" id="conn">
            <div class="conn-top">
              <span class="conn-dot" aria-hidden="true"></span>
              <div class="conn-text">
                <div class="conn-title" id="conn-title"></div>
                <div class="conn-sub" id="conn-sub"></div>
              </div>
              <button class="btn-text conn-toggle" type="button" id="btn-details" aria-expanded="false" aria-controls="conn-details">
                <span></span><span class="conn-chev"></span>
              </button>
            </div>
            <dl class="conn-details" id="conn-details" hidden>
              <dt>Address</dt><dd id="det-address"></dd>
              <dt>This PC</dt><dd id="det-pc"></dd>
              <dt>Encryption</dt><dd>mTLS 1.3 + ChaCha20</dd>
              <dt>Input</dt><dd id="det-input"></dd>
            </dl>
          </section>

          <div class="notices" id="notices"></div>
        </div>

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
            <button class="btn-primary" type="button" id="btn-pair-first">Pair new phone</button>
          </div>
        </section>

        <section class="section" id="latest" hidden>
          <div class="section-label">Latest transfer</div>
          <div class="t-list" id="latest-row"></div>
        </section>
      </div>

      <footer class="view-bar">
        <button class="bar-btn" type="button" id="btn-activity" data-opens="activity">
          ${icons.history}
          <span>Activity</span>
          <span class="new-dot" id="activity-dot" aria-hidden="true" hidden></span>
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
  const detailsButton = $("#btn-details");
  const notesButton = $("#btn-notes");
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
  const updateState = { busy: false };
  const laterButton = $("#btn-later");
  const installButton = $("#btn-install");
  laterButton.addEventListener(
    "click",
    () => last?.update && guardInFlight(laterButton, updateState, () => handlers.updateDismiss(last.update.version))
  );
  installButton.addEventListener("click", () => guardInFlight(installButton, updateState, handlers.updateInstall));
  $("#btn-release-notes").addEventListener("click", () => handlers.openLink("release_notes"));

  function renderDetails() {
    detailsButton.setAttribute("aria-expanded", String(detailsOpen));
    setText(detailsButton.firstElementChild, detailsOpen ? "Hide details" : "Details");
    detailsButton.lastElementChild.innerHTML = sized(detailsOpen ? icons.chevUp : icons.chevDown, 16);
    $("#conn-details").hidden = !detailsOpen;
  }
  detailsButton.addEventListener("click", () => {
    detailsOpen = !detailsOpen;
    renderDetails();
  });
  renderDetails();

  notesButton.addEventListener("click", () => {
    notesOpen = !notesOpen;
    notesButton.setAttribute("aria-expanded", String(notesOpen));
    $("#update-notes").hidden = !notesOpen;
  });

  function renderLatest(snapshot) {
    const row = latestTransfer(snapshot.transfers || []);
    const box = $("#latest-row");
    const hadFocus = box.contains(document.activeElement);
    $("#latest").hidden = !row;
    reconcile(box, row ? [row] : [], (t) => t.id, () => createTransferRow(handlers.transferAction), (el, t) =>
      updateTransferRow(el, t, isNew(t, snapshot.transfers_viewed_at))
    );
    if (hadFocus) keepFocus(() => $("#btn-activity"));
  }

  function renderSummary(snapshot) {
    const { parts, fresh } = transferSummary(snapshot);
    setParts(summary, parts);
    $("#activity-dot").hidden = !fresh;
  }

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
    const peers = Array.isArray(last.trusted_peers) ? last.trusted_peers : [];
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

  function renderConnection(snapshot) {
    const peer = snapshot.connected_peer;
    const { device, network } = snapshot.config;
    const error = snapshot.listen_error;
    const card = $("#conn");
    card.classList.toggle("is-live", Boolean(peer));
    card.classList.toggle("has-error", Boolean(error));
    const title = peer ? `Connected to ${peer.device_name}` : error ? "Not listening" : "Not connected";
    setText($("#conn-title"), title);
    $("#conn-title").title = title;
    setParts(
      $("#conn-sub"),
      peer ? delayParts(peer.delay_ms) : error ? [error] : [`Open Synk on your phone and tap ${device.name}`]
    );
    setParts($("#det-address"), peer ? [[peer.ip]] : ["None yet"]);
    setParts($("#det-pc"), [device.name, SEP, "port ", [String(network.control_port)]]);
    setParts($("#det-input"), inputParts(snapshot));
  }

  function renderUpdate(snapshot) {
    const banner = updateBanner(snapshot.update);
    const hadFocus = $("#update").contains(document.activeElement);
    $("#update").hidden = !banner;
    if (!banner) {
      notesOpen = false;
      notesButton.setAttribute("aria-expanded", "false");
      $("#update-notes").hidden = true;
      if (hadFocus) keepFocus(() => detailsButton);
      return;
    }
    setParts($("#update-title"), banner.title);
    const hasNotes = Boolean(banner.notes);
    const showNotes = hasNotes && notesOpen;
    notesButton.hidden = !hasNotes;
    notesButton.setAttribute("aria-expanded", String(showNotes));
    $("#update-notes").hidden = !showNotes;
    const notesText = typeof snapshot.update.notes === "string" ? snapshot.update.notes.trim() : "";
    const notesBody = $("#update-notes-text");
    notesBody.hidden = !notesText;
    setText(notesBody, notesText);
    $("#update-sub").hidden = !banner.sub;
    if (banner.sub) setParts($("#update-sub"), banner.sub);
    $("#update-bar").hidden = banner.percent === undefined;
    if (banner.percent !== undefined) $(".update-fill").style.transform = `scaleX(${banner.percent / 100})`;
    $("#btn-later").hidden = !banner.actions.includes("later");
    $("#btn-install").hidden = !banner.actions.includes("install");
    setText($("#btn-install"), snapshot.update.state === "failed" ? "Try again" : "Update");
    if (hadFocus) keepFocus(() => detailsButton);
  }

  function firstVisibleButton(node) {
    for (const button of node.querySelectorAll("button")) {
      if (button.offsetParent !== null) return button;
    }
    return null;
  }

  function nextNoticeControl(container, index) {
    const boxes = [...container.children];
    for (let i = Math.min(index, boxes.length - 1); i >= 0 && i < boxes.length; i += 1) {
      const button = firstVisibleButton(boxes[i]);
      if (button) return button;
    }
    for (let i = Math.min(index - 1, boxes.length - 1); i >= 0; i -= 1) {
      const button = firstVisibleButton(boxes[i]);
      if (button) return button;
    }
    return detailsButton;
  }

  function renderNotices(snapshot) {
    const list = homeNotices(snapshot);
    const container = $("#notices");
    const focusedNotice = document.activeElement?.closest?.("#notices > .notice");
    const focusedIndex = focusedNotice ? [...container.children].indexOf(focusedNotice) : -1;
    reconcile(
      container,
      list,
      (n) => n.kind,
      (n) => NOTICES[n.kind](handlers),
      (box, n) => {
        const text = noticeText(n);
        if (text) {
          setText(box.querySelector('[data-field="title"]'), text[0]);
          setText(box.querySelector('[data-field="body"]'), text[1]);
        }
        if (n.kind === "rule") {
          box.querySelector('[data-field="fix"]').parentElement.hidden = !n.fixable;
          if (!n.fixable) box.querySelector('[data-field="error"]').hidden = true;
        }
        if (n.kind === "input") {
          const isRemoteOff = n.block === 4;
          const showHelper = offersAdminHelper(snapshot);
          const helperBtn = box.querySelector('[data-field="helper"]');
          const remoteBtn = box.querySelector('[data-field="remote-input"]');
          helperBtn.hidden = !showHelper;
          remoteBtn.hidden = !isRemoteOff;
          helperBtn.parentElement.hidden = !showHelper && !isRemoteOff;
        }
      }
    );
    container.hidden = list.length === 0;
    if (focusedIndex !== -1) keepFocus(() => nextNoticeControl(container, focusedIndex));
  }

  return {
    el,

    update(snapshot) {
      last = snapshot;
      renderUpdate(snapshot);
      renderConnection(snapshot);
      renderNotices(snapshot);

      const peers = Array.isArray(snapshot.trusted_peers) ? snapshot.trusted_peers : [];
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
          setText(row.querySelector('[data-field="status"]'), peerStatusText(d, active));
          row.classList.toggle("is-active", active);
          row.querySelector("button").setAttribute("aria-label", `Forget ${d.device_name}`);
        }
      );
      renderPairingRow();
      peerList.hidden = rows.length === 0;
      $("#peer-empty").hidden = rows.length > 0;
      $("#btn-pair").hidden = pairing || peers.length === 0;

      renderSummary(snapshot);
      renderLatest(snapshot);
    },

    transfer(_row, snapshot) {
      renderSummary(snapshot);
      renderLatest(snapshot);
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
