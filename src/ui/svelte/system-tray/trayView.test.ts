import assert from "node:assert/strict";
import { test } from "node:test";
import { getTrayViewIcons } from "./trayView.ts";

const hidden = { isVisible: true, isPromoted: false, guid: null };
const pinned = { ...hidden, isPromoted: true };

test("overflow and pinned views only show their own visible tray entries in system order", () => {
  const entries = [
    { ...hidden, id: "first" },
    { ...pinned, id: "qq" },
    { ...hidden, id: "not displayed", isVisible: false },
    { ...pinned, id: "hidden pinned", isVisible: false },
    { ...pinned, id: "volume", guid: "7820ae73-23e3-4229-82c1-e41cb67d5b9c" },
    { ...hidden, id: "network", guid: "7820ae74-23e3-4229-82c1-e41cb67d5b9c" },
    { ...hidden, id: "second" },
  ];

  assert.deepEqual(getTrayViewIcons(entries, false).map((entry) => entry.id), ["first", "second"]);
  assert.deepEqual(getTrayViewIcons(entries, true).map((entry) => entry.id), ["qq"]);
});

test("an icon moves between views when its taskbar pin state changes", () => {
  assert.deepEqual(getTrayViewIcons([hidden], false), [hidden]);
  assert.deepEqual(getTrayViewIcons([pinned], false), []);
  assert.deepEqual(getTrayViewIcons([pinned], true), [pinned]);
  assert.deepEqual(getTrayViewIcons([hidden], true), []);
});
