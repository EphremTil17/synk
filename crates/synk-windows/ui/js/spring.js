// Spring physics for the switch knob: each edge is a damped harmonic oscillator, and the leading edge is
// the stiffer one, so the knob stretches toward its target and then catches up.

export const LEAD = { stiffness: 340, damping: 22 };
export const TRAIL = { stiffness: 170, damping: 22 };

const REST_DISTANCE = 0.25; // px
const REST_SPEED = 2; // px/s

// One oscillator, mass 1. Both spring presets are underdamped, so a step is the exact analytic solution
// for any dt: the motion is the same at 60 Hz, 120 Hz and with uneven frame times.
class Spring {
  constructor(position, params) {
    this.position = position;
    this.velocity = 0;
    this.target = position;
    this.params = params;
  }

  get resting() {
    return Math.abs(this.position - this.target) < REST_DISTANCE && Math.abs(this.velocity) < REST_SPEED;
  }

  // Keeps the current position and velocity; only the target and the spring constants change.
  retarget(target, params) {
    this.target = target;
    this.params = params;
  }

  snap(position) {
    this.position = position;
    this.velocity = 0;
    this.target = position;
  }

  step(dt) {
    const { stiffness, damping } = this.params;
    const decay = damping / 2;
    const wd = Math.sqrt(stiffness - decay * decay);
    const offset = this.position - this.target;
    const envelope = Math.exp(-decay * dt);
    const cos = Math.cos(wd * dt);
    const sin = Math.sin(wd * dt);

    const next = envelope * (offset * cos + ((this.velocity + decay * offset) / wd) * sin);
    this.velocity = envelope * (this.velocity * cos - ((decay * this.velocity + stiffness * offset) / wd) * sin);
    this.position = this.target + next;
    if (this.resting) this.snap(this.target);
  }
}

// Two independent edges, clamped when rendered (never inside the springs) to [lowest, highest].
export function createGlide(lowest, highest) {
  const leftEdge = new Spring(lowest, TRAIL);
  const rightEdge = new Spring(lowest, TRAIL);

  return {
    get resting() {
      return leftEdge.resting && rightEdge.resting;
    },

    snap(nextLeft, nextRight) {
      leftEdge.snap(nextLeft);
      rightEdge.snap(nextRight);
    },

    // The edge on the side of travel leads, the other trails.
    moveTo(nextLeft, nextRight) {
      const rightward = nextLeft >= leftEdge.target;
      leftEdge.retarget(nextLeft, rightward ? TRAIL : LEAD);
      rightEdge.retarget(nextRight, rightward ? LEAD : TRAIL);
    },

    step(dt) {
      leftEdge.step(dt);
      rightEdge.step(dt);
    },

    rendered() {
      const renderedLeft = Math.max(leftEdge.position, lowest);
      const renderedRight = Math.min(rightEdge.position, highest);
      return { left: renderedLeft, width: Math.max(renderedRight - renderedLeft, 0) };
    },
  };
}
