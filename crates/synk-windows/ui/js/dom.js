// Small helpers for updating the UI in place. Views build their DOM once and then only touch what changed,
// so open dropdowns, slider drags and the pairing modal survive every state push.
//
// Peer-controlled strings (device names, activity text) only ever reach the DOM through textContent.

export function html(markup) {
  const template = document.createElement("template");
  template.innerHTML = markup.trim();
  return template.content.firstElementChild;
}

export function setText(node, value) {
  const text = String(value);
  if (node.textContent !== text) node.textContent = text;
}

export function setSwitch(button, on) {
  const value = String(Boolean(on));
  if (button.getAttribute("aria-checked") !== value) button.setAttribute("aria-checked", value);
}

// Set a <select> value unless the user is interacting with it (an open dropdown keeps focus).
export function setSelect(select, value) {
  if (document.activeElement === select) return;
  const next = String(value);
  if (select.value !== next) select.value = next;
}

// Keyed list update: reuses the row element for an item whose key is unchanged, creates rows for new
// keys, removes rows whose key disappeared, and keeps DOM order equal to `items` order.
export function reconcile(container, items, keyOf, create, update) {
  const previous = container._rows || new Map();
  const next = new Map();
  const duplicates = new Map();
  let cursor = container.firstElementChild;

  for (const item of items) {
    let key = keyOf(item);
    const seen = duplicates.get(key) || 0;
    duplicates.set(key, seen + 1);
    if (seen) key = `${key}#${seen}`;

    let row = previous.get(key);
    if (!row) row = create(item);
    update(row, item);
    next.set(key, row);

    if (row === cursor) cursor = cursor.nextElementSibling;
    else container.insertBefore(row, cursor);
  }
  for (const [key, row] of previous) {
    if (!next.has(key)) row.remove();
  }
  container._rows = next;
}

export function formatCountdown(totalSecs) {
  const secs = Math.max(0, Math.floor(totalSecs));
  return `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, "0")}`;
}

export function formatClock(unixSecs) {
  if (!unixSecs) return "";
  return new Date(unixSecs * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}
