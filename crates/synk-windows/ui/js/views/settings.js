import { icons } from "../icons.js";
import { SEP_HTML, html, onActivate, setSelect, setText } from "../dom.js";
import { flipSwitch, rowToggles, setSwitch } from "../switch.js";

const SENS_MIN = 0.4;
const SENS_RANGE = 2.6;
const DEFAULT_SAVE_DIR = "Downloads\\Synk";

// Switches named by their patch field, read back from the config section that holds them.
function settingValue(config, name) {
  if (name === "files_receive_enabled") return config.files.receive_enabled;
  if (name === "send_to_menu") return config.files.send_to_menu;
  if (name === "remote_input_enabled") return config.input.remote_input_enabled;
  return config.clipboard[name];
}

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

function navRow(icon, title, subtitle, id) {
  return `
    <div class="row-item clickable" id="${id}">
      <div class="row-left">
        <div class="row-icon">${icon}</div>
        <div class="row-text">
          <div class="row-title">${title}</div>
          <div class="row-subtitle">${subtitle}</div>
        </div>
      </div>
      <span class="chevron">${icons.chevron}</span>
    </div>`;
}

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
      </div>

      <div class="view-scroll">
        <section class="section" data-group="clipboard">
          <div class="section-label">Clipboard</div>
          <div class="row-list">
            ${switchRow(icons.clipboard, "Receive from phone", "Text, OTPs and shared clips land on this PC", 'data-setting="receive_enabled"')}
            ${switchRow(icons.clipboard, "Send Windows copies", "Every Ctrl+C goes to the phone", 'data-setting="send_enabled"')}
            ${switchRow(icons.image, "Sync clipboard images", '<span id="sub-images"></span>', 'data-setting="allow_images"')}
            ${selectRow(icons.timer, "Auto-clear sensitive clips", "OTPs and password-manager copies, hidden from clipboard history", "sel-otp-clear", [
              [0, "Off"],
              [30, "30s"],
              [60, "60s"],
              [120, "120s"],
            ])}
          </div>
        </section>

        <section class="section" data-group="files">
          <div class="section-label">Files</div>
          <div class="row-list">
            ${switchRow(icons.download, "Receive files from the phone", "Saved without asking; folders keep their structure", 'data-setting="files_receive_enabled"')}
            <div class="row-item row-item-stacked">
              <div class="row-left">
                <div class="row-icon">${icons.folders}</div>
                <div class="row-text">
                  <div class="row-title">Save to</div>
                  <div class="row-subtitle" id="sub-save"></div>
                </div>
              </div>
              <div class="row-indent save-actions">
                <button class="btn-secondary btn-path" type="button" id="btn-save-dir"><span id="save-dir-label"></span></button>
                <button class="btn-text" type="button" id="btn-save-reset">${icons.reset}<span>Reset</span></button>
              </div>
            </div>
            ${switchRow(icons.send, "Show Synk in Send to", "Explorer: right-click a file, Send to, Synk", 'data-setting="send_to_menu"')}
            ${navRow(icons.folderOpen, "Received files", "Open the folder in Explorer", "btn-downloads")}
          </div>
        </section>

        <section class="section" data-group="input">
          <div class="section-label">Remote input</div>
          <div class="row-list">
            ${switchRow(icons.pointer, "Remote mouse &amp; keyboard", "Trackpad and keyboard from the phone", 'data-setting="remote_input_enabled"')}
            <div class="row-item row-item-stacked">
              <div class="row-head">
                <div class="row-left">
                  <div class="row-icon">${icons.gauge}</div>
                  <div class="row-text">
                    <div class="row-title">Pointer sensitivity</div>
                  </div>
                </div>
                <span id="val-sens" class="value-pill num"></span>
              </div>
              <input id="rng-sens" class="clean-range" type="range" aria-label="Pointer sensitivity" min="${SENS_MIN}" max="3.0" step="0.1" />
            </div>
          </div>
        </section>

        <section class="section" data-group="system">
          <div class="section-label">System</div>
          <div class="row-list">
            ${switchRow(icons.power, "Launch at Windows login", "Starts silently in the system tray", 'id="tgl-autostart"')}
            ${selectRow(icons.fileText, "Log verbosity", `Updates live${SEP_HTML}saved to %LOCALAPPDATA%\\Synk\\logs`, "sel-log-level", [
              ["error", "error"],
              ["warn", "warn"],
              ["info", "info"],
              ["debug", "debug"],
              ["trace", "trace"],
            ])}
            ${navRow(icons.bug, "Export bug report", "Diagnostic log without keys or clipboard contents (includes device names and IPs)", "btn-bug-report")}
          </div>
        </section>
      </div>
    </div>`);

  const $ = (selector) => el.querySelector(selector);
  const range = $("#rng-sens");
  const sensLabel = $("#val-sens");
  const otpSelect = $("#sel-otp-clear");
  const logSelect = $("#sel-log-level");
  const autostartToggle = $("#tgl-autostart");
  const saveButton = $("#btn-save-dir");
  const resetButton = $("#btn-save-reset");
  let dragging = false;

  function showSensitivity(value) {
    setText(sensLabel, `${value.toFixed(1)}x`);
    range.style.setProperty("--pct", `${(((value - SENS_MIN) / SENS_RANGE) * 100).toFixed(1)}%`);
  }

  rowToggles(el);
  $(".back-btn").addEventListener("click", handlers.goHome);
  onActivate($("#btn-downloads"), handlers.openDownloads);
  onActivate($("#btn-bug-report"), handlers.exportBugReport);
  saveButton.addEventListener("click", handlers.pickSaveDir);
  resetButton.addEventListener("click", handlers.resetSaveDir);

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
      const { clipboard: clip, files } = snapshot.config;
      const sensitivity = snapshot.config.input.pointer_sensitivity;

      el.querySelectorAll("[data-setting]").forEach((button) =>
        setSwitch(button, settingValue(snapshot.config, button.dataset.setting))
      );
      setText($("#sub-images"), `Sanitized PNG & DIB (max ${clip.max_image_mb} MB)`);
      setSelect(otpSelect, clip.otp_auto_clear_secs);
      setSwitch(autostartToggle, snapshot.autostart_enabled);
      setSelect(logSelect, snapshot.config.logging.level);

      // The Save to choice lasts until Synk restarts; every start uses Downloads\Synk again.
      const custom = files.save_dir_default === false;
      const dir = files.save_dir || DEFAULT_SAVE_DIR;
      setText($("#save-dir-label"), dir);
      saveButton.title = dir;
      saveButton.setAttribute("aria-label", `Save to ${dir}. Choose another folder`);
      resetButton.hidden = !custom;
      resetButton.title = `Save to ${DEFAULT_SAVE_DIR} again`;
      setText(
        $("#sub-save"),
        custom ? `Until Synk restarts, then ${DEFAULT_SAVE_DIR} again` : "Sorted into Pictures, Videos, Documents and more"
      );

      if (!dragging) {
        range.value = sensitivity.toFixed(1);
        showSensitivity(sensitivity);
      }
    },

    tick() {},
  };
}
