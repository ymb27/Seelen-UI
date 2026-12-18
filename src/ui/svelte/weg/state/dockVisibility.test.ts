import assert from "node:assert/strict";
import { test } from "node:test";
import { HideMode, WegAttentionReveal, WindowAttention } from "@seelen-ui/lib/types";
import {
  computeDockAutohide,
  DockPreviewHoldTracker,
  DockShortcutRevealTracker,
  isDockRevealedByAttention,
} from "./dockVisibility.ts";

test("isDockRevealedByAttention covers full reveal policy x attention state matrix", () => {
  const none = [{ attention: WindowAttention.None }];
  const flashing = [{ attention: WindowAttention.Flashing }];
  const highlighted = [{ attention: WindowAttention.Highlighted }];

  assert.equal(isDockRevealedByAttention(WegAttentionReveal.Never, none), false);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.Never, flashing), false);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.Never, highlighted), false);

  assert.equal(isDockRevealedByAttention(WegAttentionReveal.WhileFlashing, none), false);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.WhileFlashing, flashing), true);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.WhileFlashing, highlighted), false);

  assert.equal(isDockRevealedByAttention(WegAttentionReveal.UntilActivated, none), false);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.UntilActivated, flashing), true);
  assert.equal(isDockRevealedByAttention(WegAttentionReveal.UntilActivated, highlighted), true);
});

test("computeDockAutohide keeps visible dock open on pointer hover but never wakes a hidden dock via hover", () => {
  const base = {
    hideMode: HideMode.OnOverlap,
    isTouchPrimary: false,
    isDockOverlapped: true,
    isSelfFocused: false,
    isMouseOverEdge: false,
    isPointerOverDock: true,
    isDraggingItem: false,
    focusedIsAppsMenu: false,
    isPreviewHeld: false,
    isRevealedByAttention: false,
  };

  // Visible dock with pointer over .taskbar stays open
  assert.deepEqual(computeDockAutohide({ ...base, currentlyHidden: false }), {
    hidden: false,
    flush: false,
  });

  // Hidden dock does not wake merely because pointer flag was stale; requires edge reveal
  assert.deepEqual(computeDockAutohide({ ...base, currentlyHidden: true }), {
    hidden: true,
    flush: false,
  });

  // Moving to the screen edge wakes a hidden dock
  assert.deepEqual(computeDockAutohide({ ...base, currentlyHidden: true, isMouseOverEdge: true }), {
    hidden: false,
    flush: false,
  });
});

test("computeDockAutohide honors preview hold, attention, Start Menu, drag, touch, and HideMode.Never", () => {
  const hiddenBase = {
    hideMode: HideMode.Always,
    isTouchPrimary: false,
    isDockOverlapped: true,
    isSelfFocused: false,
    isMouseOverEdge: false,
    isPointerOverDock: false,
    isDraggingItem: false,
    focusedIsAppsMenu: false,
    isPreviewHeld: false,
    isRevealedByAttention: false,
    currentlyHidden: false,
  };

  assert.deepEqual(computeDockAutohide(hiddenBase), { hidden: true, flush: false });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, isPreviewHeld: true }), {
    hidden: false,
    flush: false,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, isRevealedByAttention: true }), {
    hidden: false,
    flush: false,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, isDraggingItem: true }), {
    hidden: false,
    flush: true,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, focusedIsAppsMenu: true }), {
    hidden: false,
    flush: true,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, isRevealedByShortcut: true }), {
    hidden: false,
    flush: true,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, isTouchPrimary: true }), {
    hidden: false,
    flush: true,
  });
  assert.deepEqual(computeDockAutohide({ ...hiddenBase, hideMode: HideMode.Never }), {
    hidden: false,
    flush: true,
  });
});

test("DockPreviewHoldTracker transfers ownership across docks and ignores stale releases", () => {
  const tracker = new DockPreviewHoldTracker();
  const dockA = "weg-mon-a";
  const dockB = "weg-mon-b";

  tracker.apply({ sourceLabel: dockA, session: 1, active: true });
  assert.equal(tracker.isHeldBy(dockA), true);
  assert.equal(tracker.isHeldBy(dockB), false);

  // Re-trigger on dock B transfers ownership immediately even without a hide event from dock A
  tracker.apply({ sourceLabel: dockB, session: 1, active: true });
  assert.equal(tracker.isHeldBy(dockA), false);
  assert.equal(tracker.isHeldBy(dockB), true);

  // Late release from dock A must not clear dock B's hold
  tracker.apply({ sourceLabel: dockA, session: 1, active: false });
  assert.equal(tracker.isHeldBy(dockB), true);

  // Newer session on dock B followed by stale release from session 1 must keep dock B held
  tracker.apply({ sourceLabel: dockB, session: 2, active: true });
  tracker.apply({ sourceLabel: dockB, session: 1, active: false });
  assert.equal(tracker.isHeldBy(dockB), true);

  // Matching release clears dock B
  tracker.apply({ sourceLabel: dockB, session: 2, active: false });
  assert.equal(tracker.isHeldBy(dockB), false);

  // clearFor clears only the matching dock
  tracker.apply({ sourceLabel: dockA, session: 2, active: true });
  tracker.clearFor(dockB);
  assert.equal(tracker.isHeldBy(dockA), true);
  tracker.clearFor(dockA);
  assert.equal(tracker.isHeldBy(dockA), false);
});

test("DockShortcutRevealTracker handles focus handshake, owned menus, focus loss, and grace timeout", () => {
  const tracker = new DockShortcutRevealTracker();
  const selfWin = "dock_1";

  tracker.open("app_prev");
  assert.equal(tracker.isActive, true);

  // Stale focus snapshot of the previous window while `focus()` is in flight does not dismiss
  assert.equal(tracker.onFocusChanged({ id: "app_prev", ownerId: "0_0_0" }, selfWin), false);
  assert.equal(tracker.isActive, true);

  // Dock itself gains focus -> handshake completes
  assert.equal(tracker.onFocusChanged({ id: selfWin, ownerId: "0_0_0" }, selfWin), false);
  assert.equal(tracker.isActive, true);

  // Context menu owned by the dock keeps reveal active
  assert.equal(tracker.onFocusChanged({ id: "menu_1", ownerId: selfWin }, selfWin), false);
  assert.equal(tracker.isActive, true);

  // Clicking back into the previous window dismisses the dock reveal
  assert.equal(tracker.onFocusChanged({ id: "app_prev", ownerId: "0_0_0" }, selfWin), true);
  assert.equal(tracker.isActive, false);

  // Jumping to a brand-new window even before dock focus lands dismisses immediately
  tracker.open("app_prev");
  assert.equal(tracker.onFocusChanged({ id: "app_other", ownerId: "0_0_0" }, selfWin), true);
  assert.equal(tracker.isActive, false);

  // If focus could not be stolen within the grace period, subsequent focus changes still dismiss
  tracker.open("app_prev");
  tracker.onFocusGraceExpired();
  assert.equal(tracker.onFocusChanged({ id: "app_prev", ownerId: "0_0_0" }, selfWin), true);
  assert.equal(tracker.isActive, false);
});
