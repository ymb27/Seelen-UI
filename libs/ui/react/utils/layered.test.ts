import assert from "node:assert/strict";
import { test } from "node:test";
import { isPointInsidePhysicalRect, LayeredHitboxController } from "./layered.ts";

const INTERACTIVE = { tag: "taskbar" } as unknown as Element;
const BODY = { tag: "body" } as unknown as Element;

test("isPointInsidePhysicalRect uses half-open physical bounds and rejects empty rects", () => {
  const rect = { x: 100, y: 1000, width: 500, height: 80 };
  assert.equal(isPointInsidePhysicalRect(100, 1000, rect), true);
  assert.equal(isPointInsidePhysicalRect(599, 1079, rect), true);
  assert.equal(isPointInsidePhysicalRect(600, 1079, rect), false);
  assert.equal(isPointInsidePhysicalRect(599, 1080, rect), false);
  assert.equal(isPointInsidePhysicalRect(99, 1000, rect), false);
  assert.equal(isPointInsidePhysicalRect(100, 1000, { x: 100, y: 1000, width: 0, height: 80 }), false);
});

test("leaving the window or getting null from elementFromPoint immediately restores click-through", async () => {
  const ignoreCalls: boolean[] = [];
  const hoverEvents: boolean[] = [];
  let hit: Element | null = INTERACTIVE;

  const ctrl = new LayeredHitboxController({
    getPhysicalRect: () => ({ x: 0, y: 1088, width: 3440, height: 352 }),
    shouldAllowMouseEvent: (el) => el === INTERACTIVE,
    onHoverChange: (hovered) => hoverEvents.push(hovered),
    elementFromPoint: () => hit,
    getDevicePixelRatio: () => 1.25,
    setIgnoreCursorEvents: (ignore) => {
      ignoreCalls.push(ignore);
    },
  });

  await ctrl.initialize();
  assert.deepEqual(ignoreCalls, [true]);

  // Enter interactive Dock surface -> disable click-through, mark hovered
  ctrl.handleMouseMove(1720, 1400);
  await Promise.resolve();
  assert.equal(ctrl.hovered, true);
  assert.deepEqual(ignoreCalls, [true, false]);
  assert.deepEqual(hoverEvents, [true]);

  // Fast mouse jump straight outside the webview window -> must restore click-through & clear hover
  ctrl.handleMouseMove(1720, 500);
  await Promise.resolve();
  assert.equal(ctrl.hovered, false);
  assert.deepEqual(ignoreCalls, [true, false, true]);
  assert.deepEqual(hoverEvents, [true, false]);

  // Re-enter interactive surface, then elementFromPoint returns null
  ctrl.handleMouseMove(1720, 1400);
  await Promise.resolve();
  hit = null;
  ctrl.handleMouseMove(1720, 1410);
  await Promise.resolve();
  assert.equal(ctrl.hovered, false);
  assert.deepEqual(ignoreCalls, [true, false, true, false, true]);
  assert.deepEqual(hoverEvents, [true, false, true, false]);
});

test("converts multi-monitor physical coordinates using actual DPR and re-evaluates on sync()", async () => {
  const queries: Array<[number, number]> = [];
  const ignoreCalls: boolean[] = [];
  let dockHidden = false;

  const ctrl = new LayeredHitboxController({
    getPhysicalRect: () => ({ x: -1920, y: 800, width: 1920, height: 280 }),
    shouldAllowMouseEvent: (el) => !dockHidden && el === INTERACTIVE,
    elementFromPoint: (x, y) => {
      queries.push([x, y]);
      return INTERACTIVE;
    },
    getDevicePixelRatio: () => 1.5,
    setIgnoreCursorEvents: (ignore) => {
      ignoreCalls.push(ignore);
    },
  });

  await ctrl.initialize();
  ctrl.handleMouseMove(-1620, 950);
  await Promise.resolve();
  assert.deepEqual(queries, [[200, 100]]);
  assert.equal(ctrl.hovered, true);
  assert.deepEqual(ignoreCalls, [true, false]);

  // Dock hides while cursor stays stationary -> sync() must switch back to click-through & clear hover
  dockHidden = true;
  ctrl.sync();
  await Promise.resolve();
  assert.equal(ctrl.hovered, false);
  assert.deepEqual(ignoreCalls, [true, false, true]);

  // Dock becomes visible again under stationary cursor -> sync() restores interactivity
  dockHidden = false;
  ctrl.sync();
  await Promise.resolve();
  assert.equal(ctrl.hovered, true);
  assert.deepEqual(ignoreCalls, [true, false, true, false]);
});

test("failed native setIgnoreCursorEvents does not desync and retries on the next update", async () => {
  let failNext = true;
  const ignoreCalls: boolean[] = [];

  const ctrl = new LayeredHitboxController({
    getPhysicalRect: () => ({ x: 0, y: 0, width: 200, height: 100 }),
    shouldAllowMouseEvent: (el) => el === INTERACTIVE,
    elementFromPoint: () => INTERACTIVE,
    getDevicePixelRatio: () => 1,
    setIgnoreCursorEvents: (ignore) => {
      ignoreCalls.push(ignore);
      if (failNext && ignore === false) {
        failNext = false;
        return Promise.reject(new Error("transient native error"));
      }
      return Promise.resolve();
    },
  });

  await ctrl.initialize();
  ctrl.handleMouseMove(50, 50);
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(ignoreCalls, [true, false]);

  // Same interactive target should retry because the prior native call rejected
  ctrl.handleMouseMove(55, 50);
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(ignoreCalls, [true, false, false]);
});

test("touchstart preserves custom predicates and dispose clears hover and disables click-through", async () => {
  const ignoreCalls: boolean[] = [];
  const hoverEvents: boolean[] = [];

  const ctrl = new LayeredHitboxController({
    getPhysicalRect: () => ({ x: 0, y: 0, width: 200, height: 100 }),
    shouldAllowMouseEvent: (el) => el === INTERACTIVE,
    onHoverChange: (hovered) => hoverEvents.push(hovered),
    elementFromPoint: () => BODY,
    getDevicePixelRatio: () => 1,
    setIgnoreCursorEvents: (ignore) => {
      ignoreCalls.push(ignore);
    },
  });

  await ctrl.initialize();
  ctrl.handleTouchStart(INTERACTIVE);
  await Promise.resolve();
  assert.equal(ctrl.hovered, true);
  assert.deepEqual(ignoreCalls, [true, false]);

  ctrl.dispose();
  assert.equal(ctrl.hovered, false);
  assert.deepEqual(hoverEvents, [true, false]);
  assert.equal(ignoreCalls.at(-1), false);

  // Post-dispose moves are ignored
  const countAfterDispose = ignoreCalls.length;
  ctrl.handleMouseMove(10, 10);
  await Promise.resolve();
  assert.equal(ignoreCalls.length, countAfterDispose);
});
