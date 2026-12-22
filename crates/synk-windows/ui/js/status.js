// What Home says about the connection, the network and Synk itself, as small pure functions of the snapshot.

// The one-way network delay from the daemon (`connected_peer.delay_ms`), in ms with one decimal, as setParts parts.
export function delayParts(delayMs) {
  if (typeof delayMs !== "number" || !Number.isFinite(delayMs) || delayMs < 0) return ["No reading yet"];
  return [[`${(delayMs + 0).toFixed(1)} ms`], " network delay"];
}

// Why input stops, by `input_block` (contract sections 5 and 7). Unknown values read as a UAC prompt.
const BLOCKED = {
  1: "Windows is blocking Synk: an administrator window is in front.",
  2: "Windows is blocking Synk: a UAC prompt is up.",
  3: "Windows is blocking Synk: the PC is locked.",
  4: "Remote input is off.",
};

export function inputBlockText(block) {
  if (typeof block !== "number" || !Number.isInteger(block) || block <= 0) return null;
  return Object.hasOwn(BLOCKED, block) ? BLOCKED[block] : BLOCKED[2];
}

const RULE_TITLES = {
  missing: "Synk's firewall rule is missing",
  disabled: "Synk's firewall rule is turned off",
  wrong_profile: "Synk's firewall rule does not cover this network",
  blocked: "Windows Firewall is blocking Synk",
};

function joinAnd(parts) {
  return parts.length < 2 ? parts.join("") : `${parts.slice(0, -1).join(", ")} and ${parts.at(-1)}`;
}

function cleanNames(list) {
  if (!Array.isArray(list)) return [];
  const out = [];
  for (const item of list) {
    if (typeof item !== "string") continue;
    const name = item.trim();
    if (name && !out.includes(name)) out.push(name);
  }
  return out;
}

// While connected, only warn about the session's own Public network.
export function networkNotices(network, connected = false) {
  if (!network || typeof network !== "object") return [];
  const notices = [];
  const isPublic = network.category === "public";
  const rule = network.firewall_rule;
  // On Public, block_all describes Public only; when Synk is allowed on another connected network,
  // or Fix can allow it there, saying the phone can't find or reach this PC would be wrong.
  const fixElsewhere = isPublic && network.fixable === true;
  const elsewhere = fixElsewhere || (isPublic && network.allowed_on_private === true);
  if (!connected) {
    if (network.block_all === true && !elsewhere) {
      notices.push({ kind: "block_all" });
    } else if (Object.hasOwn(RULE_TITLES, rule) && !isPublic) {
      notices.push({ kind: "rule", rule, title: RULE_TITLES[rule], fixable: network.fixable === true });
    }
  }
  if (isPublic) {
    const names = connected ? [] : cleanNames(network.public_networks);
    notices.push({
      kind: "public",
      names,
      title: names.length ? `Windows treats ${joinAnd(names)} as Public` : "Windows treats this network as Public",
      body: connected
        ? "Your phone is connected on this Public network. Which network is it?"
        : rule === "ok" && network.block_all !== true
          ? "Synk is allowed here, though shared networks often block devices from seeing each other. Which network is it?"
          : elsewhere
            ? "Shared networks often block devices from seeing each other. Which network is it?"
            : "That keeps your phone from finding this PC. Which network is it?",
    });
    // The rule and block_all describe Public, but Fix targets a different profile.
    if (!connected && fixElsewhere) {
      notices.push({
        kind: "rule",
        fixable: true,
        title: "Allow Synk on a Private or Domain network",
        body: "Fix leaves Public networks unchanged. Windows will ask for an administrator.",
      });
    }
  }
  if (!connected) {
    if (typeof network.firewall_product === "string" && network.firewall_product) {
      notices.push({ kind: "product", name: network.firewall_product });
    }
    if (typeof network.vpn === "string" && network.vpn) {
      notices.push({ kind: "vpn", name: network.vpn });
    }
    if (network.managed === true) notices.push({ kind: "managed" });
  }
  return notices;
}

// Title and body of the notice about text garbled in the new Notepad, or null while it is not open.
export function notepadNoticeText(open) {
  if (open !== true) return null;
  return [
    "Text garbled in Notepad?",
    "The new Notepad can't always keep up with fast typing. Type slower fixes it. You can change it later in Settings, under Advanced.",
  ];
}

// The update banner's text for each state, or null when there is nothing to show.
export function updateBanner(update) {
  if (typeof update?.version !== "string" || !update.version) return null;
  const percent = progressPercent(update.progress);
  switch (update.state) {
    case "downloading":
      return { title: ["Downloading Synk ", [update.version]], sub: [[`${percent} %`]], percent, actions: [] };
    case "ready":
      return { title: ["Synk ", [update.version], " is ready"], sub: ["Synk restarts to finish"], actions: [] };
    case "failed":
      return { title: ["Couldn't update to ", [update.version], "."], actions: ["later", "install"] };
    default:
      return { title: ["Synk ", [update.version], " is available"], notes: true, actions: ["later", "install"] };
  }
}

// `progress` is a 0.0-1.0 fraction (contract section 4), clamped to [0, 1] and rounded to whole percent.
function progressPercent(progress) {
  const value = typeof progress === "number" && Number.isFinite(progress) ? progress : 0;
  return Math.round(Math.min(1, Math.max(0, value)) * 100);
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAY_MS = 86400 * 1000;

// "today", "yesterday", "3 days ago", "on 12 Nov", or "on 12 Nov 2025" for dates past a year.
function relativeDay(unixSecs, nowMs = Date.now()) {
  if (typeof unixSecs !== "number" || !Number.isFinite(unixSecs) || unixSecs <= 0) return "";
  const then = new Date(unixSecs * 1000);
  const now = new Date(nowMs);
  const days = Math.round(
    (Date.UTC(now.getFullYear(), now.getMonth(), now.getDate()) -
      Date.UTC(then.getFullYear(), then.getMonth(), then.getDate())) /
      DAY_MS
  );
  if (days <= 0) return "today";
  if (days === 1) return "yesterday";
  if (days < 14) return `${days} days ago`;
  const date = `${then.getDate()} ${MONTHS[then.getMonth()]}`;
  return days >= 365 ? `on ${date} ${then.getFullYear()}` : `on ${date}`;
}

export function peerStatusText(peer, active, nowMs = Date.now()) {
  if (active) return "Connected now";
  const lastConnected = relativeDay(peer?.last_connected_unix, nowMs);
  if (lastConnected) return `Last connected ${lastConnected}`;
  const paired = relativeDay(peer?.paired_at_unix, nowMs);
  if (paired) return `Paired ${paired}`;
  return "Paired";
}

// The line under the title and the small button (or none) of the admin helper row, by `admin_helper`.
const ADMIN_HELPER = {
  working: { line: "Waiting for administrator approval…" },
  off: { line: "Adds a small helper service. Approve it at the PC: your phone can't reach that prompt until the helper is on." },
  failed: { line: "The helper is installed but did not answer.", button: "Repair helper" },
  outdated: { line: "An update for the helper is ready. It asks for administrator approval.", button: "Update helper" },
  on: { line: "Your phone can control administrator windows and UAC prompts." },
};

// The admin helper row, or null when the daemon reports no known admin_helper state (a Store build). While an
// administrator step runs the switch shows what was asked for and does not react.
export function adminHelperRow(snapshot) {
  const state = snapshot?.admin_helper;
  if (typeof state !== "string" || !Object.hasOwn(ADMIN_HELPER, state)) return null;
  const { line, button = "" } = ADMIN_HELPER[state];
  const busy = state === "working";
  return {
    on: busy ? snapshot.admin_helper_turning_on === true : state !== "off",
    busy,
    failed: state === "failed",
    line,
    button,
  };
}

// The blocked-input notice offers the helper where turning it on, repairing or updating it can help: not while
// it works, and not for a locked PC or remote input that is off.
export function offersAdminHelper(snapshot) {
  return (
    ["off", "failed", "outdated"].includes(snapshot?.admin_helper) &&
    snapshot.input_block !== 3 &&
    snapshot.input_block !== 4
  );
}
