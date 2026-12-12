import { icons } from "../icons.js";
import { SEP, formatClock, html, setParts, setText } from "../dom.js";

// One row per TransferRow (files contract). A row is built once per id and then patched in place, so a
// progress event never rebuilds the list, moves the scroll position or drops focus.

const MIB = 1024 * 1024;
const UNITS = ["B", "KB", "MB", "GB", "TB"];

// Actions per state, in the contract's order; `reveal` and `delete` (to the Recycle Bin) only for rows this
// PC received.
const ACTIONS = {
  queued: ["cancel"],
  active: ["pause", "cancel"],
  paused: ["resume", "cancel"],
  failed: ["retry", "remove"],
  done: ["open", "reveal", "delete", "remove"],
  cancelled: ["retry", "remove"],
};
const RECEIVED_ONLY = new Set(["reveal", "delete"]);

const ACTION_UI = {
  pause: [icons.pause, "Pause"],
  resume: [icons.play, "Resume"],
  cancel: [icons.x, "Cancel"],
  retry: [icons.retry, "Retry"],
  remove: [icons.listX, "Remove from list"],
  open: [icons.open, "Open"],
  reveal: [icons.folderOpen, "Show in folder"],
  delete: [icons.trash, "Move to the Recycle Bin"],
};

export const IN_PROGRESS = new Set(["queued", "active", "paused"]);

export function actionsFor(row) {
  const actions = ACTIONS[row.state] || [];
  if (row.direction !== "in") return actions.filter((a) => !RECEIVED_ONLY.has(a));
  // A failed or cancelled row can be deleted too: a folder's saved files go to the Recycle Bin, and what
  // was kept to resume is discarded.
  const stopped = row.state === "failed" || row.state === "cancelled";
  return stopped ? ["retry", "delete", "remove"] : actions;
}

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

function formatEta(secs) {
  if (secs === null || secs === undefined) return "";
  if (secs < 60) return `${Math.max(1, Math.round(secs))} s`;
  if (secs < 3600) return `${Math.round(secs / 60)} min`;
  return `${Math.floor(secs / 3600)} h ${Math.round((secs % 3600) / 60)} min`;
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

function trailingParts(row) {
  if (row.state === "active") {
    const eta = formatEta(row.eta_secs);
    return eta ? [[formatRate(row.bytes_per_sec)], SEP, [eta], " left"] : [[formatRate(row.bytes_per_sec)]];
  }
  if (row.state === "queued") return [[formatBytes(row.total_bytes)]];
  if (row.state === "paused") return [];
  return [[formatClock(row.finished_at || row.started_at)]];
}

// A finished row can be selected: `onSelect(id, event)` gets a click on the row or its checkbox (the
// category icon gives way to the checkbox on hover, on focus and while anything is selected).
export function createTransferRow(onAction, onSelect) {
  const el = html(`
    <div class="t-row">
      <div class="row-icon t-icon">
        <span class="t-glyph"></span>
        <button class="t-check" type="button" role="checkbox" aria-checked="false" hidden><span class="t-box">${icons.check}</span></button>
      </div>
      <div class="t-name"><span class="t-name-text"></span><span class="t-count"></span></div>
      <div class="t-actions"></div>
      <div class="t-bar" aria-hidden="true"><div class="t-fill"></div></div>
      <div class="t-meta"><span class="t-status"></span><span class="t-rate"></span></div>
    </div>`);
  el._parts = {
    glyph: el.querySelector(".t-glyph"),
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
    if (button) onAction(el.dataset.id, button.dataset.action);
  });
  el.addEventListener("click", (event) => {
    if (el.classList.contains("is-selectable") && !event.target.closest(".t-actions")) onSelect(el.dataset.id, event);
  });
  return el;
}

export function setSelected(el, selected) {
  el.classList.toggle("is-selected", selected);
  el._parts.check.setAttribute("aria-checked", String(selected));
}

function renderActions(el, row) {
  const { actions } = el._parts;
  const hadFocus = actions.contains(document.activeElement);
  actions.replaceChildren(
    ...actionsFor(row).map((action) => {
      const [icon, fixed] = ACTION_UI[action];
      const label = action === "delete" ? deleteLabel(row) : fixed;
      const danger = action === "delete" ? " is-danger" : "";
      const button = html(`<button class="icon-btn${danger}" type="button" data-action="${action}">${icon}</button>`);
      button.setAttribute("aria-label", `${label} ${row.name}`);
      button.title = label;
      return button;
    })
  );
  if (hadFocus) actions.firstElementChild?.focus();
}

export function updateTransferRow(el, row) {
  const p = el._parts;
  el.dataset.id = row.id;
  if (el.dataset.state !== row.state || el.dataset.direction !== row.direction) {
    el.dataset.state = row.state;
    el.dataset.direction = row.direction;
    renderActions(el, row);
    const selectable = !IN_PROGRESS.has(row.state);
    el.classList.toggle("is-selectable", selectable);
    p.check.hidden = !selectable;
  }
  if (el.dataset.category !== row.category) {
    el.dataset.category = row.category;
    p.glyph.innerHTML = row.category === "pictures" ? icons.image : icons[row.category] || icons.other;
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
  setParts(p.status, statusParts(row));
  p.status.title = p.status.textContent;
  setParts(p.rate, trailingParts(row));
}
