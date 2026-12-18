import {
  type FocusedApp,
  HideMode,
  type Rect,
  type UserAppWindow,
  type VirtualDesktops,
  type WidgetDebugInfo,
} from "@seelen-ui/lib/types";
import { windowsOnActiveWorkspaces } from "./workspaceFilter.ts";

const START_MENU_EXES = new Set([
  "searchhost.exe",
  "startmenuexperiencehost.exe",
  "searchapp.exe",
  "searchui.exe",
]);

const DESKTOP_CLASSES = new Set(["Progman", "WorkerW"]);
const NULL_WINDOW_ID = "0_0_0";

export function isPositiveRect(rect: Rect | null | undefined): rect is Rect {
  return Boolean(rect && rect.right > rect.left && rect.bottom > rect.top);
}

export function rectsOverlap(a: Rect | null | undefined, b: Rect | null | undefined): boolean {
  if (!isPositiveRect(a) || !isPositiveRect(b)) {
    return false;
  }
  return !(a.right <= b.left || a.left >= b.right || a.bottom <= b.top || a.top >= b.bottom);
}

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

/** The Win shortcut focuses the Dock on just one monitor, without opening Start. */
export function isDockFocusedOnMonitor(
  focused: Pick<FocusedApp, "id" | "ownerId"> | null | undefined,
  widgetStatuses: readonly Pick<WidgetDebugInfo, "widgetId" | "monitorId" | "webviewWindowId">[],
  monitorId: string | null | undefined,
): boolean {
  if (!focused || !monitorId) return false;

  return widgetStatuses.some(
    (w) =>
      w.widgetId === "@seelen/weg" &&
      w.monitorId === monitorId &&
      Boolean(w.webviewWindowId) &&
      w.webviewWindowId !== NULL_WINDOW_ID &&
      (w.webviewWindowId === focused.id || w.webviewWindowId === focused.ownerId),
  );
}

/**
 * Returns true when focus is absent or on the Windows desktop host (`Progman` / `WorkerW`) rather
 * than a user application window.
 */
export function isDesktopOrEmptyFocus(
  focused: Pick<FocusedApp, "id" | "class"> | null | undefined,
): boolean {
  if (!focused || !focused.id || focused.id === NULL_WINDOW_ID) {
    return true;
  }
  return Boolean(focused.class && DESKTOP_CLASSES.has(focused.class));
}

/**
 * Returns all non-minimized interactable windows on active workspaces across all monitors (plus
 * pinned and not-yet-assigned windows via `windowsOnActiveWorkspaces`).
 */
export function selectActiveWindows<W extends Pick<UserAppWindow, "id" | "isIconic">>(
  interactables: readonly W[],
  virtualDesktops: VirtualDesktops,
): W[] {
  return windowsOnActiveWorkspaces([...interactables], virtualDesktops).filter((w) => !w.isIconic);
}

/**
 * Returns non-minimized interactable windows on `monitorId` belonging to the monitor's active
 * workspace (plus pinned and not-yet-assigned windows via `windowsOnActiveWorkspaces`).
 */
export function selectMonitorActiveWindows<
  W extends Pick<UserAppWindow, "id" | "monitor" | "isIconic">,
>(
  interactables: readonly W[],
  virtualDesktops: VirtualDesktops,
  monitorId: string | null | undefined,
): W[] {
  if (!monitorId) {
    return [];
  }
  return selectActiveWindows(interactables, virtualDesktops).filter((w) => w.monitor === monitorId);
}

/** The shell-focus setting is only configurable in overlap mode. */
export function shouldRevealOnShellFocus(hideMode: HideMode, showOnShellFocus: boolean): boolean {
  return hideMode !== HideMode.OnOverlap || showOnShellFocus;
}

export interface ShellBarOverlapInput {
  showOnShellFocus?: boolean;
  barRect: Rect;
  monitorId: string | null | undefined;
  focused:
    | Pick<FocusedApp, "id" | "ownerId" | "exe" | "class" | "monitor" | "rect">
    | null
    | undefined;
  interactables: readonly Pick<UserAppWindow, "id" | "monitor" | "isIconic" | "rect">[];
  virtualDesktops: VirtualDesktops;
  widgetStatuses: readonly Pick<WidgetDebugInfo, "widgetId" | "webviewWindowId">[];
  selfWindowId?: string | null;
}

/**
 * Determines whether a shell bar (Dock or Toolbar) on `monitorId` is overlapped by an active window.
 *
 * - Honors the shell-focus preference for desktop and Start Menu / Search. The bar and its
 *   owned menus always keep it visible.
 * - Handles owned modal dialogs (`ownerId` tracked in `interactables`) and untracked non-shell
 *   foreground windows (e.g. elevated apps) without falsely dropping overlap.
 * - Filters tracked candidates to the active workspace on this monitor.
 */
export function isShellBarOverlapped(input: ShellBarOverlapInput): boolean {
  const {
    showOnShellFocus = true,
    barRect,
    monitorId,
    focused,
    interactables,
    virtualDesktops,
    widgetStatuses,
    selfWindowId,
  } = input;

  if (!isPositiveRect(barRect) || !monitorId) {
    return false;
  }

  const overlapsActiveWindow = () =>
    selectActiveWindows(interactables, virtualDesktops).some((w) => rectsOverlap(barRect, w.rect));
  if (!focused || isStartMenuFocused(focused, widgetStatuses)) {
    return !showOnShellFocus && overlapsActiveWindow();
  }

  if (selfWindowId && (focused.id === selfWindowId || focused.ownerId === selfWindowId)) {
    return false;
  }

  const focusedDirectTracked = interactables.some((w) => w.id === focused.id);
  const focusedOwnerId = Boolean(focused.ownerId) && focused.ownerId !== NULL_WINDOW_ID ? focused.ownerId : null;
  const focusedOwnerTracked = Boolean(
    focusedOwnerId && interactables.some((w) => w.id === focusedOwnerId),
  );
  const focusedTracked = focusedDirectTracked || focusedOwnerTracked;

  if (!focusedTracked && isDesktopOrEmptyFocus(focused)) {
    return !showOnShellFocus && overlapsActiveWindow();
  }

  // Overlap uses physical geometry across all active-workspace windows on any monitor so windows
  // assigned to a neighboring monitor whose bounds span onto `barRect` are detected.
  const activeWindows = selectActiveWindows(interactables, virtualDesktops);
  if (activeWindows.some((w) => rectsOverlap(barRect, w.rect))) {
    return true;
  }

  // Skip Seelen's own widgets so a popup on one bar doesn't look like an overlapping user window.
  const focusedIsSeelenWidget = widgetStatuses.some(
    (w) =>
      Boolean(w.webviewWindowId) &&
      (w.webviewWindowId === focused.id || w.webviewWindowId === focused.ownerId),
  );
  if (focusedIsSeelenWidget) {
    return false;
  }

  // Distinguish:
  // 1. Tracked window filtered out of `activeWindows` (minimized / inactive workspace) -> never re-add via focused.rect.
  // 2. Active tracked window whose cached `w.rect` was null/stale -> allow `focused.rect` fallback.
  // 3. Owned modal whose owner is active in `activeWindows` -> check the modal's own rect.
  // 4. Truly untracked non-shell foreground window (e.g. elevated app) -> check its physical rect across monitors.
  if (focusedDirectTracked) {
    return activeWindows.some((w) => w.id === focused.id) && rectsOverlap(barRect, focused.rect);
  }
  if (focusedOwnerTracked) {
    return activeWindows.some((w) => w.id === focusedOwnerId) && rectsOverlap(barRect, focused.rect);
  }
  return rectsOverlap(barRect, focused.rect);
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

/** A shell reveal temporarily overrides fullscreen hiding. */
export function shouldShowShellBar(isFullscreen: boolean, revealRequested: boolean): boolean {
  return !isFullscreen || revealRequested;
}
