import { icons, sized } from "../icons.js";
import { SEP, formatClock, html, setParts, setText } from "../dom.js";

// One row per TransferRow (files contract). A row is built once per id and then patched in place, so a
// progress event never rebuilds the list, moves the scroll position or drops focus.

const MIB = 1024 * 1024;
const UNITS = ["B", "KB", "MB", "GB", "TB"];

// Actions per state: at most two shown on the row, since a third wraps its meta line in a narrow window; the rest
// behind More. A click on a done row opens it, so Open is in More, for the keyboard. `copy` and `delete` (to the
// Recycle Bin) only for rows this PC received.
const RUNNING = {
  queued: ["cancel"],
  active: ["pause", "cancel"],
  paused: ["resume", "cancel"],
};

const ACTION_UI = {
  pause: [icons.pause, "Pause"],
  resume: [icons.play, "Resume"],
  cancel: [icons.x, "Cancel"],
  retry: [icons.retry, "Retry"],
  remove: [icons.listX, "Remove from list"],
  copy: [icons.copy, "Copy"],
  open: [icons.open, "Open"],
  reveal: [icons.folderOpen, "Show in folder"],
  delete: [icons.trash, "Move to the Recycle Bin"],
};

export const IN_PROGRESS = new Set(["queued", "active", "paused"]);

// { shown, more }: the row's own buttons, and what the More menu holds.
export function actionsFor(row) {
  if (RUNNING[row.state]) return { shown: RUNNING[row.state], more: [] };
  const received = row.direction === "in";
  const more = received ? ["delete", "remove"] : ["remove"];
  if (row.state !== "done") return { shown: ["retry"], more };
  return { shown: received ? ["copy", "reveal"] : ["reveal"], more: ["open", ...more] };
}

// A row that arrived since the user last looked at the transfers (`viewedAt`, unix seconds).
export const isNew = (row, viewedAt) => row.direction === "in" && row.state === "done" && row.finished_at > viewedAt;

export const actionLabel = (row, action) => (action === "delete" ? deleteLabel(row) : ACTION_UI[action][1]);

export const actionIcon = (action) => ACTION_UI[action][0];

// What Delete does with a received row, in words: a failed or cancelled file only has a partial download.
function deleteLabel(row) {
  if (row.state === "done") return "Move to the Recycle Bin";
  return row.category === "folders" ? "Move what it saved to the Recycle Bin" : "Discard the partial download";
}

const unitIndex = (bytes) => Math.min(UNITS.length - 1, Math.max(0, Math.floor(Math.log(Math.max(bytes, 1)) / Math.log(1024))));

// One decimal below 10 ("3.2 GB"), whole numbers above ("233 MB").
function inUnit(bytes, index) {
  const value = bytes / 1024 ** index;
  return index === 0 || value >= 10 ? Math.round(value).toString() : value.toFixed(1);
}

export function formatBytes(bytes) {
  const index = unitIndex(bytes);
  return `${inUnit(bytes, index)} ${UNITS[index]}`;
}

// "1.2 of 3.2 GB": both figures in the total's unit.
function progressParts(done, total) {
  const index = unitIndex(total);
  return [[inUnit(done, index)], " of ", [`${inUnit(total, index)} ${UNITS[index]}`]];
}

export const formatRate = (bytesPerSec) => `${(bytesPerSec / MIB).toFixed(1)} MB/s`;

export function formatEta(secs) {
  if (typeof secs !== "number" || !Number.isFinite(secs) || secs < 0) return "";
  const whole = Math.round(secs);
  if (whole < 60) return `${Math.max(1, whole)} s`;
  const minutes = Math.round(whole / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest ? `${hours} h ${rest} min` : `${hours} h`;
}

// Status and trailing text as setParts parts; the daemon's reasons stay plain text.
function statusParts(row) {
  const sending = row.direction === "out";
  switch (row.state) {
    case "queued":
      return [row.reason || "Queued"];
    case "active":
      return [sending ? "Sending " : "Receiving ", ...progressParts(row.done_bytes, row.total_bytes)];
    case "paused":
      return ["Paused at ", ...progressParts(row.done_bytes, row.total_bytes)];
    case "done":
      return [sending ? "Sent" : "Received", SEP, [formatBytes(row.total_bytes)]];
    case "failed":
      return [row.reason || "Failed"];
    default:
      return [row.reason || "Cancelled"];
  }
}

// What sits at the right of a running row's readout; a finished row has none.
function trailingParts(row) {
  if (row.state === "active") {
    const eta = formatEta(row.eta_secs);
    return eta ? [[formatRate(row.bytes_per_sec)], SEP, [eta], " left"] : [[formatRate(row.bytes_per_sec)]];
  }
  if (row.state === "queued") return [[formatBytes(row.total_bytes)]];
  return [];
}

// A finished row's one meta line: its status, then the time it ended.
function metaParts(row) {
  if (IN_PROGRESS.has(row.state)) return statusParts(row);
  const time = formatClock(row.finished_at || row.started_at);
  return time ? [...statusParts(row), SEP, [time]] : statusParts(row);
}

// `onAction(id, action, button)` gets each action button, More included, and "open" for a click on a row that is
// done. With `onSelect(id, event)` finished rows can be selected: it gets a click on the icon (which gives way to a
// checkbox on hover, on focus and while anything is selected), one with Shift or Ctrl, and every click while
// anything is selected. Without it the row has no checkbox and no More.
export function createTransferRow(onAction, onSelect) {
  const el = html(`
    <div class="t-row">
      <div class="row-icon t-icon">
        <span class="t-glyph"></span>
        <span class="new-dot" role="img" aria-label="New" hidden></span>
        <button class="t-check" type="button" role="checkbox" aria-checked="false" hidden><span class="t-box">${icons.check}</span></button>
      </div>
      <div class="t-name"><span class="t-name-text"></span><span class="t-count"></span></div>
      <div class="t-actions"></div>
      <div class="t-bar" aria-hidden="true"><div class="t-fill"></div></div>
      <div class="t-meta"><span class="t-status"></span><span class="t-rate"></span></div>
    </div>`);
  el._parts = {
    glyph: el.querySelector(".t-glyph"),
    dot: el.querySelector(".new-dot"),
    check: el.querySelector(".t-check"),
    name: el.querySelector(".t-name-text"),
    count: el.querySelector(".t-count"),
    actions: el.querySelector(".t-actions"),
    bar: el.querySelector(".t-bar"),
    fill: el.querySelector(".t-fill"),
    status: el.querySelector(".t-status"),
    rate: el.querySelector(".t-rate"),
  };
  el._parts.actions.addEventListener("click", (event) => {
    const button = event.target.closest("button[data-action]");
    if (button) onAction(el.dataset.id, button.dataset.action, button);
  });
  el._selectable = Boolean(onSelect);
  // Pressing a button and sliding off it to take that back ends as a click on the row, which must not open it.
  const control = (event) => event.target.closest(".t-actions, .t-icon");
  let pressed = null;
  el.addEventListener("pointerdown", (event) => {
    pressed = control(event);
  });
  el.addEventListener("click", (event) => {
    const clicked = control(event);
    if (clicked === el._parts.actions || (event.detail && pressed && pressed !== clicked)) return;
    const selects = clicked || event.shiftKey || event.ctrlKey || el.closest(".is-selecting");
    if (onSelect && selects) {
      if (el.classList.contains("is-selectable")) onSelect(el.dataset.id, event);
    } else if (el.dataset.state === "done" && event.detail < 2) {
      // The second click of a double click does not open it again.
      onAction(el.dataset.id, "open");
    }
  });
  if (!onSelect) {
    el._parts.name.addEventListener("keydown", (event) => {
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      if (!event.repeat) onAction(el.dataset.id, "open");
    });
  }
  return el;
}

// The one row Home shows: what is moving now, else the newest, or the one that finished last when that is over too
// (a long transfer ends after a short one that began later).
export function latestTransfer(transfers) {
  const latest = transfers.find((t) => t.state === "active") ?? transfers[0];
  if (!latest?.finished_at) return latest;
  return transfers.reduce((last, t) => (t.finished_at > last.finished_at ? t : last));
}

export function setSelected(el, selected) {
  el.classList.toggle("is-selected", selected);
  el._parts.check.setAttribute("aria-checked", String(selected));
}

function actionButton(action, label, icon, name) {
  const button = html(`<button class="icon-btn" type="button" data-action="${action}">${sized(icon, 18)}</button>`);
  button.setAttribute("aria-label", `${label} ${name}`);
  button.title = label;
  return button;
}

function renderActions(el, row) {
  const { actions } = el._parts;
  const hadFocus = actions.contains(document.activeElement);
  const { shown, more } = actionsFor(row);
  const buttons = shown.map((action) => actionButton(action, actionLabel(row, action), actionIcon(action), row.name));
  if (more.length && el._selectable) {
    const button = actionButton("more", "More actions", icons.more, `for ${row.name}`);
    button.setAttribute("aria-haspopup", "menu");
    button.setAttribute("aria-expanded", "false");
    buttons.push(button);
  }
  actions.replaceChildren(...buttons);
  if (hadFocus) actions.firstElementChild?.focus();
}

export function updateTransferRow(el, row, fresh) {
  const p = el._parts;
  p.dot.hidden = !fresh;
  el.dataset.id = row.id;
  el._row = row;
  const actionsKey = `${row.state}|${row.direction}|${row.category}|${row.name}`;
  if (el._actionsKey !== actionsKey) {
    el._actionsKey = actionsKey;
    renderActions(el, row);
  }
  if (el.dataset.state !== row.state || el.dataset.direction !== row.direction) {
    el.dataset.state = row.state;
    el.dataset.direction = row.direction;
    const finished = !IN_PROGRESS.has(row.state);
    el.classList.toggle("is-finished", finished);
    el.classList.toggle("is-selectable", finished && el._selectable);
    p.check.hidden = !(finished && el._selectable);
    // Without a More menu to hold Open, the name opens the row from the keyboard.
    if (row.state === "done" && !el._selectable) {
      p.name.tabIndex = 0;
      p.name.setAttribute("role", "button");
      p.name.setAttribute("aria-label", `Open ${row.name}`);
    }
  }
  if (el.dataset.category !== row.category) {
    el.dataset.category = row.category;
    p.glyph.innerHTML =
      row.category === "pictures" ? icons.image : Object.hasOwn(icons, row.category) ? icons[row.category] : icons.other;
  }
  setText(p.name, row.name);
  if (p.check.getAttribute("aria-label") !== `Select ${row.name}`) p.check.setAttribute("aria-label", `Select ${row.name}`);
  const peer = row.peer ? `\n${row.direction === "out" ? "To" : "From"} ${row.peer}` : "";
  if (p.name.parentElement.title !== row.name + peer) p.name.parentElement.title = row.name + peer;
  setParts(p.count, row.files > 1 ? [[row.files.toLocaleString()], " files"] : []);
  p.count.hidden = !(row.files > 1);

  const showBar = row.state === "active" || row.state === "paused";
  p.bar.hidden = !showBar;
  if (showBar) {
    const pct = row.total_bytes > 0 ? Math.min(100, (row.done_bytes / row.total_bytes) * 100) : 0;
    p.fill.style.transform = `scaleX(${(pct / 100).toFixed(4)})`;
  }
  setParts(p.status, metaParts(row));
  p.status.title = p.status.textContent;
  setParts(p.rate, trailingParts(row));
}
