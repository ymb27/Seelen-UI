import assert from "node:assert/strict";
import { test } from "node:test";
import { HideMode, type Rect, type VirtualDesktops } from "@seelen-ui/lib/types";
import {
  isDockFocusedOnMonitor,
  isMonitorFullscreen,
  isShellBarOverlapped,
  isStartMenuFocused,
  selectMonitorActiveWindows,
  shouldRevealOnShellFocus,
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

test("Dock focus reveals the fullscreen toolbar only on its monitor until focus returns to the game", () => {
  const dock = { widgetId: "@seelen/weg", monitorId: "monitor-a", webviewWindowId: "400_1_1" };
  const focused = { id: "400_1_1", ownerId: "0_0_0" };
  const game = { id: "500_1_1", ownerId: "0_0_0" };

  assert.equal(shouldShowShellBar(true, isDockFocusedOnMonitor(focused, [dock], "monitor-a")), true);
  assert.equal(shouldShowShellBar(true, isDockFocusedOnMonitor(focused, [dock], "monitor-b")), false);
  assert.equal(shouldShowShellBar(true, isDockFocusedOnMonitor(game, [dock], "monitor-a")), false);
  assert.equal(isDockFocusedOnMonitor({ ...game, ownerId: focused.id }, [dock], "monitor-a"), true);
  assert.equal(isStartMenuFocused({ ...focused, exe: "seelen-ui.exe" }, [dock]), false);
});

test("unrelated widgets and missing Dock handles cannot reveal the toolbar", () => {
  const focused = { id: "400_1_1", ownerId: "0_0_0" };
  const preview = { widgetId: "@seelen/weg-preview", monitorId: "monitor-a", webviewWindowId: focused.id };
  assert.equal(isDockFocusedOnMonitor(focused, [preview], "monitor-a"), false);
  for (const webviewWindowId of [null, "0_0_0"]) {
    const dock = { ...preview, widgetId: "@seelen/weg", webviewWindowId };
    assert.equal(isDockFocusedOnMonitor(focused, [dock], "monitor-a"), false);
  }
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

test("shell focus can keep overlapping bars hidden without counting the desktop as a window", () => {
  assert.equal(shouldRevealOnShellFocus(HideMode.Never, false), true);
  assert.equal(shouldRevealOnShellFocus(HideMode.Always, false), true);
  assert.equal(shouldRevealOnShellFocus(HideMode.OnOverlap, true), true);
  assert.equal(shouldRevealOnShellFocus(HideMode.OnOverlap, false), false);
  const app = { id: "app", monitor: "monitor-a", isIconic: false, rect: DOCK_RECT };
  const desktop = {
    id: "desktop",
    ownerId: "0_0_0",
    class: "Progman",
    exe: "explorer.exe",
    monitor: "monitor-a",
    rect: DOCK_RECT,
  };
  for (const focused of [
    desktop,
    { ...desktop, class: "", exe: "SearchHost.exe" },
    { ...desktop, id: "100_1_1", class: "" },
    null,
  ]) {
    const input = {
      focused,
      barRect: DOCK_RECT,
      monitorId: "monitor-a",
      virtualDesktops: makeDesktops(["app"]),
      widgetStatuses: APPS_MENU_STATUS,
      interactables: [app],
    };
    assert.equal(isShellBarOverlapped(input), false);
    assert.equal(isShellBarOverlapped({ ...input, showOnShellFocus: false }), true);
    assert.equal(isShellBarOverlapped({ ...input, showOnShellFocus: false, interactables: [] }), false);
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

test("isShellBarOverlapped detects cross-monitor spanning windows and guards filtered-out tracked focus", () => {
  const negLeftDock: Rect = { left: -1920, top: 1008, right: 0, bottom: 1080 };
  const desktops: VirtualDesktops = {
    monitors: {
      "monitor-left": {
        active_workspace: "ws-l1",
        workspaces: [[
          { id: "ws-l1", name: null, icon: null, wallpaper: null, windows: ["left-small"] },
          { id: "ws-l2", name: null, icon: null, wallpaper: null, windows: ["left-inactive"] },
        ]],
      },
      "monitor-right": {
        active_workspace: "ws-r1",
        workspaces: [[
          { id: "ws-r1", name: null, icon: null, wallpaper: null, windows: ["right-spanning", "right-touching"] },
        ]],
      },
    },
    pinned: [],
    switching: false,
  };

  // Window owned by monitor-right whose left edge crosses into monitor-left's negative-coord dock
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "right-spanning",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-right",
        rect: { left: -120, top: 200, right: 1400, bottom: 1060 },
      },
      interactables: [
        {
          id: "right-spanning",
          monitor: "monitor-right",
          isIconic: false,
          rect: { left: -120, top: 200, right: 1400, bottom: 1060 },
        },
      ],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    true,
  );

  // Edge-touching only (left === 0 === negLeftDock.right) must NOT count as overlap
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "right-touching",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-right",
        rect: { left: 0, top: 200, right: 1400, bottom: 1060 },
      },
      interactables: [
        {
          id: "right-touching",
          monitor: "monitor-right",
          isIconic: false,
          rect: { left: 0, top: 200, right: 1400, bottom: 1060 },
        },
      ],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    false,
  );

  // Tracked window filtered out (inactive workspace or minimized) must NOT trigger via focused.rect
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "left-inactive",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-left",
        rect: { left: -1920, top: 0, right: 0, bottom: 1080 },
      },
      interactables: [
        {
          id: "left-inactive",
          monitor: "monitor-left",
          isIconic: false,
          rect: { left: -1920, top: 0, right: 0, bottom: 1080 },
        },
      ],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    false,
  );

  // Minimized tracked window must NOT trigger via focused.rect
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "left-small",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-left",
        rect: { left: -1920, top: 0, right: 0, bottom: 1080 },
      },
      interactables: [
        {
          id: "left-small",
          monitor: "monitor-left",
          isIconic: true,
          rect: { left: -1920, top: 0, right: 0, bottom: 1080 },
        },
      ],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    false,
  );

  // Modal owned by an inactive-workspace window must also NOT trigger overlap
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "modal-of-inactive",
        ownerId: "left-inactive",
        exe: "app.exe",
        class: "#32770",
        monitor: "monitor-left",
        rect: { left: -800, top: 800, right: -200, bottom: 1070 },
      },
      interactables: [
        {
          id: "left-inactive",
          monitor: "monitor-left",
          isIconic: false,
          rect: { left: -1920, top: 0, right: 0, bottom: 1080 },
        },
      ],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    false,
  );

  // Untracked elevated window assigned to monitor-right whose rect spans onto monitor-left
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "elevated-cross",
        ownerId: "0_0_0",
        exe: "wt.exe",
        class: "CASCADIA_HOSTING_WINDOW_CLASS",
        monitor: "monitor-right",
        rect: { left: -50, top: 100, right: 1000, bottom: 1050 },
      },
      interactables: [],
      virtualDesktops: desktops,
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    true,
  );

  // Far-monitor fullscreen does not hide monitor-left
  assert.equal(
    isMonitorFullscreen(
      undefined,
      { isFullscreened: true, monitor: "monitor-right" },
      "monitor-left",
    ),
    false,
  );

  // Active non-minimized tracked window with cached rect === null must still fall back to focused.rect
  assert.equal(
    isShellBarOverlapped({
      barRect: negLeftDock,
      monitorId: "monitor-left",
      focused: {
        id: "left-null-rect",
        ownerId: "0_0_0",
        exe: "app.exe",
        class: "App",
        monitor: "monitor-left",
        rect: { left: -900, top: 200, right: -100, bottom: 1060 },
      },
      interactables: [
        {
          id: "left-null-rect",
          monitor: "monitor-left",
          isIconic: false,
          rect: null,
        },
      ],
      virtualDesktops: {
        monitors: {
          "monitor-left": {
            active_workspace: "l-active",
            workspaces: [[{ id: "l-active", name: null, icon: null, wallpaper: null, windows: ["left-null-rect"] }]],
          },
        },
        pinned: [],
        switching: false,
      },
      widgetStatuses: APPS_MENU_STATUS,
      selfWindowId: "dock-left",
    }),
    true,
  );
});
