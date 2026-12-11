import { icons } from "../icons.js";
import { html, onActivate, setSelect, setText } from "../dom.js";
import { flipSwitch, rowToggles, setSwitch } from "../switch.js";

const SENS_MIN = 0.4;
const SENS_RANGE = 2.6;

// Switches named by their patch field; files live in their own config section.
const settingValue = (config, name) =>
  name === "files_receive_enabled" ? config.files.receive_enabled : config.clipboard[name];

function switchRow(icon, title, subtitle, attrs) {
  return `
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icon}</div>
        <div class="row-text">
          <div class="row-title">${title}</div>
          <div class="row-subtitle">${subtitle}</div>
        </div>
      </div>
      <button class="toggle" type="button" role="switch" aria-checked="false" aria-label="${title}" ${attrs}></button>
    </div>`;
}

function selectRow(icon, title, subtitle, id, options) {
  const items = options.map(([value, label]) => `<option value="${value}">${label}</option>`).join("");
  return `
    <div class="row-item">
      <div class="row-left">
        <div class="row-icon">${icon}</div>
        <div class="row-text">
          <div class="row-title">${title}</div>
          <div class="row-subtitle">${subtitle}</div>
        </div>
      </div>
      <select id="${id}" class="inline-select" aria-label="${title}">${items}</select>
    </div>`;
}

export function createSettingsView(handlers) {
  const el = html(`
    <div>
      <div class="page-header">
        <div class="page-title-group">
          <button id="btn-back" class="back-btn" type="button" aria-label="Back">
            ${icons.back}
          </button>
          <h1 class="page-title">Settings</h1>
        </div>
      </div>

      <section class="section">
        <div class="section-label">Clipboard</div>
        <div class="row-list">
          ${switchRow(icons.clipboard, "Receive from phone", "Accept text, OTPs, and shared clips", 'data-setting="receive_enabled"')}
          ${switchRow(icons.clipboard, "Push Windows copies", "Send Ctrl+C automatically to phone", 'data-setting="send_enabled"')}
          <div class="row-item">
            <div class="row-left">
              <div class="row-icon">${icons.image}</div>
              <div class="row-text">
                <div class="row-title">Sync clipboard images</div>
                <div class="row-subtitle" id="sub-images"></div>
              </div>
            </div>
            <button class="toggle" type="button" role="switch" aria-checked="false" aria-label="Sync clipboard images" data-setting="allow_images"></button>
          </div>
          ${selectRow(icons.timer, "Auto-clear sensitive clips", "OTPs and password-manager copies, hidden from clipboard history", "sel-otp-clear", [
            [0, "Off"],
            [30, "30s"],
            [60, "60s"],
            [120, "120s"],
          ])}
        </div>
      </section>

      <section class="section">
        <div class="section-label">Files</div>
        <div class="row-list">
          ${switchRow(icons.download, "Receive files from the phone", "Saved to Downloads\\Synk", 'data-setting="files_receive_enabled"')}
        </div>
      </section>

      <section class="section">
        <div class="section-label">Remote input</div>
        <div class="row-list">
          <div class="row-item row-item-stacked">
            <div class="row-head">
              <div class="row-left">
                <div class="row-icon">${icons.pointer}</div>
                <div class="row-text">
                  <div class="row-title">Pointer sensitivity</div>
                </div>
              </div>
              <span id="val-sens" class="value-pill"></span>
            </div>
            <input id="rng-sens" class="clean-range" type="range" aria-label="Pointer sensitivity" min="${SENS_MIN}" max="3.0" step="0.1" />
          </div>
        </div>
      </section>

      <section class="section">
        <div class="section-label">System</div>
        <div class="row-list">
          ${switchRow(icons.power, "Launch at Windows login", "Starts silently in the system tray", 'id="tgl-autostart"')}
          ${selectRow(icons.fileText, "Log verbosity", "Updates live · saved to %LOCALAPPDATA%\\Synk\\logs", "sel-log-level", [
            ["error", "error"],
            ["warn", "warn"],
            ["info", "info"],
            ["debug", "debug"],
            ["trace", "trace"],
          ])}
          <div class="row-item clickable" id="btn-bug-report">
            <div class="row-left">
              <div class="row-icon">${icons.bug}</div>
              <div class="row-text">
                <div class="row-title">Export bug report</div>
                <div class="row-subtitle">Diagnostic log without keys or clipboard contents (includes device names and IPs)</div>
              </div>
            </div>
            <div class="row-right">
              <span class="chevron">${icons.chevron}</span>
            </div>
          </div>
        </div>
      </section>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const range = $("#rng-sens");
  const sensLabel = $("#val-sens");
  const otpSelect = $("#sel-otp-clear");
  const logSelect = $("#sel-log-level");
  const autostartToggle = $("#tgl-autostart");
  let dragging = false;

  function showSensitivity(value) {
    setText(sensLabel, `${value.toFixed(1)}x`);
    range.style.setProperty("--pct", `${(((value - SENS_MIN) / SENS_RANGE) * 100).toFixed(1)}%`);
  }

  rowToggles(el);
  $("#btn-back").addEventListener("click", handlers.goHome);
  onActivate($("#btn-bug-report"), handlers.exportBugReport);

  el.querySelectorAll("[data-setting]").forEach((button) => {
    button.addEventListener("click", () => {
      flipSwitch(button, (on) => handlers.updateSettings({ [button.dataset.setting]: on }));
    });
  });
  autostartToggle.addEventListener("click", () => {
    flipSwitch(autostartToggle, handlers.setAutostart);
  });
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

  return {
    el,

    update(snapshot) {
      const clip = snapshot.config.clipboard;
      const sensitivity = snapshot.config.input.pointer_sensitivity;

      el.querySelectorAll("[data-setting]").forEach((button) =>
        setSwitch(button, settingValue(snapshot.config, button.dataset.setting))
      );
      setText($("#sub-images"), `Sanitized PNG & DIB (max ${clip.max_image_mb} MB)`);
      setSelect(otpSelect, clip.otp_auto_clear_secs);
      setSwitch(autostartToggle, snapshot.autostart_enabled);
      setSelect(logSelect, snapshot.config.logging.level);

      if (!dragging) {
        range.value = sensitivity.toFixed(1);
        showSensitivity(sensitivity);
      }
    },

    tick() {},
  };
}
