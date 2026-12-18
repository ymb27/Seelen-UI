import assert from "node:assert/strict";
import { test } from "node:test";
import { BadgeGlyph } from "@seelen-ui/lib/types";
import { getBadge } from "./badge.ts";

const windowWithoutBadge = { badgeValue: null, badgeIconPath: null, badgeUpdatedAt: 0 };

test("leaves the Dock badge empty when the app provides no badge or clears its count", () => {
  assert.equal(getBadge([windowWithoutBadge]), null);
  assert.equal(getBadge([{ ...windowWithoutBadge, badgeValue: 0 }]), null);
});

test("uses the app's badge once for grouped windows", () => {
  const windowWithBadge = { ...windowWithoutBadge, badgeValue: 7 };
  assert.deepEqual(getBadge([windowWithBadge, windowWithBadge]), { type: "count", count: 7 });
});

test("preserves app-provided status glyphs", () => {
  assert.deepEqual(
    getBadge([{ ...windowWithoutBadge, badgeValue: BadgeGlyph.NewMessage }]),
    { type: "icon", name: "IoMail" },
  );
});

test("shows a bell while a tray-only app blinks and clears it when the blink ends", () => {
  const idle = { isBlinking: false };
  const blinking = { isBlinking: true };
  assert.deepEqual(getBadge([], [idle, blinking]), { type: "icon", name: "IoNotifications" });
  assert.equal(getBadge([], [idle]), null);
  assert.equal(getBadge([], []), null);
});

test("a tray blink fills an empty badge without replacing the app's count or glyph", () => {
  const tray = [{ isBlinking: true }];
  assert.deepEqual(getBadge([windowWithoutBadge], tray), { type: "icon", name: "IoNotifications" });
  assert.deepEqual(getBadge([{ ...windowWithoutBadge, badgeValue: 7 }], tray), { type: "count", count: 7 });
  assert.deepEqual(
    getBadge([{ ...windowWithoutBadge, badgeValue: BadgeGlyph.NewMessage }], tray),
    { type: "icon", name: "IoMail" },
  );
});
