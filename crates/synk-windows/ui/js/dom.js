// Small helpers for updating the UI in place. Views build their DOM once and then only touch what changed,
// so open dropdowns, slider drags and the pairing modal survive every state push.
//
// Peer-controlled strings (device names, activity text) only ever reach the DOM through textContent.

export function html(markup) {
  const template = document.createElement("template");
  template.innerHTML = markup.trim();
  return template.content.firstElementChild;
}

// Makes a non-button element behave like one: focusable, and activated by click, Enter or Space.
export function onActivate(node, handler) {
  node.setAttribute("role", "button");
  node.tabIndex = 0;
  node.addEventListener("click", handler);
  node.addEventListener("keydown", (event) => {
    if (event.target !== node || (event.key !== "Enter" && event.key !== " ")) return;
    event.preventDefault();
    handler();
  });
}

export function setText(node, value) {
  const text = String(value);
  if (node.textContent !== text) node.textContent = text;
}

// When the focused control was hidden or removed, focus moves to `next()`, so the keyboard stays in place.
export function keepFocus(next) {
  const active = document.activeElement;
  if (active && active !== document.body && active.isConnected && active.offsetParent !== null) return;
  next()?.focus();
}

// The " · " between the pieces of a metadata line ("Sent · 2.5 GB"): SEP as a setParts part, SEP_HTML in
// markup. Both are a .sep span, which gives the dot the same room on each side whatever is set beside it.
export const SEP = Symbol("sep");
export const SEP_HTML = '<span class="sep"> · </span>';

// Text that carries numeric readouts. `parts` mixes plain strings (set in Outfit) with one-element arrays,
// [value], whose text is a number with its unit and is set in JetBrains Mono, and SEP. Rebuilds only on a
// change. A value next to plain text is marked so CSS can widen the space between them.
export function setParts(node, parts) {
  const key = parts.map((part) => (part === SEP ? "\u0002" : Array.isArray(part) ? `\u0001${part[0]}` : part)).join("");
  if (node._readout === key) return;
  node._readout = key;
  node.replaceChildren(
    ...parts.map((part, i) => {
      if (part === SEP) return html(SEP_HTML);
      if (!Array.isArray(part)) return part;
      const span = document.createElement("span");
      span.className = "num";
      span.classList.toggle("after-text", typeof parts[i - 1] === "string");
      span.classList.toggle("before-text", typeof parts[i + 1] === "string");
      span.textContent = part[0];
      return span;
    })
  );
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

// The time for today ("5:10 PM", or the locale's own 24-hour form), the date for anything older.
export function formatClock(unixSecs) {
  if (!unixSecs) return "";
  const date = new Date(unixSecs * 1000);
  return new Date().toDateString() === date.toDateString()
    ? date.toLocaleTimeString([], { timeStyle: "short" })
    : date.toLocaleDateString([], { month: "short", day: "numeric" });
}
