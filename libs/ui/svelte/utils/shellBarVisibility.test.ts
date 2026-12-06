import assert from "node:assert/strict";
import { test } from "node:test";
import type { Rect, VirtualDesktops } from "@seelen-ui/lib/types";
import {
  isMonitorFullscreen,
  isShellBarOverlapped,
  isStartMenuFocused,
  selectMonitorActiveWindows,
  shouldShowShellBar,
} from "./shellBarVisibility.ts";

const APPS_MENU_STATUS = [
  { widgetId: "@seelen/apps-menu", webviewWindowId: "100_1_1" },
  { widgetId: "@seelen/fancy-toolbar", webviewWindowId: "200_1_1" },
  { widgetId: "@seelen/calendar-popup", webviewWindowId: "300_1_1" },
];

const DOCK_RECT: Rect = { left: 0, top: 1368, right: 3440, bottom: 1440 };

function makeDesktops(
  activeWindows: string[],
  inactiveWindows: string[] = [],
  pinned: string[] = [],
): VirtualDesktops {
  return {
    monitors: {
      "monitor-a": {
        active_workspace: "ws-1",
        workspaces: [[
          { id: "ws-1", name: null, icon: null, wallpaper: null, windows: activeWindows },
          { id: "ws-2", name: null, icon: null, wallpaper: null, windows: inactiveWindows },
        ]],
      },
    },
    pinned,
    switching: false,
  };
}

test("isStartMenuFocused matches native Start Menu and Search executables case-insensitively", () => {
  assert.equal(
    isStartMenuFocused(
      {
        id: "1_1_1",
        ownerId: "0_0_0",
        exe:
          "C:\\Windows\\SystemApps\\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\\StartMenuExperienceHost.EXE",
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

test("selectMonitorActiveWindows filters out inactive workspaces and minimized windows", () => {
  const interactables = [
    { id: "win-active", monitor: "monitor-a", isIconic: false, isFullscreen: false },
    { id: "win-inactive-fs", monitor: "monitor-a", isIconic: false, isFullscreen: true },
    { id: "win-min", monitor: "monitor-a", isIconic: true, isFullscreen: false },
    { id: "win-other-mon", monitor: "monitor-b", isIconic: false, isFullscreen: true },
    { id: "win-pinned", monitor: "monitor-a", isIconic: false, isFullscreen: false },
    { id: "win-unassigned", monitor: "monitor-a", isIconic: false, isFullscreen: false },
  ];
  const desktops = makeDesktops(["win-active", "win-min"], ["win-inactive-fs"], ["win-pinned"]);
  const active = selectMonitorActiveWindows(interactables, desktops, "monitor-a");
  assert.deepEqual(active.map((w) => w.id), ["win-active", "win-pinned", "win-unassigned"]);
});

test("isShellBarOverlapped reveals on desktop, Start Menu, empty focus, or self-owned menus", () => {
  const maximized = {
    id: "app-1",
    monitor: "monitor-a",
    isIconic: false,
    rect: { left: 0, top: 34, right: 3440, bottom: 1440 },
  };
  const desktops = makeDesktops(["app-1"]);

  for (
    const focused of [
      { id: "0_0_0", ownerId: "0_0_0", exe: null, class: "", monitor: "monitor-a", rect: null },
      {
        id: "desk-1",
        ownerId: "0_0_0",
        exe: "explorer.exe",
        class: "Progman",
        monitor: "monitor-a",
        rect: maximized.rect,
      },
      {
        id: "desk-2",
        ownerId: "0_0_0",
        exe: "explorer.exe",
        class: "WorkerW",
        monitor: "monitor-a",
        rect: maximized.rect,
      },
      {
        id: "start-1",
        ownerId: "0_0_0",
        exe: "StartMenuExperienceHost.exe",
        class: "Windows.UI.Core.CoreWindow",
        monitor: "monitor-a",
        rect: maximized.rect,
      },
      { id: "menu-1", ownerId: "dock-self", exe: "seelen-ui.exe", class: "WRY", monitor: "monitor-a", rect: DOCK_RECT },
    ]
  ) {
    assert.equal(
      isShellBarOverlapped({
        barRect: DOCK_RECT,
        monitorId: "monitor-a",
        focused,
        interactables: [maximized],
        virtualDesktops: desktops,
        widgetStatuses: APPS_MENU_STATUS,
        selfWindowId: "dock-self",
      }),
      false,
    );
  }
});

test("isShellBarOverlapped stays overlapped for owned modal dialogs and untracked elevated windows", () => {
  const mainApp = {
    id: "app-1",
    monitor: "monitor-a",
    isIconic: false,
    rect: { left: 100, top: 100, right: 1200, bottom: 900 },
  };
  const maximizedApp = {
    id: "app-2",
    monitor: "monitor-a",
    isIconic: false,
    rect: { left: 0, top: 34, right: 3440, bottom: 1440 },
  };

  // Owned modal dialog extending over the dock while its owner does not
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "modal-1",
        ownerId: "app-1",
        exe: "app.exe",
        class: "#32770",
        monitor: "monitor-a",
        rect: { left: 400, top: 900, right: 1000, bottom: 1400 },
      },
      interactables: [mainApp],
      virtualDesktops: makeDesktops(["app-1"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    true,
  );

  // Owned modal dialog over a maximized app (modal itself doesn't touch dock)
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "modal-2",
        ownerId: "app-2",
        exe: "app.exe",
        class: "#32770",
        monitor: "monitor-a",
        rect: { left: 600, top: 400, right: 1100, bottom: 700 },
      },
      interactables: [maximizedApp],
      virtualDesktops: makeDesktops(["app-2"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    true,
  );

  // Untracked elevated window overlapping the dock directly
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "admin-1",
        ownerId: "0_0_0",
        exe: "wt.exe",
        class: "CASCADIA_HOSTING_WINDOW_CLASS",
        monitor: "monitor-a",
        rect: { left: 0, top: 34, right: 3440, bottom: 1440 },
      },
      interactables: [mainApp],
      virtualDesktops: makeDesktops(["app-1"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    true,
  );
});

test("isShellBarOverlapped respects active workspace, multi-monitor, and unrelated widgets", () => {
  const inactiveMax = {
    id: "ws2-max",
    monitor: "monitor-a",
    isIconic: false,
    rect: { left: 0, top: 34, right: 3440, bottom: 1440 },
  };
  const activeSmall = {
    id: "ws1-small",
    monitor: "monitor-a",
    isIconic: false,
    rect: { left: 100, top: 100, right: 900, bottom: 800 },
  };

  // Inactive workspace maximized window must not overlap active workspace dock
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "ws1-small",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-a",
        rect: activeSmall.rect,
      },
      interactables: [activeSmall, inactiveMax],
      virtualDesktops: makeDesktops(["ws1-small"], ["ws2-max"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    false,
  );

  // Unrelated toolbar popup (@seelen/calendar-popup) must not reveal an overlapped dock or overlap an empty dock
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "300_1_1",
        ownerId: "0_0_0",
        exe: "seelen-ui.exe",
        class: "WRY",
        monitor: "monitor-a",
        rect: DOCK_RECT,
      },
      interactables: [activeSmall],
      virtualDesktops: makeDesktops(["ws1-small"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    false,
  );

  // Focusing a window on monitor-b keeps monitor-a overlapped when monitor-a has an active overlapping window
  assert.equal(
    isShellBarOverlapped({
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      focused: {
        id: "other-mon-win",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-b",
        rect: { left: 3440, top: 0, right: 5360, bottom: 1080 },
      },
      interactables: [
        {
          id: "other-mon-win",
          monitor: "monitor-b",
          isIconic: false,
          rect: { left: 3440, top: 0, right: 5360, bottom: 1080 },
        },
        {
          id: "mon-a-max",
          monitor: "monitor-a",
          isIconic: false,
          rect: { left: 0, top: 34, right: 3440, bottom: 1440 },
        },
      ],
      virtualDesktops: makeDesktops(["mon-a-max"]),
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-self",
    }),
    true,
  );
});
