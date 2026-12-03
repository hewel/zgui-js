import assert from "node:assert/strict";
import { test } from "node:test";
import { headingToward, solvePopper } from "../../packages/ui/dist/components/index.js";

function mulberry32(seed) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const intRange = (rng, lo, hi) => lo + Math.floor(rng() * (hi - lo + 1));

test("solvePopper produces every side and alignment", () => {
  const anchor = { x: 300, y: 200, width: 100, height: 30 };
  const floating = { width: 60, height: 40 };
  const viewport = { x: 0, y: 0, width: 800, height: 600 };
  for (const [side, align, x, y] of [
    ["bottom", "start", 300, 234],
    ["bottom", "center", 320, 234],
    ["bottom", "end", 340, 234],
    ["top", "start", 300, 156],
    ["top", "center", 320, 156],
    ["top", "end", 340, 156],
    ["left", "start", 236, 200],
    ["left", "center", 236, 195],
    ["left", "end", 236, 190],
    ["right", "start", 404, 200],
    ["right", "center", 404, 195],
    ["right", "end", 404, 190],
  ]) {
    const solved = solvePopper(anchor, floating, viewport, { placement: { side, align } });
    assert.deepEqual(solved.origin, { x, y }, `${side}/${align}`);
    assert.deepEqual(solved.placement, { side, align });
    assert.equal(solved.overflow, 0);
  }
});

test("solvePopper flips, shifts, and caps against viewport edges", () => {
  const v = { x: 0, y: 0, width: 800, height: 600 };
  let p = solvePopper({ x: 100, y: 560, width: 80, height: 24 }, { width: 200, height: 160 }, v);
  assert.deepEqual(p.origin, { x: 40, y: 396 });
  assert.equal(p.placement.side, "top");
  assert.equal(p.overflow, 0);

  p = solvePopper({ x: 760, y: 100, width: 30, height: 30 }, { width: 240, height: 100 }, v);
  assert.deepEqual(p.origin, { x: 552, y: 134 });
  assert.equal(p.placement.side, "bottom");

  p = solvePopper({ x: 4, y: 100, width: 30, height: 30 }, { width: 240, height: 100 }, v);
  assert.equal(p.origin.x, 8);

  const a = { x: 100, y: 300, width: 80, height: 24 };
  const first = solvePopper(a, { width: 200, height: 700 }, v);
  const capped = solvePopper(a, { width: 200, height: first.available.height }, v);
  assert.equal(first.placement.side, "top");
  assert.deepEqual(first.origin, { x: 40, y: 8 });
  assert.equal(first.available.height, 288);
  assert.deepEqual(capped.origin, first.origin);
  assert.deepEqual(capped.placement, first.placement);
  assert.deepEqual(capped.available, first.available);
  assert.equal(capped.overflow, 0);

  p = solvePopper({ x: 100, y: 200, width: 80, height: 24 }, { width: 200, height: 700 }, v);
  assert.equal(p.placement.side, "bottom");
  assert.equal(p.available.height, 364);
  assert.deepEqual(
    solvePopper({ x: 100, y: 200, width: 80, height: 24 }, { width: 200, height: 364 }, v).origin,
    p.origin,
  );

  p = solvePopper({ x: 700, y: 200, width: 80, height: 30 }, { width: 200, height: 100 }, v, {
    placement: { side: "right", align: "center" },
  });
  assert.equal(p.placement.side, "left");
  assert.deepEqual(p.origin, { x: 496, y: 165 });

  p = solvePopper({ x: 100, y: 560, width: 80, height: 24 }, { width: 200, height: 160 }, v, {
    flip: false,
  });
  assert.equal(p.placement.side, "bottom");
  assert.equal(p.origin.y, 588);
  assert.equal(p.overflow, 148);

  p = solvePopper({ x: 760, y: 100, width: 30, height: 30 }, { width: 240, height: 100 }, v, {
    shift: false,
  });
  assert.equal(p.origin.x, 655);

  p = solvePopper({ x: 100, y: 590, width: 80, height: 10 }, { width: 200, height: 100 }, v, {
    flip: false,
  });
  assert.equal(p.available.height, 0);

  p = solvePopper(
    { x: 120, y: 320, width: 40, height: 20 },
    { width: 200, height: 120 },
    { x: 100, y: 50, width: 400, height: 300 },
  );
  assert.deepEqual(p.origin, { x: 108, y: 196 });
  assert.equal(p.placement.side, "top");
});

test("solvePopper validates options and accepts negative offsets", () => {
  const v = { x: 0, y: 0, width: 800, height: 600 };
  const a = { x: 300, y: 200, width: 100, height: 30 };
  const f = { width: 60, height: 40 };
  assert.throws(() => solvePopper(a, f, v, { offset: Number.NaN }), RangeError);
  assert.throws(() => solvePopper(a, f, v, { padding: Number.POSITIVE_INFINITY }), RangeError);
  assert.throws(
    () => solvePopper(a, f, v, { placement: { side: "middle", align: "center" } }),
    TypeError,
  );
  assert.throws(() => solvePopper(a, f, v, { placement: { side: "bottom" } }), TypeError);
  assert.throws(() => solvePopper(a, f, v, { flip: 1 }), TypeError);
  const shifted = solvePopper(a, f, v, { offset: -10 });
  assert.equal(shifted.origin.y, 220);
  assert.equal(solvePopper(a, f, v).origin.y, 234);
});

test("property: solvePopper always produces finite non-negative bounds and fits when space permits", () => {
  const rng = mulberry32(0x10010001);
  const sides = ["top", "right", "bottom", "left"];
  const aligns = ["start", "center", "end"];

  for (let i = 0; i < 250; i++) {
    const vx = intRange(rng, -50, 50);
    const vy = intRange(rng, -50, 50);
    const vw = intRange(rng, 240, 1400);
    const vh = intRange(rng, 240, 1000);
    const viewport = { x: vx, y: vy, width: vw, height: vh };

    const aw = intRange(rng, 16, Math.min(200, vw - 20));
    const ah = intRange(rng, 16, Math.min(120, vh - 20));
    const anchor = {
      x: intRange(rng, vx, vx + vw - aw),
      y: intRange(rng, vy, vy + vh - ah),
      width: aw,
      height: ah,
    };

    const fw = intRange(rng, 40, 260);
    const fh = intRange(rng, 30, 220);
    const offset = intRange(rng, 0, 16);
    const padding = intRange(rng, 0, 16);
    const side = sides[intRange(rng, 0, sides.length - 1)];
    const align = aligns[intRange(rng, 0, aligns.length - 1)];
    const flip = rng() < 0.85;
    const shift = rng() < 0.85;

    const solution = solvePopper(anchor, { width: fw, height: fh }, viewport, {
      placement: { side, align },
      offset,
      padding,
      flip,
      shift,
    });

    assert.ok(Number.isFinite(solution.origin.x), `trial ${i}: origin.x finite`);
    assert.ok(Number.isFinite(solution.origin.y), `trial ${i}: origin.y finite`);
    assert.ok(solution.available.width >= 0, `trial ${i}: available.width >= 0`);
    assert.ok(solution.available.height >= 0, `trial ${i}: available.height >= 0`);
    assert.ok(solution.overflow >= 0, `trial ${i}: overflow >= 0`);
    assert.ok(sides.includes(solution.placement.side));
    assert.equal(solution.placement.align, align);

    const verticalSpace = Math.max(anchor.y - vy, vy + vh - (anchor.y + ah));
    const horizontalSpace = Math.max(anchor.x - vx, vx + vw - (anchor.x + aw));
    const isVert = solution.placement.side === "top" || solution.placement.side === "bottom";
    const mainFit = isVert
      ? verticalSpace >= fh + offset + padding && vw - 2 * padding >= fw
      : horizontalSpace >= fw + offset + padding && vh - 2 * padding >= fh;
    if (flip && shift && mainFit) {
      assert.equal(solution.overflow, 0, `trial ${i}: zero overflow expected`);
    }
  }
});

test("headingToward checks inclusive hover corridor triangles from left and right edges", () => {
  const target = { x: 200, y: 100, width: 120, height: 100 };

  // Approach from the left: near edge is x = 200, y in [100, 200].
  const leftOrigin = { x: 100, y: 150 };
  assert.equal(headingToward(leftOrigin, { x: 150, y: 150 }, target), true, "center of corridor");
  assert.equal(headingToward(leftOrigin, { x: 150, y: 125 }, target), true, "top edge boundary");
  assert.equal(headingToward(leftOrigin, { x: 200, y: 200 }, target), true, "bottom corner vertex");
  assert.equal(headingToward(leftOrigin, { x: 100, y: 150 }, target), true, "origin vertex");
  assert.equal(headingToward(leftOrigin, { x: 150, y: 120 }, target), false, "above top ray");
  assert.equal(headingToward(leftOrigin, { x: 90, y: 150 }, target), false, "moving away");
  assert.equal(headingToward(leftOrigin, { x: 210, y: 150 }, target), false, "past near edge");

  // Approach from the right: near edge is x = 320, y in [100, 200].
  const rightOrigin = { x: 420, y: 150 };
  assert.equal(
    headingToward(rightOrigin, { x: 370, y: 150 }, target),
    true,
    "right corridor inside",
  );
  assert.equal(headingToward(rightOrigin, { x: 370, y: 175 }, target), true, "right bottom edge");
  assert.equal(headingToward(rightOrigin, { x: 370, y: 180 }, target), false, "below bottom ray");
  assert.equal(
    headingToward(rightOrigin, { x: 430, y: 150 }, target),
    false,
    "moving further right",
  );
});
