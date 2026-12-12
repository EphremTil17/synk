import { icons } from "../icons.js";
import { formatClock, html, reconcile, setParts, setText } from "../dom.js";
import { IN_PROGRESS, createTransferRow, setSelected, updateTransferRow } from "./transfer_row.js";

// The tab last shown, kept while the app runs.
let openTab = "transfers";

const ACTIVITY_ICONS = {
  clipboard: icons.clipboard,
  image: icons.image,
  file: icons.download,
  input: icons.pointer,
  error: icons.alert,
};

const items = (count) => (count === 1 ? "item" : "items");

// "a", "a and b", "a, b and c".
function joinAnd(parts) {
  return parts.length < 2 ? parts.join("") : `${parts.slice(0, -1).join(", ")} and ${parts.at(-1)}`;
}

// What Delete does with a finished row: what a received row saved goes to the Recycle Bin (a file or folder,
// or the files a failed or cancelled folder saved); a failed or cancelled file's partial download is
// discarded; a sent row only leaves the list, so a sent file's original is never touched.
const recycles = (t) => t.direction === "in" && (t.state === "done" || t.category === "folders");
const discards = (t) => t.direction === "in" && !recycles(t);

// What Delete does with the selection, as setParts parts.
function selectionSummary(rows) {
  const recycle = rows.filter(recycles).length;
  const discard = rows.filter(discards).length;
  const sent = rows.filter((t) => t.direction === "out").length;
  const clauses = [];
  if (recycle) clauses.push([[String(recycle)], ` ${items(recycle)} ${recycle === 1 ? "goes" : "go"} to the Recycle Bin`]);
  if (discard) clauses.push([[String(discard)], ` partial ${discard === 1 ? "download is" : "downloads are"} discarded`]);
  if (sent) clauses.push([[String(sent)], ` sent ${items(sent)} only ${sent === 1 ? "leaves" : "leave"} the list`]);
  return clauses.flatMap((clause, i) => (i ? [", ", ...clause] : clause));
}

function createEventRow(kind) {
  return html(`
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${ACTIVITY_ICONS[kind] || icons.phone}</div>
        <div class="row-text">
          <div class="row-title" data-field="summary"></div>
        </div>
      </div>
      <span class="activity-time num" data-field="time"></span>
    </div>`);
}

export function createActivityView(handlers) {
  const el = html(`
    <div class="view">
      <div class="view-head">
        <div class="page-header" id="head-page">
          <div class="page-title-group">
            <button class="back-btn" type="button" aria-label="Back">${icons.back}</button>
            <h1 class="page-title">Activity</h1>
          </div>
          <button class="icon-btn" type="button" id="btn-received" aria-label="Open received files" title="Open received files">
            ${icons.download}
          </button>
        </div>
        <div class="page-header select-head" id="head-select" hidden>
          <div class="page-title-group">
            <button class="back-btn" type="button" id="btn-unselect" aria-label="Clear the selection" title="Clear the selection (Esc)">${icons.x}</button>
            <h1 class="page-title" id="select-count" aria-live="polite"></h1>
          </div>
          <div class="select-actions">
            <button class="btn-text" type="button" id="btn-select-all" title="Select all (Ctrl+A)">Select all</button>
            <button class="icon-btn" type="button" id="btn-unlist" aria-label="Remove from list" title="Remove from list">${icons.listX}</button>
            <button class="icon-btn is-danger" type="button" id="btn-recycle" aria-label="Move to the Recycle Bin" title="Move to the Recycle Bin (Delete)">${icons.trash}</button>
          </div>
        </div>
        <div class="segmented" id="tabs">
          <button type="button" data-tab="transfers">Transfers</button>
          <button type="button" data-tab="other">Other activity</button>
        </div>
        <div class="select-summary" id="select-summary" hidden><span></span></div>
      </div>

      <div class="view-scroll">
        <div data-panel="transfers">
          <section class="section" id="sec-progress">
            <div class="section-head"><div class="section-label">In progress</div></div>
            <div class="t-list" id="list-progress"></div>
          </section>
          <section class="section" id="sec-finished">
            <div class="section-head">
              <div class="section-label">Finished</div>
              <button class="btn-text" type="button" id="btn-clear">Clear finished</button>
            </div>
            <div class="t-list" id="list-finished"></div>
          </section>
          <div class="empty-note" id="transfers-empty">Nothing sent or received yet. Drop files on Home to send them to your phone.</div>
        </div>
        <div data-panel="other">
          <div class="row-list" id="event-list"></div>
          <div class="empty-note" id="events-empty">Clipboard, pairing and connection events will appear here.</div>
        </div>
      </div>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const progressList = $("#list-progress");
  const finishedList = $("#list-finished");
  const scroller = $(".view-scroll");

  // The selection: ids of finished rows, and the row a Shift-click range starts from.
  const selected = new Set();
  let anchor = null;
  let finished = [];

  // Finished rows in the order shown.
  const finishedIds = () => finished.map((t) => t.id);

  function renderSelection() {
    const shown = new Set(finishedIds());
    for (const id of selected) if (!shown.has(id)) selected.delete(id);
    const rows = finished.filter((t) => selected.has(t.id));
    const selecting = rows.length > 0;
    el.classList.toggle("is-selecting", selecting);
    $("#head-page").hidden = selecting;
    $("#tabs").hidden = selecting;
    $("#head-select").hidden = !selecting;
    $("#select-summary").hidden = !selecting;
    for (const [id, row] of finishedList._rows || []) setSelected(row, selected.has(id));
    if (!selecting) return;
    setParts($("#select-count"), [[String(rows.length)], " selected"]);
    setParts($("#select-summary > span"), selectionSummary(rows));
    $("#btn-select-all").hidden = rows.length === finished.length;
    // Without anything received in it, Delete only takes rows off the list: Remove from list says that.
    const recycle = $("#btn-recycle");
    recycle.hidden = !rows.some((t) => t.direction === "in");
    const label = rows.some(recycles) ? "Move to the Recycle Bin" : "Discard the partial downloads";
    recycle.setAttribute("aria-label", label);
    recycle.title = `${label} (Delete)`;
  }

  // When the focused control was hidden or removed, focus moves to `next()`, so the keyboard stays in place.
  function keepFocus(next) {
    const active = document.activeElement;
    if (active && active !== document.body && active.isConnected && active.offsetParent !== null) return;
    next()?.focus();
  }

  const backButton = () => $("#head-page .back-btn");

  // The checkbox of the finished row now at `index` (the last when fewer are left), or Back.
  function checkboxAt(index) {
    const rows = [...finishedList.children];
    return rows[Math.min(Math.max(index, 0), rows.length - 1)]?.querySelector(".t-check") || backButton();
  }

  // Where focus goes back to after rows leave: the focused row's place, else the place of row `id`.
  function placeOf(id) {
    const at = [...finishedList.children].indexOf(document.activeElement?.closest?.(".t-row"));
    return at === -1 ? finishedIds().indexOf(id) : at;
  }

  function clearSelection() {
    selected.clear();
    anchor = null;
    renderSelection();
    keepFocus(backButton);
  }

  function selectAll() {
    for (const id of finishedIds()) selected.add(id);
    renderSelection();
    keepFocus(() => $("#btn-unselect"));
  }

  // A click toggles the row; Shift-click selects every finished row from the last one clicked to this one.
  function onSelect(id, event) {
    const order = finishedIds();
    const from = anchor === null ? -1 : order.indexOf(anchor);
    if (event.shiftKey && from !== -1) {
      const to = order.indexOf(id);
      for (const each of order.slice(Math.min(from, to), Math.max(from, to) + 1)) selected.add(each);
    } else {
      if (selected.has(id)) selected.delete(id);
      else selected.add(id);
      anchor = id;
    }
    renderSelection();
  }

  // While a delete runs, its buttons say so and do nothing more; they stay focusable, so the focus
  // stays where it was.
  let busy = false;
  async function deleting(run) {
    if (busy) return undefined;
    busy = true;
    const buttons = [$("#btn-recycle"), $("#btn-unlist")];
    for (const button of buttons) button.setAttribute("aria-disabled", "true");
    finishedList.setAttribute("aria-busy", "true");
    try {
      return await run();
    } finally {
      busy = false;
      for (const button of buttons) button.removeAttribute("aria-disabled");
      finishedList.removeAttribute("aria-busy");
    }
  }

  // With `recycle`, what received rows saved goes to the Recycle Bin and their partial downloads are
  // discarded; sent rows, and every row without it, only leave the list. Rows selected meanwhile stay selected.
  async function deleteSelected(recycle) {
    const ids = finishedIds().filter((id) => selected.has(id));
    if (!ids.length) return;
    const place = placeOf(ids[0]);
    if (!(await deleting(() => handlers.deleteTransfers(ids, recycle)))) return;
    for (const id of ids) selected.delete(id);
    renderSelection();
    keepFocus(() => checkboxAt(place));
  }

  async function deleteRow(id) {
    const place = placeOf(id);
    if (await deleting(() => handlers.deleteTransfers([id], true))) keepFocus(() => checkboxAt(place));
  }

  const onAction = (id, action) => {
    if (action === "delete") deleteRow(id);
    else handlers.transferAction(id, action);
  };

  function showTab(name) {
    openTab = name;
    for (const tab of el.querySelectorAll("[data-tab]")) tab.setAttribute("aria-pressed", String(tab.dataset.tab === name));
    for (const panel of el.querySelectorAll("[data-panel]")) panel.hidden = panel.dataset.panel !== name;
    scroller.scrollTop = 0;
  }

  $(".back-btn").addEventListener("click", handlers.goHome);
  $("#btn-received").addEventListener("click", handlers.openDownloads);
  $("#btn-clear").addEventListener("click", handlers.clearTransfers);
  $("#btn-unselect").addEventListener("click", clearSelection);
  $("#btn-select-all").addEventListener("click", selectAll);
  $("#btn-unlist").addEventListener("click", () => deleteSelected(false));
  $("#btn-recycle").addEventListener("click", () => deleteSelected(true));
  for (const tab of el.querySelectorAll("[data-tab]")) tab.addEventListener("click", () => showTab(tab.dataset.tab));
  showTab(openTab);

  function renderTransfers(transfers) {
    const progress = transfers.filter((t) => IN_PROGRESS.has(t.state));
    finished = transfers.filter((t) => !IN_PROGRESS.has(t.state));
    for (const [list, rows] of [
      [progressList, progress],
      [finishedList, finished],
    ]) {
      reconcile(list, rows, (t) => t.id, () => createTransferRow(onAction, onSelect), updateTransferRow);
    }
    $("#sec-progress").hidden = progress.length === 0;
    $("#sec-finished").hidden = finished.length === 0;
    $("#transfers-empty").hidden = transfers.length > 0;
    renderSelection();
  }

  return {
    el,

    update(snapshot) {
      renderTransfers(snapshot.transfers);

      reconcile(
        $("#event-list"),
        snapshot.recent_activity,
        (item) => `${item.kind}:${item.timestamp_unix}:${item.summary}`,
        (item) => createEventRow(item.kind),
        (row, item) => {
          setText(row.querySelector('[data-field="summary"]'), item.summary);
          setText(row.querySelector('[data-field="time"]'), formatClock(item.timestamp_unix));
        }
      );
      $("#event-list").hidden = snapshot.recent_activity.length === 0;
      $("#events-empty").hidden = snapshot.recent_activity.length > 0;
    },

    // A progress event patches its row in place; a new row or one that changed section goes through the
    // keyed update, which keeps every other row's element.
    transfer(row, snapshot, added) {
      const list = IN_PROGRESS.has(row.state) ? progressList : finishedList;
      const el = !added && list._rows?.get(row.id);
      if (el) updateTransferRow(el, row);
      else renderTransfers(snapshot.transfers);
    },

    // Ctrl+A selects every finished transfer (by the key's place, whatever the keyboard layout), Delete moves
    // the selection to the Recycle Bin once however long it is held, Esc clears it. True when the key was used.
    keydown(event) {
      if (openTab !== "transfers") return false;
      if (event.code === "KeyA" && (event.ctrlKey || event.metaKey) && !event.altKey && finished.length) {
        selectAll();
        return true;
      }
      if (!selected.size) return false;
      if (event.key === "Escape") {
        clearSelection();
        return true;
      }
      if (event.key === "Delete") {
        if (!event.repeat) deleteSelected(true);
        return true;
      }
      return false;
    },

    tick() {},
  };
}
