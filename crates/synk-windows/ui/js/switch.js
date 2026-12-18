// Switch state and knob animation. The knob is the .toggle's ::after; one shared frame loop springs each
// moving knob and writes its geometry to --knob-left / --knob-width.

import { createGlide } from "./spring.js";

const INSET = 3; // px, the knob's gap to the track: keep equal to `top` in .toggle::after
const MAX_DT = 1 / 30; // a stalled frame never makes the knob jump
const FIRST_DT = 1 / 60; // the frame after a click already moves the knob

const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
const knobs = new WeakMap();
const moving = new Set();
const unplaced = [];
let frame = 0;
let lastTime = 0;

// Knob edges at rest as [left, right]: off then on.
function measure(button) {
  const width = button.clientWidth;
  const size = button.clientHeight - 2 * INSET;
  return [
    [INSET, INSET + size],
    [width - INSET - size, width - INSET],
  ];
}

function draw(knob) {
  const { left, width } = knob.glide.rendered();
  knob.button.style.setProperty("--knob-left", `${left}px`);
  knob.button.style.setProperty("--knob-width", `${width}px`);
}

function snap(knob) {
  const [left, right] = knob.stops[Number(knob.on)];
  knob.glide.snap(left, right);
  moving.delete(knob);
  draw(knob);
}

// Measures the tracks, then puts each knob at rest on its state: all reads before any write, so the
// batch costs one layout.
function place(list) {
  const stops = list.map((knob) => measure(knob.button));
  list.forEach((knob, i) => {
    knob.stops = stops[i];
    knob.glide = createGlide(stops[i][0][0], stops[i][1][1]);
    snap(knob);
  });
}

function run(now) {
  const dt = lastTime ? Math.min((now - lastTime) / 1000, MAX_DT) : FIRST_DT;
  lastTime = now;
  for (const knob of moving) {
    knob.glide.step(dt);
    draw(knob);
    if (knob.glide.resting) moving.delete(knob);
  }
  frame = moving.size > 0 ? requestAnimationFrame(run) : 0;
}

function resnap() {
  place([...document.querySelectorAll(".toggle")].map((button) => knobs.get(button)).filter(Boolean));
}

window.addEventListener("resize", resnap);
document.fonts?.addEventListener("loadingdone", resnap);

// A new knob rests on its state without animating. Knobs registered in one task are placed together
// in a microtask, before the first paint.
function register(button, on) {
  const knob = { button, on, pending: 0, settled: undefined };
  knobs.set(button, knob);
  button.setAttribute("aria-checked", String(on));
  unplaced.push(knob);
  if (unplaced.length === 1) queueMicrotask(() => place(unplaced.splice(0)));
  return knob;
}

function move(knob, on) {
  knob.on = on;
  knob.button.setAttribute("aria-checked", String(on));
  if (!knob.glide) return;
  if (reducedMotion.matches) {
    snap(knob);
    return;
  }
  knob.glide.moveTo(...knob.stops[Number(on)]);
  moving.add(knob);
  if (!frame) {
    lastTime = 0;
    frame = requestAnimationFrame(run);
  }
}

// Sets a switch to `on` from the app state: the first call, and any call while motion is reduced, jump to
// the state; a call that changes the state glides there; a call that repeats it leaves a moving knob alone.
// While a click's save is in flight the switch keeps what the user chose, so a response to an earlier
// click never pulls the knob back; a state that differs is applied once the last save settles.
export function setSwitch(button, on) {
  const value = Boolean(on);
  const knob = knobs.get(button);
  if (!knob) {
    register(button, value);
    return;
  }
  if (knob.pending > 0) {
    knob.settled = knob.on === value ? undefined : value;
    return;
  }
  if (knob.on !== value) move(knob, value);
}

// Makes the whole row of each switch under `root` toggle it, so the row is the click target. A click on another
// control in the row (an info button, a link in its popover) stays with that control.
export function rowToggles(root) {
  for (const button of root.querySelectorAll(".row-item > .toggle, .set-row > .toggle")) {
    const row = button.parentElement;
    row.classList.add("clickable");
    row.addEventListener("click", (event) => {
      if (!event.target.closest("button, a, input, select, .tip")) button.click();
    });
  }
}

// Flips a switch at once, for a click, then runs `commit(newState)`, which returns the save's promise.
export function flipSwitch(button, commit) {
  const knob = knobs.get(button) ?? register(button, button.getAttribute("aria-checked") === "true");
  move(knob, !knob.on);
  knob.pending += 1;
  commit(knob.on).finally(() => {
    knob.pending -= 1;
    if (knob.pending > 0) return;
    const settled = knob.settled;
    knob.settled = undefined;
    if (settled !== undefined && settled !== knob.on) move(knob, settled);
  });
}
