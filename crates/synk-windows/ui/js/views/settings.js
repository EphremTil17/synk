import { icons } from "../icons.js";

export function renderSettingsView(snapshot, handlers) {
  const clip = snapshot.config.clipboard;
  const input = snapshot.config.input;
  const log = snapshot.config.logging;

  const html = `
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
        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.clipboard}</div>
            <div class="row-text">
              <div class="row-title">Receive from phone</div>
              <div class="row-subtitle">Accept text, OTPs, and shared clips</div>
            </div>
          </div>
          <button class="toggle" type="button" role="switch" aria-checked="${clip.receive_enabled}" data-setting="receive_enabled"></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.send}</div>
            <div class="row-text">
              <div class="row-title">Push Windows copies</div>
              <div class="row-subtitle">Send Ctrl+C automatically to phone</div>
            </div>
          </div>
          <button class="toggle" type="button" role="switch" aria-checked="${clip.send_enabled}" data-setting="send_enabled"></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.image}</div>
            <div class="row-text">
              <div class="row-title">Sync clipboard images</div>
              <div class="row-subtitle">Sanitized PNG &amp; DIB (max ${clip.max_image_mb} MB)</div>
            </div>
          </div>
          <button class="toggle" type="button" role="switch" aria-checked="${clip.allow_images}" data-setting="allow_images"></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.shield}</div>
            <div class="row-text">
              <div class="row-title">Auto-clear OTP codes</div>
              <div class="row-subtitle">Hidden from Windows clipboard history</div>
            </div>
          </div>
          <select id="sel-otp-clear" class="inline-select">
            <option value="0" ${clip.otp_auto_clear_secs === 0 ? "selected" : ""}>Off</option>
            <option value="30" ${clip.otp_auto_clear_secs === 30 ? "selected" : ""}>30s</option>
            <option value="60" ${clip.otp_auto_clear_secs === 60 ? "selected" : ""}>60s</option>
            <option value="120" ${clip.otp_auto_clear_secs === 120 ? "selected" : ""}>120s</option>
          </select>
        </div>
      </div>
    </section>

    <section class="section">
      <div class="section-label">Remote input</div>
      <div class="row-list">
        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.gauge}</div>
            <div class="row-text">
              <div class="row-title">Target polling rate</div>
              <div class="row-subtitle">Calibrated with synk-bench</div>
            </div>
          </div>
          <select id="sel-polling" class="inline-select">
            <option value="120" ${input.target_polling_hz === 120 ? "selected" : ""}>120 Hz</option>
            <option value="240" ${input.target_polling_hz === 240 ? "selected" : ""}>240 Hz</option>
            <option value="500" ${input.target_polling_hz === 500 ? "selected" : ""}>500 Hz</option>
            <option value="1000" ${input.target_polling_hz === 1000 ? "selected" : ""}>1000 Hz</option>
          </select>
        </div>

        <div class="row-item row-item-stacked">
          <div class="row-head">
            <div class="row-left">
              <div class="row-icon">${icons.pointer}</div>
              <div class="row-text">
                <div class="row-title">Pointer sensitivity</div>
              </div>
            </div>
            <span id="val-sens" class="value-pill">${input.pointer_sensitivity.toFixed(1)}x</span>
          </div>
          <input
            id="rng-sens"
            class="clean-range"
            type="range"
            min="0.4"
            max="3.0"
            step="0.1"
            value="${input.pointer_sensitivity.toFixed(1)}"
            style="--pct: ${(((input.pointer_sensitivity - 0.4) / 2.6) * 100).toFixed(1)}%"
          />
        </div>
      </div>
    </section>

    <section class="section">
      <div class="section-label">System</div>
      <div class="row-list">
        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.power}</div>
            <div class="row-text">
              <div class="row-title">Launch at Windows login</div>
              <div class="row-subtitle">Starts silent in tray (~10 MB RAM)</div>
            </div>
          </div>
          <button class="toggle" type="button" role="switch" aria-checked="${snapshot.autostart_enabled}" id="tgl-autostart"></button>
        </div>

        <div class="row-item">
          <div class="row-left">
            <div class="row-icon">${icons.terminal}</div>
            <div class="row-text">
              <div class="row-title">Log verbosity</div>
              <div class="row-subtitle">Updates live · saved to %APPDATA%\\Synk\\logs</div>
            </div>
          </div>
          <select id="sel-log-level" class="inline-select">
            <option value="error" ${log.level === "error" ? "selected" : ""}>error</option>
            <option value="warn" ${log.level === "warn" ? "selected" : ""}>warn</option>
            <option value="info" ${log.level === "info" ? "selected" : ""}>info</option>
            <option value="debug" ${log.level === "debug" ? "selected" : ""}>debug</option>
            <option value="trace" ${log.level === "trace" ? "selected" : ""}>trace</option>
          </select>
        </div>

        <div class="row-item clickable" id="btn-bug-report">
          <div class="row-left">
            <div class="row-icon">${icons.shield}</div>
            <div class="row-text">
              <div class="row-title">Export bug report</div>
              <div class="row-subtitle">Redacted diagnostic trace (no keys or clipboard data)</div>
            </div>
          </div>
          <div class="row-right">
            <span class="chevron">${icons.chevron}</span>
          </div>
        </div>
      </div>
    </section>
  `;

  return {
    html,
    bind(root) {
      root.querySelector("#btn-back")?.addEventListener("click", handlers.goHome);

      root.querySelectorAll("[data-setting]").forEach((btn) => {
        btn.addEventListener("click", () => {
          const key = btn.getAttribute("data-setting");
          const current = btn.getAttribute("aria-checked") === "true";
          handlers.updateSettings({ [key]: !current });
        });
      });

      root.querySelector("#sel-otp-clear")?.addEventListener("change", (e) => {
        handlers.updateSettings({ otp_auto_clear_secs: Number(e.target.value) });
      });

      root.querySelector("#sel-polling")?.addEventListener("change", (e) => {
        handlers.updateSettings({ target_polling_hz: Number(e.target.value) });
      });

      const range = root.querySelector("#rng-sens");
      const valBadge = root.querySelector("#val-sens");
      range?.addEventListener("input", () => {
        const num = Number(range.value);
        valBadge.textContent = `${num.toFixed(1)}x`;
        const pct = ((num - 0.4) / 2.6) * 100;
        range.style.setProperty("--pct", `${pct.toFixed(1)}%`);
      });
      range?.addEventListener("change", () => {
        handlers.updateSettings({ pointer_sensitivity: Number(range.value) });
      });

      root.querySelector("#tgl-autostart")?.addEventListener("click", () => {
        handlers.setAutostart(!snapshot.autostart_enabled);
      });

      root.querySelector("#sel-log-level")?.addEventListener("change", (e) => {
        handlers.updateSettings({ log_level: e.target.value });
      });

      root.querySelector("#btn-bug-report")?.addEventListener("click", () => {
        handlers.exportBugReport();
      });
    },
  };
}
