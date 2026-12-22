import test from "node:test";
import assert from "node:assert/strict";

// The least of a page the Settings view needs: every selector finds one element that remembers what it is
// given, and the view's markup.
let markup = "";
const elements = new Map();

function element() {
  const listeners = {};
  const attributes = {};
  return {
    style: { setProperty() {} },
    classList: { add() {}, toggle() {} },
    dataset: {},
    parentElement: {},
    listeners,
    addEventListener: (type, listener) => (listeners[type] = listener),
    setAttribute: (name, value) => (attributes[name] = value),
    getAttribute: (name) => attributes[name],
    removeAttribute() {},
    replaceChildren() {},
    querySelectorAll(selector) {
      if (selector !== "[data-setting]") return [];
      return [...markup.matchAll(/data-setting="(\w+)"/g)].map(([, setting]) => {
        const button = this.querySelector(setting);
        button.dataset.setting = setting;
        return button;
      });
    },
    querySelector(selector) {
      if (!elements.has(selector)) elements.set(selector, element());
      return elements.get(selector);
    },
  };
}

globalThis.window = { addEventListener() {} };
globalThis.matchMedia = () => ({ matches: false });
globalThis.document = {
  removeEventListener() {},
  createElement(tag) {
    if (tag !== "template") return element();
    return {
      set innerHTML(value) {
        if (value.includes("view-scroll")) markup = value;
      },
      content: { firstElementChild: element() },
    };
  },
};

const { createSettingsView } = await import("../ui/js/views/settings.js");

function snapshot(input) {
  return {
    config: {
      clipboard: { max_image_mb: 10, otp_auto_clear_secs: 60 },
      files: { save_dir_default: true },
      input: { pointer_sensitivity: 1, ...input },
      logging: { level: "info" },
    },
  };
}

test("ADVANCED-060: the last section before Help has one switch, which shows and saves the setting", () => {
  const patches = [];
  const view = createSettingsView({ updateSettings: async (patch) => patches.push(patch) });
  const button = elements.get("type_slower");

  const titles = [...markup.matchAll(/<h2 class="set-title"[^>]*>([^<]*)</g)].map(([, title]) => title);
  assert.deepEqual(titles.slice(-2), ["Advanced", "Help"]);
  const section = markup.slice(markup.indexOf('id="sec-advanced"'), markup.indexOf('id="sec-help"'));
  assert.equal(section.match(/role="switch"/g).length, 1);
  assert.match(section, />Type slower</);
  assert.match(section, /Turn this on if text comes out garbled in some programs, such as Notepad\./);

  for (const on of [true, false]) {
    view.update(snapshot({ type_slower: on }));
    assert.equal(button.getAttribute("aria-checked"), String(on));
  }
  button.listeners.click();
  assert.deepEqual(patches, [{ type_slower: true }]);
});
