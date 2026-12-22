import { icons, sized } from "../icons.js";
import { SEP, html, keepFocus, onActivate, setParts, setSelect, setText } from "../dom.js";
import { adminHelperRow } from "../status.js";
import { flipSwitch, rowToggles, setSwitch } from "../switch.js";

const SENS_MIN = 0.4;
const SENS_RANGE = 2.6;
const DEFAULT_SAVE_DIR = "Downloads\\Synk";

// Switches named by their patch field, read back from the config section that holds them.
function settingValue(config, name) {
  if (name === "files_receive_enabled") return config.files.receive_enabled;
  if (name === "send_to_menu") return config.files.send_to_menu;
  if (name === "remote_input_enabled" || name === "type_slower") return config.input[name];
  return config.clipboard[name];
}

function rowText(title, subtitle) {
  return `
    <div class="set-text">
      <div class="set-row-title">${title}</div>
      ${subtitle ? `<div class="set-row-sub">${subtitle}</div>` : ""}
    </div>`;
}

function switchRow(icon, title, subtitle, attrs) {
  return `
    <div class="set-row">
      <span class="set-icon">${icon}</span>
      ${rowText(title, subtitle)}
      <button class="toggle" type="button" role="switch" aria-checked="false" aria-label="${title}" ${attrs}></button>
    </div>`;
}

function selectRow(icon, title, subtitle, id, options) {
  const items = options.map(([value, label]) => `<option value="${value}">${label}</option>`).join("");
  return `
    <div class="set-row">
      <span class="set-icon">${icon}</span>
      ${rowText(title, subtitle)}
      <span class="select-wrap"><select id="${id}" class="inline-select" aria-label="${title}">${items}</select>${sized(icons.chevDown, 14)}</span>
    </div>`;
}

function navRow(icon, title, subtitle, id) {
  return `
    <div class="set-row clickable" id="${id}">
      <span class="set-icon">${icon}</span>
      ${rowText(title, subtitle)}
      <span class="set-trail">${sized(icons.chevron, 18)}</span>
    </div>`;
}

function section(id, title, purpose, rows) {
  return `
    <section class="set-section" id="${id}" aria-labelledby="${id}-title">
      <h2 class="set-title" id="${id}-title">${title}</h2>
      <p class="set-purpose">${purpose}</p>
      <div class="set-card">${rows}</div>
    </section>`;
}

const CHIPS = [
  ["sec-phone", "Phone"],
  ["sec-clipboard", "Clipboard"],
  ["sec-files", "Files"],
  ["sec-updates", "Updates"],
  ["sec-advanced", "Advanced"],
  ["sec-help", "Help"],
];

export function createSettingsView(handlers) {
  const el = html(`
    <div class="view">
      <div class="view-head">
        <div class="page-header">
          <div class="page-title-group">
            <button class="back-btn" type="button" aria-label="Back">${icons.back}</button>
            <h1 class="page-title">Settings</h1>
          </div>
        </div>
        <nav class="chips" aria-label="Settings sections">
          ${CHIPS.map(([id, label]) => `<button class="chip" type="button" data-jump="${id}">${label}</button>`).join("")}
        </nav>
      </div>

      <div class="view-scroll">
        ${section(
          "sec-phone",
          "Phone control",
          "How your phone moves the pointer and types here.",
          `${switchRow(icons.pointer, "Remote mouse and keyboard", "Trackpad and keyboard from the phone", 'data-setting="remote_input_enabled"')}
          <div class="set-row is-stacked">
            <div class="set-row-main">
              <span class="set-icon">${icons.gauge}</span>
              ${rowText("Pointer speed")}
              <span id="val-sens" class="speed-pill num"></span>
            </div>
            <input id="rng-sens" class="clean-range" type="range" aria-label="Pointer speed" min="${SENS_MIN}" max="3.0" step="0.1" />
          </div>
          <div class="set-row" id="row-admin-helper">
            <span class="set-icon">${icons.shield}</span>
            <div class="set-text">
              <div class="set-row-title">Control administrator windows and UAC prompts
                <button class="info-btn" type="button" id="btn-admin-info" aria-label="Why Windows blocks this" aria-expanded="false" aria-controls="tip-admin">${sized(icons.info, 16)}</button>
              </div>
              <div class="set-row-sub" id="sub-admin-helper"></div>
              <button class="btn-small" type="button" id="btn-admin-helper" hidden></button>
              <div class="tip" role="group" aria-labelledby="tip-admin-title" id="tip-admin" hidden>
                <div class="tip-title" id="tip-admin-title">Why Windows blocks this</div>
                <p>Ordinary programs may not control administrator windows or UAC prompts. It is a Windows safety feature, so Synk stops there on its own.</p>
                <p>Turning this on installs one small Windows service that passes your phone's pointer and keys on to them. It never works on the lock screen.</p>
                <p>Remote-control apps such as AnyDesk, TeamViewer and RustDesk also use a service.</p>
                <p>While it is on, another program running under your Windows account could use it too, for example to approve a UAC prompt. Leave it off if you don't need it.</p>
                <p>It needs one administrator approval, and one more to turn it off, which removes the service completely.</p>
                <button class="tip-link" type="button" id="btn-helper-source">See the helper's source code${sized(icons.open, 14)}</button>
              </div>
            </div>
            <button class="toggle" type="button" role="switch" aria-checked="false" aria-label="Control administrator windows and UAC prompts" id="tgl-admin-helper"></button>
          </div>`
        )}

        ${section(
          "sec-clipboard",
          "Clipboard",
          "What crosses over when you copy on either device.",
          `${switchRow(icons.clipboard, "Receive from phone", "Text and codes you copy land here", 'data-setting="receive_enabled"')}
          ${switchRow(icons.clipboard, "Send Windows copies", "Every Ctrl+C goes to the phone", 'data-setting="send_enabled"')}
          ${switchRow(icons.image, "Include images", '<span id="sub-images"></span>', 'data-setting="allow_images"')}
          ${selectRow(icons.lock, "Clear sensitive copies", "Codes and passwords, kept out of clipboard history", "sel-otp-clear", [
            [0, "Off"],
            [30, "After 30 s"],
            [60, "After 60 s"],
            [120, "After 120 s"],
          ])}`
        )}

        ${section(
          "sec-files",
          "Files",
          "Where files from your phone are kept.",
          `${switchRow(icons.download, "Receive files from the phone", "Saved without asking", 'data-setting="files_receive_enabled"')}
          <div class="set-row">
            <span class="set-icon">${icons.folder}</span>
            <div class="set-text">
              <div class="set-row-title">Save to</div>
              <div class="set-row-sub" id="sub-save"></div>
            </div>
            <div class="set-actions">
              <button class="btn-text" type="button" id="btn-save-reset">Reset</button>
              <button class="btn-small" type="button" id="btn-save-dir">Change</button>
            </div>
          </div>
          ${switchRow(icons.send, "Show Synk in Send to", "Right-click a file, Send to, Synk", 'data-setting="send_to_menu"')}
          ${navRow(icons.folderOpen, "Open received files", "", "btn-downloads")}`
        )}

        ${section(
          "sec-updates",
          "Startup and updates",
          "When Synk runs and how it stays current.",
          `${switchRow(icons.power, "Launch at Windows login", "Starts quietly in the tray", 'id="tgl-autostart"')}
          ${switchRow(icons.update, "Check for updates when Synk opens", "Asks GitHub at most once a day. Nothing runs in the background.", 'id="tgl-check-updates"')}`
        )}

        ${section(
          "sec-advanced",
          "Advanced",
          "For programs with quirks. Most people never need this.",
          switchRow(icons.fileText, "Type slower", "Turn this on if text comes out garbled in some programs, such as Notepad.", 'data-setting="type_slower"')
        )}

        ${section(
          "sec-help",
          "Help",
          "When something does not work.",
          `<div class="set-row clickable" id="lnk-report">
            <span class="set-icon">${icons.link}</span>
            ${rowText("Report a problem", "Opens a short form on GitHub")}
            <span class="set-trail">${sized(icons.open, 16)}</span>
          </div>
          ${navRow(icons.bug, "Export bug report", "A log without keys or clipboard contents", "btn-bug-report")}
          ${selectRow(icons.fileText, "Log detail", "Only change this when asked", "sel-log-level", [
            ["error", "Errors only"],
            ["warn", "Warnings"],
            ["info", "Normal"],
            ["debug", "Detailed"],
            ["trace", "Everything"],
          ])}`
        )}

        <p class="about" id="about"></p>
      </div>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const scroller = $(".view-scroll");
  const range = $("#rng-sens");
  const sensLabel = $("#val-sens");
  const otpSelect = $("#sel-otp-clear");
  const logSelect = $("#sel-log-level");
  const autostartToggle = $("#tgl-autostart");
  const checkUpdatesToggle = $("#tgl-check-updates");
  const adminToggle = $("#tgl-admin-helper");
  const adminButton = $("#btn-admin-helper");
  const saveButton = $("#btn-save-dir");
  const resetButton = $("#btn-save-reset");
  const infoButton = $("#btn-admin-info");
  const tip = $("#tip-admin");
  let dragging = false;

  function showSensitivity(value) {
    setText(sensLabel, `${value.toFixed(1)}x`);
    range.style.setProperty("--pct", `${(((value - SENS_MIN) / SENS_RANGE) * 100).toFixed(1)}%`);
  }

  rowToggles(el);
  $(".back-btn").addEventListener("click", handlers.goHome);
  onActivate($("#btn-downloads"), handlers.openDownloads);
  onActivate($("#lnk-report"), () => handlers.openLink("report"));
  onActivate($("#btn-bug-report"), handlers.exportBugReport);
  $("#btn-helper-source").addEventListener("click", () => handlers.openLink("helper_source"));
  saveButton.addEventListener("click", handlers.pickSaveDir);
  resetButton.addEventListener("click", handlers.resetSaveDir);

  el.querySelectorAll("[data-setting]").forEach((button) => {
    button.addEventListener("click", () => {
      flipSwitch(button, (on) => handlers.updateSettings({ [button.dataset.setting]: on }));
    });
  });
  autostartToggle.addEventListener("click", () => flipSwitch(autostartToggle, handlers.setAutostart));
  checkUpdatesToggle.addEventListener("click", () =>
    flipSwitch(checkUpdatesToggle, (on) => handlers.updateSettings({ updates: { check_on_open: on } }))
  );
  adminToggle.addEventListener("click", () => {
    if (adminToggle.getAttribute("aria-disabled") !== "true") flipSwitch(adminToggle, handlers.setAdminHelper);
  });
  adminButton.addEventListener("click", () => handlers.setAdminHelper(true));
  otpSelect.addEventListener("change", () => handlers.updateSettings({ otp_auto_clear_secs: Number(otpSelect.value) }));
  logSelect.addEventListener("change", () => handlers.updateSettings({ log_level: logSelect.value }));

  range.addEventListener("pointerdown", () => {
    dragging = true;
  });
  range.addEventListener("input", () => showSensitivity(Number(range.value)));
  range.addEventListener("change", () => {
    dragging = false;
    handlers.updateSettings({ pointer_sensitivity: Number(range.value) });
  });
  for (const type of ["pointerup", "pointercancel"]) {
    range.addEventListener(type, () => {
      dragging = false;
    });
  }

  // Plain disclosure: the info button toggles it, Esc or a click outside closes it and returns focus to
  // the button, and the outside-click listener is attached only while open.
  const tipZone = (node) => node instanceof Node && (infoButton.contains(node) || tip.contains(node));

  function positionTip() {
    const row = $("#row-admin-helper");
    const btnRect = infoButton.getBoundingClientRect();
    const rowRect = row.getBoundingClientRect();
    const scrollerRect = scroller.getBoundingClientRect();
    const tipHeight = tip.offsetHeight;
    const spaceBelow = Math.min(scrollerRect.bottom, window.innerHeight) - 8 - btnRect.bottom;
    const spaceAbove = btnRect.top - (Math.max(scrollerRect.top, 0) + 8);
    const placeAbove = spaceBelow < tipHeight + 6 && spaceAbove >= tipHeight + 6;
    const top = placeAbove
      ? btnRect.top - rowRect.top - tipHeight - 6
      : btnRect.bottom - rowRect.top + 6;
    tip.style.top = `${top}px`;
    const tipRect = tip.getBoundingClientRect();
    const viewBottom = Math.min(scrollerRect.bottom, window.innerHeight) - 8;
    const viewTop = Math.max(scrollerRect.top, 0) + 8;
    if (tipRect.bottom > viewBottom) scroller.scrollTop += tipRect.bottom - viewBottom;
    else if (tipRect.top < viewTop) scroller.scrollTop -= viewTop - tipRect.top;
  }

  function onOutsidePointerDown(event) {
    if (tipZone(event.target)) return;
    const returnFocus = !event.target?.closest?.("button, a, input, select, [tabindex]");
    closeTip();
    if (returnFocus) {
      setTimeout(() => {
        if (infoButton.isConnected && document.activeElement === document.body) infoButton.focus();
      }, 0);
    }
  }

  function openTip() {
    if (!tip.hidden) return;
    tip.hidden = false;
    infoButton.setAttribute("aria-expanded", "true");
    positionTip();
    document.addEventListener("pointerdown", onOutsidePointerDown, true);
  }

  function closeTip() {
    if (tip.hidden) return;
    tip.hidden = true;
    infoButton.setAttribute("aria-expanded", "false");
    document.removeEventListener("pointerdown", onOutsidePointerDown, true);
  }

  infoButton.addEventListener("click", () => (tip.hidden ? openTip() : closeTip()));
  for (const node of [infoButton, tip]) {
    node.addEventListener("focusout", (event) => {
      if (event.relatedTarget && !tipZone(event.relatedTarget)) closeTip();
    });
  }

  // Jump chips: a click scrolls to the section; the chip of the section at the top shows as current.
  const sections = CHIPS.map(([id]) => $(`#${id}`));
  const smooth = () => (matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth");
  for (const chip of el.querySelectorAll("[data-jump]")) {
    chip.addEventListener("click", () => {
      const target = $(`#${chip.dataset.jump}`);
      scroller.scrollTo({ top: target.offsetTop - scroller.offsetTop - 8, behavior: smooth() });
    });
  }

  function markChip() {
    const top = scroller.scrollTop + scroller.offsetTop + 24;
    const atEnd = scroller.scrollTop + scroller.clientHeight >= scroller.scrollHeight - 2;
    let current = sections[0];
    for (const s of sections) if (!s.hidden && s.offsetTop <= top) current = s;
    if (atEnd) current = sections.at(-1);
    for (const chip of el.querySelectorAll("[data-jump]")) {
      if (chip.dataset.jump === current.id) chip.setAttribute("aria-current", "true");
      else chip.removeAttribute("aria-current");
    }
  }
  scroller.addEventListener("scroll", markChip, { passive: true });
  markChip();

  return {
    el,

    update(snapshot) {
      const { clipboard: clip, files } = snapshot.config;
      const sensitivity = snapshot.config.input.pointer_sensitivity;

      el.querySelectorAll("[data-setting]").forEach((button) =>
        setSwitch(button, settingValue(snapshot.config, button.dataset.setting))
      );
      setParts($("#sub-images"), ["Up to ", [`${clip.max_image_mb} MB`]]);
      setSelect(otpSelect, clip.otp_auto_clear_secs);
      setSwitch(autostartToggle, snapshot.autostart_enabled);
      setSelect(logSelect, snapshot.config.logging.level);

      const checkOnOpen = snapshot.config.updates?.check_on_open;
      const hasCheckOnOpen = typeof checkOnOpen === "boolean";
      checkUpdatesToggle.parentElement.hidden = !hasCheckOnOpen;
      if (hasCheckOnOpen) setSwitch(checkUpdatesToggle, checkOnOpen);

      const helper = adminHelperRow(snapshot);
      const helperRow = $("#row-admin-helper");
      helperRow.hidden = !helper;
      if (helper) {
        setSwitch(adminToggle, helper.on);
        adminToggle.setAttribute("aria-disabled", String(helper.busy));
        helperRow.classList.toggle("has-error", helper.failed);
        setText($("#sub-admin-helper"), helper.line);
        const wasFocused = document.activeElement === adminButton;
        adminButton.hidden = !helper.button;
        setText(adminButton, helper.button);
        if (wasFocused) keepFocus(() => adminToggle);
      } else closeTip();

      // The Save to choice lasts until Synk restarts; every start uses Downloads\Synk again.
      const custom = files.save_dir_default === false;
      const dir = files.save_dir || DEFAULT_SAVE_DIR;
      setText($("#sub-save"), custom ? `${dir} (until Synk restarts)` : dir);
      $("#sub-save").title = dir;
      saveButton.setAttribute("aria-label", `Save to ${dir}. Choose another folder`);
      resetButton.hidden = !custom;
      resetButton.title = `Save to ${DEFAULT_SAVE_DIR} again`;

      const app = snapshot.app;
      const version = typeof app?.version === "string" && app.version ? app.version : "";
      const commit = typeof app?.build_commit === "string" && app.build_commit ? app.build_commit : "";
      $("#about").hidden = !version;
      if (version) {
        setParts($("#about"), commit ? ["Synk ", [version], SEP, "build ", [commit]] : ["Synk ", [version]]);
      }

      if (!dragging) {
        range.value = sensitivity.toFixed(1);
        showSensitivity(sensitivity);
      }
      markChip();
    },

    // Esc closes the administrator disclosure first; the focus goes back to its button.
    keydown(event) {
      if (event.key !== "Escape" || tip.hidden) return false;
      closeTip();
      infoButton.focus();
      return true;
    },

    destroy: closeTip,

    tick() {},
  };
}
