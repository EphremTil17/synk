import { icons } from "../icons.js";
import { formatClock, html, reconcile, setText } from "../dom.js";
import { IN_PROGRESS, createTransferRow, updateTransferRow } from "./transfer_row.js";

// The tab last shown, kept while the app runs.
let openTab = "transfers";

const ACTIVITY_ICONS = {
  clipboard: icons.clipboard,
  image: icons.image,
  file: icons.download,
  input: icons.pointer,
  error: icons.alert,
};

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
        <div class="page-header">
          <div class="page-title-group">
            <button class="back-btn" type="button" aria-label="Back">${icons.back}</button>
            <h1 class="page-title">Activity</h1>
          </div>
          <button class="icon-btn" type="button" id="btn-received" aria-label="Open received files" title="Open received files">
            ${icons.download}
          </button>
        </div>
        <div class="segmented">
          <button type="button" data-tab="transfers">Transfers</button>
          <button type="button" data-tab="other">Other activity</button>
        </div>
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
  const onAction = (id, action) => handlers.transferAction(id, action);

  function showTab(name) {
    openTab = name;
    for (const tab of el.querySelectorAll("[data-tab]")) tab.setAttribute("aria-pressed", String(tab.dataset.tab === name));
    for (const panel of el.querySelectorAll("[data-panel]")) panel.hidden = panel.dataset.panel !== name;
    scroller.scrollTop = 0;
  }

  $(".back-btn").addEventListener("click", handlers.goHome);
  $("#btn-received").addEventListener("click", handlers.openDownloads);
  $("#btn-clear").addEventListener("click", handlers.clearTransfers);
  for (const tab of el.querySelectorAll("[data-tab]")) tab.addEventListener("click", () => showTab(tab.dataset.tab));
  showTab(openTab);

  function renderTransfers(transfers) {
    const progress = transfers.filter((t) => IN_PROGRESS.has(t.state));
    const finished = transfers.filter((t) => !IN_PROGRESS.has(t.state));
    for (const [list, rows] of [
      [progressList, progress],
      [finishedList, finished],
    ]) {
      reconcile(list, rows, (t) => t.id, () => createTransferRow(onAction), updateTransferRow);
    }
    $("#sec-progress").hidden = progress.length === 0;
    $("#sec-finished").hidden = finished.length === 0;
    $("#transfers-empty").hidden = transfers.length > 0;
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

    tick() {},
  };
}
