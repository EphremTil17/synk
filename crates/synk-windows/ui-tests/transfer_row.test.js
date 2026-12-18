import test from "node:test";
import assert from "node:assert/strict";
import * as transferRow from "../ui/js/views/transfer_row.js";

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
