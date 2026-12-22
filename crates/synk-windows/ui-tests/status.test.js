import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import * as status from "../ui/js/status.js";
import { icons } from "../ui/js/icons.js";

const {
  adminHelperRow,
  delayParts,
  inputBlockText,
  networkNotices,
  notepadNoticeText,
  offersAdminHelper,
  peerStatusText,
  updateBanner,
} = status;

test("TRUTH-10: inputBlockText handles input_block 4 (remote input off), 1-3, unknown, and invalid inputs", () => {
  assert.equal(inputBlockText(4), "Remote input is off.");
  assert.equal(inputBlockText(1), "Windows is blocking Synk: an administrator window is in front.");
  assert.equal(inputBlockText(2), "Windows is blocking Synk: a UAC prompt is up.");
  assert.equal(inputBlockText(3), "Windows is blocking Synk: the PC is locked.");
  assert.equal(inputBlockText(99), "Windows is blocking Synk: a UAC prompt is up.");
  for (const bad of [0, -1, 4.5, null, undefined, "4"]) {
    assert.equal(inputBlockText(bad), null);
  }
});

test("TRUTH-2: delayParts formats connected_peer.delay_ms as network delay and handles 0 and missing/bad values", () => {
  assert.deepEqual(delayParts(2.04), [["2.0 ms"], " network delay"]);
  assert.deepEqual(delayParts(0), [["0.0 ms"], " network delay"]);
  assert.deepEqual(delayParts(-0), [["0.0 ms"], " network delay"]);
  assert.deepEqual(delayParts(undefined), ["No reading yet"]);
  assert.deepEqual(delayParts(null), ["No reading yet"]);
  assert.deepEqual(delayParts(-0.1), ["No reading yet"]);
  assert.deepEqual(delayParts(NaN), ["No reading yet"]);
  assert.deepEqual(delayParts(Infinity), ["No reading yet"]);
  assert.deepEqual(delayParts("2.04"), ["No reading yet"]);
});

test("PCUI-1: networkNotices marks rule fixable only when network.fixable === true", () => {
  const fixable = networkNotices({ category: "private", firewall_rule: "missing", fixable: true }, false);
  assert.deepEqual(fixable, [
    { kind: "rule", rule: "missing", title: "Synk's firewall rule is missing", fixable: true },
  ]);

  const domainFalse = networkNotices({ category: "domain", firewall_rule: "missing", fixable: false }, false);
  assert.deepEqual(domainFalse, [
    { kind: "rule", rule: "missing", title: "Synk's firewall rule is missing", fixable: false },
  ]);

  const missingKey = networkNotices({ category: "private", firewall_rule: "disabled" }, false);
  assert.deepEqual(missingKey, [
    { kind: "rule", rule: "disabled", title: "Synk's firewall rule is turned off", fixable: false },
  ]);

  const stringTrue = networkNotices({ category: "private", firewall_rule: "blocked", fixable: "true" }, false);
  assert.deepEqual(stringTrue, [
    { kind: "rule", rule: "blocked", title: "Windows Firewall is blocking Synk", fixable: false },
  ]);
});

test("Public alone has no firewall fix", () => {
  const pub = networkNotices({ category: "public", firewall_rule: "missing", fixable: false }, false);
  assert.deepEqual(pub.map((n) => n.kind), ["public"]);

  const pubWrong = networkNotices({ category: "public", firewall_rule: "wrong_profile" });
  assert.deepEqual(pubWrong.map((n) => n.kind), ["public"]);
});

test("Public Ethernet keeps its warning alongside one Fix for a Private or Domain network", () => {
  const mixed = { category: "public", public_networks: ["Ethernet"], fixable: true };
  for (const firewall_rule of ["ok", "wrong_profile", "blocked"]) {
    for (const block_all of [false, true]) {
      const notices = networkNotices({ ...mixed, firewall_rule, block_all });
      const warning = notices.find((n) => n.kind === "public");
      assert.equal(warning.title, "Windows treats Ethernet as Public");
      if (block_all) assert.doesNotMatch(warning.body, /allowed here/);
      // Block all is on for Public only: saying the phone can't reach Synk would contradict Fix.
      assert.equal(notices.some((n) => n.kind === "block_all"), false);
      const rules = notices.filter((n) => n.kind === "rule");
      assert.equal(rules.length, 1);
      assert.equal(rules[0].fixable, true);
      assert.match(rules[0].title, /Private or Domain/);
      assert.match(rules[0].body, /Public networks unchanged/);
    }
  }
  assert.deepEqual(networkNotices(mixed, true).map((n) => n.kind), ["public"]);
  // Once Fix has worked, or when the other network was allowed all along, neither text comes back.
  for (const block_all of [false, true]) {
    for (const firewall_rule of ["wrong_profile", "blocked"]) {
      const allowed = { ...mixed, fixable: false, allowed_on_private: true, firewall_rule, block_all };
      const notices = networkNotices(allowed);
      assert.deepEqual(notices.map((n) => n.kind), ["public"]);
      for (const n of [...notices, ...networkNotices({ ...allowed, fixable: true, allowed_on_private: false })]) {
        assert.doesNotMatch(n.body, /keeps your phone from finding|allowed here/);
      }
      const alone = networkNotices({ ...allowed, allowed_on_private: false });
      assert.match(alone.at(-1).body, /keeps your phone from finding/);
      assert.equal(alone.some((n) => n.kind === "block_all"), block_all);
    }
  }
  const publicOnly = { category: "public", firewall_rule: "ok", block_all: true, fixable: false };
  assert.deepEqual(networkNotices(publicOnly).map((n) => n.kind), ["block_all", "public"]);
});

test("TRUTH-3 / ENVIRONMENT-1: Public warning respects session category, names public_networks when disconnected, and stays truthful when connected/allowed", () => {
  // AC-1: connected over private while another network is Public -> no Public warning.
  assert.deepEqual(
    networkNotices({ category: "private", firewall_rule: "ok", public_networks: ["Ethernet"] }, true),
    []
  );

  // Connected over Public -> never claims the phone cannot find this PC, and does not list unrelated adapters.
  const connPub = networkNotices(
    { category: "public", firewall_rule: "ok", public_networks: ["Ethernet", "Wi-Fi 2"] },
    true
  );
  assert.equal(connPub.length, 1);
  assert.equal(connPub[0].kind, "public");
  assert.deepEqual(connPub[0].names, []);
  assert.equal(connPub[0].title, "Windows treats this network as Public");
  assert.equal(connPub[0].body.includes("keeps your phone from finding"), false);

  // Disconnected over Public with firewall_rule ok -> never claims Windows keeps phone from finding PC.
  const okPub = networkNotices(
    { category: "public", firewall_rule: "ok", public_networks: ["Ethernet"] },
    false
  );
  assert.equal(okPub[0].title, "Windows treats Ethernet as Public");
  assert.equal(okPub[0].body.includes("keeps your phone from finding"), false);

  // AC-2: disconnected over Public with two networks -> names both networks.
  const twoPub = networkNotices(
    { category: "public", firewall_rule: "wrong_profile", public_networks: ["Ethernet", "Wi-Fi 2"] },
    false
  );
  assert.equal(twoPub.length, 1);
  assert.deepEqual(twoPub[0].names, ["Ethernet", "Wi-Fi 2"]);
  assert.equal(twoPub[0].title, "Windows treats Ethernet and Wi-Fi 2 as Public");
  assert.equal(twoPub[0].body, "That keeps your phone from finding this PC. Which network is it?");

  // Three networks join with commas and "and".
  const threePub = networkNotices(
    { category: "public", firewall_rule: "missing", public_networks: ["Ethernet", "Wi-Fi 2", "USB"] },
    false
  );
  assert.equal(threePub[0].title, "Windows treats Ethernet, Wi-Fi 2 and USB as Public");

  // AC-3 / INV-3: missing, null, string, non-string entries, 300-char name, HTML payload.
  for (const bad of [undefined, null, "Ethernet", 42, [], ["", "   ", 123, null]]) {
    const res = networkNotices({ category: "public", firewall_rule: "wrong_profile", public_networks: bad }, false);
    assert.deepEqual(res[0].names, []);
    assert.equal(res[0].title, "Windows treats this network as Public");
  }
  const longName = "A".repeat(300);
  const xss = "<img src=x onerror=alert(1)>";
  const adv = networkNotices(
    { category: "public", firewall_rule: "wrong_profile", public_networks: [longName, xss] },
    false
  );
  assert.deepEqual(adv[0].names, [longName, xss]);
  assert.equal(adv[0].title, `Windows treats ${longName} and ${xss} as Public`);
});

test("block_all: replaces firewall rule notice when network.block_all === true while disconnected", () => {
  const blocked = networkNotices({ category: "private", firewall_rule: "missing", fixable: true, block_all: true }, false);
  assert.deepEqual(blocked, [{ kind: "block_all" }]);

  // Connected suppresses block_all just like the firewall rule notice.
  const connected = networkNotices({ category: "private", firewall_rule: "missing", fixable: true, block_all: true }, true);
  assert.deepEqual(connected, []);

  // Non-boolean truthy block_all does not trigger the notice.
  const stringBlock = networkNotices({ category: "private", firewall_rule: "ok", block_all: "true" }, false);
  assert.deepEqual(stringBlock, []);
});

test("INV-3: networkNotices tolerates missing, null, or wrong-type network", () => {
  assert.deepEqual(networkNotices(null, false), []);
  assert.deepEqual(networkNotices(undefined, false), []);
  assert.deepEqual(networkNotices(42, false), []);
  assert.deepEqual(
    networkNotices({ category: 1, firewall_rule: null, fixable: 1, block_all: 1, firewall_product: 9, vpn: 8, managed: 1 }, false),
    []
  );
});

test("PCUI-2: dead icons and unused status exports are absent", () => {
  assert.equal("timer" in icons, false);
  assert.equal("reset" in icons, false);
  assert.equal("progressPercent" in status, false);
  assert.equal("relativeTime" in status, false);
});

test("PCUI-8: peerStatusText formats natural relative dates with injected now", () => {
  // 22 Dec 2026 15:00 local time: 40 days earlier is 12 Nov 2026, 400 days earlier is 17 Nov 2025.
  const nowMs = new Date(2026, 11, 22, 15, 0, 0).getTime();
  const nowSec = Math.floor(nowMs / 1000);
  const DAY = 86400;

  assert.equal(peerStatusText({ last_connected_unix: nowSec - 60 }, true, nowMs), "Connected now");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - 3600 }, false, nowMs), "Last connected today");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - DAY }, false, nowMs), "Last connected yesterday");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - 3 * DAY }, false, nowMs), "Last connected 3 days ago");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - 8 * DAY }, false, nowMs), "Last connected 8 days ago");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - 40 * DAY }, false, nowMs), "Last connected on 12 Nov");
  assert.equal(peerStatusText({ last_connected_unix: nowSec - 400 * DAY }, false, nowMs), "Last connected on 17 Nov 2025");
  assert.equal(peerStatusText({ last_connected_unix: 0, paired_at_unix: nowSec - 400 * DAY }, false, nowMs), "Paired on 17 Nov 2025");
  assert.equal(peerStatusText({ last_connected_unix: 0, paired_at_unix: 0 }, false, nowMs), "Paired");
  assert.equal(peerStatusText({}, false, nowMs), "Paired");
  assert.equal(peerStatusText({ last_connected_unix: nowSec + 7200 }, false, nowMs), "Last connected today");
  assert.equal(peerStatusText({ last_connected_unix: "123", paired_at_unix: null }, false, nowMs), "Paired");
});

test("the admin helper row is hidden unless the daemon reports a state it knows", () => {
  for (const snapshot of [null, {}, { admin_helper: null }, { admin_helper: 789 }, { admin_helper: "bogus" }, { admin_helper: "toString" }]) {
    assert.equal(adminHelperRow(snapshot), null);
    assert.equal(offersAdminHelper(snapshot), false);
  }
});

test("A9: each admin helper state has its switch, line and button", () => {
  const rows = [
    // state, switch on, busy, failed, line, button
    ["off", false, false, false, "Adds a small helper service. Approve it at the PC: your phone can't reach that prompt until the helper is on.", ""],
    ["failed", true, false, true, "The helper is installed but did not answer.", "Repair helper"],
    ["outdated", true, false, false, "An update for the helper is ready. It asks for administrator approval.", "Update helper"],
    ["on", true, false, false, "Your phone can control administrator windows and UAC prompts.", ""],
  ];
  for (const [state, on, busy, failed, line, button] of rows) {
    assert.deepEqual(adminHelperRow({ admin_helper: state }), { on, busy, failed, line, button }, state);
  }
  // While the administrator step runs the switch shows what was asked for.
  for (const on of [true, false]) {
    assert.deepEqual(adminHelperRow({ admin_helper: "working", admin_helper_turning_on: on }), {
      on,
      busy: true,
      failed: false,
      line: "Waiting for administrator approval…",
      button: "",
    });
  }
});

test("A9: the blocked-input notice offers the helper only where it can help", () => {
  for (const state of ["off", "failed", "outdated", "working", "on"]) {
    for (const block of [1, 2, 3, 4]) {
      const want = ["off", "failed", "outdated"].includes(state) && block < 3;
      assert.equal(offersAdminHelper({ admin_helper: state, input_block: block }), want, `${state} ${block}`);
    }
  }
});

test("PCUI-6: updateBanner handles ready, failed, downloading, available, and malformed inputs", () => {
  assert.deepEqual(updateBanner({ version: "0.5.1", state: "ready", progress: 1 }), {
    title: ["Synk ", ["0.5.1"], " is ready"],
    sub: ["Synk restarts to finish"],
    actions: [],
  });

  assert.deepEqual(updateBanner({ version: "0.5.1", state: "failed", progress: 0 }), {
    title: ["Couldn't update to ", ["0.5.1"], "."],
    actions: ["later", "install"],
  });

  assert.deepEqual(updateBanner({ version: "0.5.1", state: "downloading", progress: 0.426 }), {
    title: ["Downloading Synk ", ["0.5.1"]],
    sub: [["43 %"]],
    percent: 43,
    actions: [],
  });
  assert.equal(updateBanner({ version: "0.5.1", state: "downloading", progress: -2 }).percent, 0);
  assert.equal(updateBanner({ version: "0.5.1", state: "downloading", progress: 5 }).percent, 100);
  assert.equal(updateBanner({ version: "0.5.1", state: "downloading", progress: "bad" }).percent, 0);

  assert.deepEqual(updateBanner({ version: "0.5.1", state: "available" }), {
    title: ["Synk ", ["0.5.1"], " is available"],
    notes: true,
    actions: ["later", "install"],
  });

  assert.equal(updateBanner(null), null);
  assert.equal(updateBanner(42), null);
  assert.equal(updateBanner({ version: null, state: "ready" }), null);
  assert.equal(updateBanner({ version: "", state: "failed" }), null);
});

test("PCUI-9: firewall Fix button uses shared guardInFlight with no inline aria-disabled copy", () => {
  const src = fs.readFileSync(new URL("../ui/js/views/home.js", import.meta.url), "utf8");
  const sets = src.match(/setAttribute\("aria-disabled",\s*"true"\)/g) || [];
  assert.equal(sets.length, 1, `Expected 1 aria-disabled setter (inside guardInFlight), found ${sets.length}`);
  assert.match(src, /fix\.addEventListener\("click",\s*\(\)\s*=>\s*guardInFlight\(/);
});

test("TRUTH-11: pairing button reads 'Pair new phone' in every state and 'Pair a phone' appears nowhere in ui/", () => {
  const uiRoot = new URL("../ui/", import.meta.url);
  const scan = (dir) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const url = new URL(entry.name + (entry.isDirectory() ? "/" : ""), dir);
      if (entry.isDirectory()) scan(url);
      else if (/\.(js|html|css)$/.test(entry.name)) {
        const text = fs.readFileSync(url, "utf8");
        assert.equal(/pair a phone/i.test(text), false, `Found "Pair a phone" in ${entry.name}`);
      }
    }
  };
  scan(uiRoot);
  const homeSrc = fs.readFileSync(new URL("../ui/js/views/home.js", import.meta.url), "utf8");
  assert.match(homeSrc, /id="btn-pair">[^<]*<span>Pair new phone<\/span><\/button>/);
  assert.match(homeSrc, /id="btn-pair-first">Pair new phone<\/button>/);
});

test("ADVANCED-060: the Notepad notice is there only while it is open, with both answers", () => {
  const [title, body] = notepadNoticeText(true);
  assert.equal(title, "Text garbled in Notepad?");
  assert.match(body, /Type slower fixes it\. You can change it later in Settings, under Advanced\.$/);
  for (const closed of [false, undefined, null]) assert.equal(notepadNoticeText(closed), null);
  const src = fs.readFileSync(new URL("../ui/js/views/home.js", import.meta.url), "utf8");
  assert.match(src, /answer\("slower", \(\) => handlers\.updateSettings\(\{ type_slower: true \}\)\)/);
  assert.match(src, /answer\("dismiss", handlers\.dismissNotepadNotice\)/);
});
