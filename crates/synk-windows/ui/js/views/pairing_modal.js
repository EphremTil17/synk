import { formatCountdown, html, setParts } from "../dom.js";

// Owns the contents of `root`. The modal is built once per pairing request (keyed by request_id) and then
// only its countdown changes, so state pushes never re-trigger its entrance animation or steal clicks.
export function createPairingModal(root, onRespond, countdowns) {
  let mountedKey = null;
  let requestId = null;
  let nodes = null;

  function renderTimer() {
    if (!nodes) return;
    const left = countdowns.pending();
    nodes.timer.hidden = left === null;
    if (left !== null) setParts(nodes.timer, ["Expires in ", [formatCountdown(left)]]);
  }

  async function respond(approve) {
    const { approveButton, rejectButton } = nodes;
    approveButton.disabled = rejectButton.disabled = true;
    try {
      await onRespond(requestId, approve);
    } finally {
      approveButton.disabled = rejectButton.disabled = false;
    }
  }

  function mount(pending) {
    const code = String(pending.sas_code);
    const card = html(`
      <div class="modal-backdrop">
        <div class="modal-card" role="dialog" aria-modal="true" aria-labelledby="pair-title" aria-describedby="pair-desc">
          <div class="modal-title" id="pair-title"></div>
          <div class="modal-desc" id="pair-desc"></div>
          <div class="sas-box" role="img"><span class="sas-group"></span><span class="sas-group"></span></div>
          <div class="modal-timer" hidden></div>
          <div class="modal-actions">
            <button class="btn-secondary" type="button">Reject</button>
            <button class="btn-primary" type="button">Trust device</button>
          </div>
        </div>
      </div>`);
    const groups = card.querySelectorAll(".sas-group");
    groups[0].textContent = code.slice(0, 3);
    groups[1].textContent = code.slice(3);
    card.querySelector(".sas-box").setAttribute("aria-label", `Verification code ${code.slice(0, 3)} ${code.slice(3)}`);
    card.querySelector(".modal-title").textContent = `Pair with ${pending.device_name}?`;
    card.querySelector(".modal-desc").textContent =
      `Confirm this 6-digit verification code matches your phone screen before trusting its certificate (${pending.fingerprint_short}).`;

    nodes = {
      timer: card.querySelector(".modal-timer"),
      rejectButton: card.querySelector(".btn-secondary"),
      approveButton: card.querySelector(".btn-primary"),
    };
    nodes.rejectButton.addEventListener("click", () => respond(false));
    nodes.approveButton.addEventListener("click", () => respond(true));
    // Tab stays on the two buttons while the dialog is open.
    card.addEventListener("keydown", (event) => {
      if (event.key !== "Tab") return;
      event.preventDefault();
      const next = document.activeElement === nodes.rejectButton ? nodes.approveButton : nodes.rejectButton;
      next.focus();
    });
    root.replaceChildren(card);
    nodes.rejectButton.focus();
  }

  return {
    open: () => nodes !== null,

    // Escape: the safe answer, Reject.
    dismiss() {
      if (nodes && !nodes.rejectButton.disabled) respond(false);
    },

    update(pending) {
      if (!pending) {
        if (nodes) root.replaceChildren();
        nodes = null;
        mountedKey = null;
        return;
      }
      const key = `${pending.request_id}:${pending.device_id}`;
      if (key !== mountedKey) {
        mountedKey = key;
        requestId = pending.request_id;
        mount(pending);
      }
      renderTimer();
    },

    tick: renderTimer,
  };
}
