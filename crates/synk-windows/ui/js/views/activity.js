import { icons, sized } from "../icons.js";
import { formatClock, html, keepFocus, reconcile, setParts, setText } from "../dom.js";
import { IN_PROGRESS, actionIcon, actionLabel, actionsFor, createTransferRow, setSelected, updateTransferRow } from "./transfer_row.js";

// The tab last shown, kept while the app runs.
let openTab = "transfers";

const ACTIVITY_ICONS = {
  clipboard: icons.clipboard,
  image: icons.image,
  file: icons.download,
  input: icons.shieldAlert,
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
  const icon = Object.hasOwn(ACTIVITY_ICONS, kind) ? ACTIVITY_ICONS[kind] : icons.phone;
  return html(`
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icon}</div>
        <div class="row-text">
          <div class="row-title" data-field="summary"></div>
        </div>
      </div>
      <span class="activity-time" data-field="time"></span>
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
          <div class="section-head" id="events-head">
            <div class="section-label">Recent</div>
            <button class="btn-text" type="button" id="btn-clear-events">Clear</button>
          </div>
          <div class="row-list event-list" id="event-list"></div>
          <div class="empty-note" id="events-empty">Clipboard, pairing and connection events will appear here.</div>
        </div>
      </div>
      <div class="menu" role="menu" id="row-menu" hidden></div>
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
    if (selecting) closeMenu(false);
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
    closeMenu(false);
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

  // The More menu of one row: the actions that do not fit on it. Arrow keys move through it; Esc, Tab, a click
  // elsewhere or a scroll close it.
  const menu = $("#row-menu");
  let menuOwner = null;

  function closeMenu(refocus) {
    if (!menuOwner) return;
    const owner = menuOwner;
    menuOwner = null;
    menu.hidden = true;
    menu.replaceChildren();
    owner.setAttribute("aria-expanded", "false");
    owner.closest(".t-row")?.classList.remove("menu-open");
    if (refocus && owner.isConnected) owner.focus();
  }

  function openMenu(button, id) {
    const row = button.closest(".t-row")?._row;
    if (!row) return;
    const reopen = menuOwner === button;
    closeMenu(false);
    if (reopen) return;
    menu.replaceChildren(
      ...actionsFor(row).more.map((action) => {
        const item = html(`<button class="menu-item" type="button" role="menuitem" tabindex="-1">${sized(actionIcon(action), 16)}<span></span></button>`);
        item.lastElementChild.textContent = actionLabel(row, action);
        item.addEventListener("click", () => {
          closeMenu(true);
          onAction(id, action);
        });
        return item;
      })
    );
    menuOwner = button;
    button.setAttribute("aria-expanded", "true");
    button.closest(".t-row").classList.add("menu-open");
    menu.setAttribute("aria-label", `More actions for ${row.name}`);
    menu.hidden = false;
    const at = button.getBoundingClientRect();
    const height = menu.offsetHeight;
    const below = at.bottom + 4 + height <= window.innerHeight - 8;
    menu.style.left = `${Math.max(8, at.right - menu.offsetWidth)}px`;
    menu.style.top = `${below ? at.bottom + 4 : Math.max(8, at.top - 4 - height)}px`;
    menu.firstElementChild?.focus();
  }

  menu.addEventListener("keydown", (event) => {
    const items = [...menu.children];
    const at = items.indexOf(document.activeElement);
    const go = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: items.length - 1 }[event.key];
    if (go !== undefined) {
      event.preventDefault();
      items[(go + items.length) % items.length]?.focus();
    } else if (event.key === "Escape") {
      event.preventDefault();
      closeMenu(true);
    } else if (event.key === "Tab") {
      event.preventDefault();
      closeMenu(true);
    }
  });
  menu.addEventListener("focusout", (event) => {
    if (menuOwner && !menu.contains(event.relatedTarget) && event.relatedTarget !== menuOwner) closeMenu(false);
  });
  el.addEventListener("pointerdown", (event) => {
    if (menuOwner && !menu.contains(event.target) && !menuOwner.contains(event.target)) closeMenu(false);
  });
  scroller.addEventListener("scroll", () => closeMenu(false), { passive: true });

  // After a row leaves the list, the focus goes where that row was.
  async function removeRow(id) {
    const place = placeOf(id);
    await handlers.transferAction(id, "remove");
    keepFocus(() => checkboxAt(place));
  }

  function onAction(id, action, button) {
    if (action === "more") openMenu(button, id);
    else if (action === "delete") deleteRow(id);
    else if (action === "remove") removeRow(id);
    else handlers.transferAction(id, action);
  }

  function showTab(name) {
    closeMenu(false);
    openTab = name;
    for (const tab of el.querySelectorAll("[data-tab]")) tab.setAttribute("aria-pressed", String(tab.dataset.tab === name));
    for (const panel of el.querySelectorAll("[data-panel]")) panel.hidden = panel.dataset.panel !== name;
    scroller.scrollTop = 0;
  }

  $(".back-btn").addEventListener("click", handlers.goHome);
  $("#btn-received").addEventListener("click", handlers.openDownloads);
  $("#btn-clear").addEventListener("click", handlers.clearTransfers);
  $("#btn-clear-events").addEventListener("click", async () => {
    await handlers.clearActivity();
    keepFocus(backButton);
  });
  $("#btn-unselect").addEventListener("click", clearSelection);
  $("#btn-select-all").addEventListener("click", selectAll);
  $("#btn-unlist").addEventListener("click", () => deleteSelected(false));
  $("#btn-recycle").addEventListener("click", () => deleteSelected(true));
  for (const tab of el.querySelectorAll("[data-tab]")) tab.addEventListener("click", () => showTab(tab.dataset.tab));
  showTab(openTab);

  function syncMenuOwner() {
    if (menuOwner && (!menuOwner.isConnected || !finishedList.contains(menuOwner))) closeMenu(false);
  }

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
    syncMenuOwner();
  }

  return {
    el,

    update(snapshot) {
      renderTransfers(snapshot.transfers || []);
      const events = Array.isArray(snapshot.recent_activity) ? snapshot.recent_activity : [];

      reconcile(
        $("#event-list"),
        events,
        (item) => `${item.kind}:${item.timestamp_unix}:${item.summary}`,
        (item) => createEventRow(item.kind),
        (row, item) => {
          setText(row.querySelector('[data-field="summary"]'), item.summary);
          setParts(row.querySelector('[data-field="time"]'), [[formatClock(item.timestamp_unix)]]);
        }
      );
      $("#event-list").hidden = events.length === 0;
      $("#btn-clear-events").hidden = events.length === 0;
      $("#events-empty").hidden = events.length > 0;
    },

    // A progress event patches its row in place; a new row or one that changed section goes through the
    // keyed update, which keeps every other row's element.
    transfer(row, snapshot, added) {
      const list = IN_PROGRESS.has(row.state) ? progressList : finishedList;
      const el = !added && list._rows?.get(row.id);
      if (el) {
        updateTransferRow(el, row);
        syncMenuOwner();
      } else {
        renderTransfers(snapshot.transfers || []);
      }
    },

    // Ctrl+A selects every finished transfer (by the key's place, whatever the keyboard layout), Delete moves
    // the selection to the Recycle Bin once however long it is held, Esc clears it. True when the key was used.
    keydown(event) {
      if (menuOwner && event.key === "Escape") {
        closeMenu(true);
        return true;
      }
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
