import test from "node:test";
import assert from "node:assert/strict";
import * as transferRow from "../ui/js/views/transfer_row.js";
import { transferSummary } from "../ui/js/views/home.js";

test("TRUTH-9: formatEta carries 60 s / 60 min into the next unit and matches phone formatting", () => {
  assert.equal(typeof transferRow.formatEta, "function");
  const { formatEta } = transferRow;

  // AC-5 required inputs
  assert.equal(formatEta(59), "59 s");
  assert.equal(formatEta(60), "1 min");
  assert.equal(formatEta(3599), "1 h");
  assert.equal(formatEta(3600), "1 h");
  assert.equal(formatEta(5400), "1 h 30 min");
  assert.equal(formatEta(86399), "24 h");

  // Rounding carry boundaries (59.5 s -> 1 min, 3570 s -> 1 h, 7170 s -> 2 h)
  assert.equal(formatEta(0), "1 s");
  assert.equal(formatEta(59.4), "59 s");
  assert.equal(formatEta(59.5), "1 min");
  assert.equal(formatEta(59.6), "1 min");
  assert.equal(formatEta(3569), "59 min");
  assert.equal(formatEta(3570), "1 h");
  assert.equal(formatEta(3590), "1 h");
  assert.equal(formatEta(7170), "2 h");
  assert.equal(formatEta(7200), "2 h");

  // No "60 s" or "60 min" anywhere across boundary values
  for (const s of [59, 59.5, 59.9, 60, 3569, 3570, 3590, 3599, 3600, 5400, 7169, 7170, 7199, 7200, 86370, 86399, 86400]) {
    const out = formatEta(s);
    assert.equal(/\b60\s*(s|min)\b/.test(out), false, `formatEta(${s}) produced ${JSON.stringify(out)}`);
  }

  // Missing / invalid values
  for (const bad of [null, undefined, -1, NaN, Infinity, "60"]) {
    assert.equal(formatEta(bad), "");
  }
});

test("NOTIFY-061: received, finished rows can be copied, and every finished row shown in its folder; folders too", () => {
  const { actionsFor } = transferRow;
  for (const category of ["pictures", "folders"]) {
    const received = { state: "done", direction: "in", category };
    assert.deepEqual(actionsFor(received), { shown: ["copy", "reveal"], more: ["open", "delete", "remove"] });
    assert.deepEqual(actionsFor({ ...received, direction: "out" }), { shown: ["reveal"], more: ["open", "remove"] });
    assert.deepEqual(actionsFor({ ...received, state: "failed" }).shown, ["retry"]);
  }
});

const row = (state, direction, finished_at) => ({ state, direction, finished_at, bytes_per_sec: 0 });

test("NOTIFY-061: only what was received since the last look is new", () => {
  const { isNew } = transferRow;
  assert.equal(isNew(row("done", "in", 101), 100), true);
  assert.equal(isNew(row("done", "in", 100), 100), false);
  assert.equal(isNew(row("done", "out", 101), 100), false);
  assert.equal(isNew(row("failed", "in", 101), 100), false);
  assert.equal(isNew(row("active", "in", null), 100), false);
});

test("NOTIFY-061: Home counts what is new, and progress comes first", () => {
  const news = [row("done", "in", 101), row("done", "in", 102), row("done", "in", 99), row("done", "out", 103)];
  const summary = (transfers) => transferSummary({ transfers, transfers_viewed_at: 100 });
  assert.deepEqual(summary(news), { parts: [["2"], " new"], fresh: true });
  assert.deepEqual(summary([row("queued", "out", null), ...news]), { parts: [["1"], " waiting"] });
  assert.deepEqual(summary(news.slice(2)), { parts: [] });
});

test("NOTIFY-061: Home shows what is moving now, else the newest or the one that ended last", () => {
  const { latestTransfer } = transferRow;
  const [queued, active, done] = [row("queued", "out", null), row("active", "out", null), row("done", "in", 101)];
  assert.equal(latestTransfer([queued, active, done]), active);
  assert.equal(latestTransfer([done, row("done", "out", 100)]), done);
  // A long transfer that ended after a short one that began later, then one that waits above both.
  const long = row("done", "out", 102);
  assert.equal(latestTransfer([done, long]), long);
  assert.equal(latestTransfer([queued, done, long]), queued);
  assert.equal(latestTransfer([]), undefined);
});
