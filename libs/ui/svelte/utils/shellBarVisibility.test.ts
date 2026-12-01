import assert from "node:assert/strict";
import { test } from "node:test";
import {
  isMonitorFullscreen,
  isStartMenuFocused,
  shouldShowShellBar,
} from "./shellBarVisibility.ts";

const APPS_MENU_STATUS = [
  { widgetId: "@seelen/apps-menu", webviewWindowId: "100_1_1" },
  { widgetId: "@seelen/fancy-toolbar", webviewWindowId: "200_1_1" },
];

test("isStartMenuFocused matches native Start Menu and Search executables case-insensitively", () => {
  assert.equal(
    isStartMenuFocused(
      {
        id: "1_1_1",
        ownerId: "0_0_0",
        exe: "C:\\Windows\\SystemApps\\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\\StartMenuExperienceHost.EXE",
      },
      APPS_MENU_STATUS,
    ),
    true,
  );
  assert.equal(
    isStartMenuFocused(
      {
        id: "2_1_1",
        ownerId: "0_0_0",
        exe: "C:\\Windows\\SystemApps\\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\\SearchHost.exe",
      },
      APPS_MENU_STATUS,
    ),
    true,
  );
  assert.equal(
    isStartMenuFocused(
      {
        id: "3_1_1",
        ownerId: "0_0_0",
        exe: "C:\\Games\\FakeSearchHost.exe",
      },
      APPS_MENU_STATUS,
    ),
    false,
  );
});

test("isStartMenuFocused matches @seelen/apps-menu directly and via owned windows", () => {
  assert.equal(
    isStartMenuFocused(
      { id: "100_1_1", ownerId: "0_0_0", exe: "C:\\Program Files\\Seelen UI\\seelen-ui.exe" },
      APPS_MENU_STATUS,
    ),
    true,
  );
  assert.equal(
    isStartMenuFocused(
      { id: "999_1_1", ownerId: "100_1_1", exe: "C:\\Program Files\\Seelen UI\\seelen-ui.exe" },
      APPS_MENU_STATUS,
    ),
    true,
  );
  assert.equal(
    isStartMenuFocused(
      { id: "200_1_1", ownerId: "0_0_0", exe: "C:\\Program Files\\Seelen UI\\seelen-ui.exe" },
      APPS_MENU_STATUS,
    ),
    false,
  );
});

test("isMonitorFullscreen detects both interactable and non-interactable focused fullscreen games", () => {
  assert.equal(
    isMonitorFullscreen(
      { isFullscreen: true },
      { isFullscreened: false, monitor: "monitor-b" },
      "monitor-a",
    ),
    true,
  );
  assert.equal(
    isMonitorFullscreen(
      { isFullscreen: false },
      { isFullscreened: true, monitor: "monitor-a" },
      "monitor-a",
    ),
    true,
  );
  assert.equal(
    isMonitorFullscreen(
      { isFullscreen: false },
      { isFullscreened: true, monitor: "monitor-b" },
      "monitor-a",
    ),
    false,
  );
});

test("shouldShowShellBar hides on fullscreen and reveals when Start Menu is focused", () => {
  assert.equal(shouldShowShellBar(true, false), false);
  assert.equal(shouldShowShellBar(true, true), true);
  assert.equal(shouldShowShellBar(false, false), true);
  assert.equal(shouldShowShellBar(false, true), true);
});
