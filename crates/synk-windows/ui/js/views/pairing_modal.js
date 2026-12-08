export function renderPairingModal(pending, onRespond) {
  if (!pending) return { html: "", bind() {} };

  const left = pending.sas_code.slice(0, 3);
  const right = pending.sas_code.slice(3);
  const html = `
    <div class="modal-backdrop">
      <div class="modal-card" role="dialog" aria-modal="true">
        <div class="modal-title">Pair with ${escapeHtml(pending.device_name)}?</div>
        <div class="modal-desc">
          Confirm this 6-digit verification code matches your phone screen before trusting its certificate (${escapeHtml(pending.fingerprint_short)}).
        </div>
        <div class="sas-box"><span class="sas-group">${left}</span><span class="sas-group">${right}</span></div>
        <div class="modal-actions">
          <button id="btn-pair-reject" class="btn-secondary" type="button">Reject</button>
          <button id="btn-pair-approve" class="btn-primary" type="button">Trust device</button>
        </div>
      </div>
    </div>
  `;

  return {
    html,
    bind(root) {
      root.querySelector("#btn-pair-reject")?.addEventListener("click", () => onRespond(false));
      root.querySelector("#btn-pair-approve")?.addEventListener("click", () => onRespond(true));
    },
  };
}

function escapeHtml(str) {
  return String(str)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}
