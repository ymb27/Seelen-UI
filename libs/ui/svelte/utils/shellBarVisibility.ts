import type { FocusedApp, UserAppWindow, WidgetDebugInfo } from "@seelen-ui/lib/types";

const START_MENU_EXES = new Set([
  "searchhost.exe",
  "startmenuexperiencehost.exe",
  "searchapp.exe",
  "searchui.exe",
]);

/**
 * Returns true when either the native Windows Start Menu / Search or Seelen's `@seelen/apps-menu`
 * (or one of its owned windows) currently has focus.
 */
export function isStartMenuFocused(
  focused: Pick<FocusedApp, "exe" | "id" | "ownerId"> | null | undefined,
  widgetStatuses: readonly Pick<WidgetDebugInfo, "widgetId" | "webviewWindowId">[],
): boolean {
  if (!focused) {
    return false;
  }

  const exeName = focused.exe?.split(/[\\/]/).pop()?.toLowerCase();
  if (exeName && START_MENU_EXES.has(exeName)) {
    return true;
  }

  return widgetStatuses.some(
    (w) =>
      w.widgetId === "@seelen/apps-menu" &&
      Boolean(w.webviewWindowId) &&
      (w.webviewWindowId === focused.id || w.webviewWindowId === focused.ownerId),
  );
}

/**
 * Returns true when the given monitor is currently covered by a fullscreen window, either tracked
 * in interactable windows or directly focused (handles elevated / anti-cheat fullscreen games
 * filtered out of interactables).
 */
export function isMonitorFullscreen(
  topInteractableWindow: Pick<UserAppWindow, "isFullscreen"> | null | undefined,
  focused: Pick<FocusedApp, "isFullscreened" | "monitor"> | null | undefined,
  monitorId: string | null | undefined,
): boolean {
  if (topInteractableWindow?.isFullscreen) {
    return true;
  }
  return Boolean(monitorId && focused?.isFullscreened && focused.monitor === monitorId);
}

/**
 * Shell bars (toolbar, dock) hide while a fullscreen app occupies the monitor, unless the Start
 * Menu is currently focused (e.g. after pressing the Win key).
 */
export function shouldShowShellBar(isFullscreen: boolean, startMenuFocused: boolean): boolean {
  return !isFullscreen || startMenuFocused;
}
