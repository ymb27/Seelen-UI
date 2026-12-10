import type { FocusedApp, SysTrayIcon } from "@seelen-ui/lib/types";

export type FocusedWindowInfo = Pick<
  FocusedApp,
  "id" | "ownerId" | "class" | "exe" | "title" | "isMaximized" | "isFullscreened"
>;

export type TrayContextTargetInput = Pick<SysTrayIcon, "windowHandle" | "executablePath">;

interface TrayContextTarget {
  windowHandle: string | null;
  exe: string | null;
  startedAt: number;
  preClickInteractiveIds: ReadonlySet<string>;
}

export interface HideScheduler {
  schedule(callback: () => void, delayMs: number): () => void;
}

const DEFAULT_HIDE_DELAY_MS = 100;
const NATIVE_MENU_GRACE_MS = 1500;

const defaultScheduler: HideScheduler = {
  schedule(callback, delayMs) {
    const timer = globalThis.setTimeout(callback, delayMs);
    return () => globalThis.clearTimeout(timer);
  },
};

function normalizeExe(path: string | null | undefined): string | null {
  if (!path) return null;
  const trimmed = path.trim();
  return trimmed.length > 0 ? trimmed.toLowerCase() : null;
}

function processIdentitySuffix(windowId: string | null | undefined): string | null {
  if (!windowId) return null;
  const idx = windowId.indexOf("_");
  if (idx < 0 || idx === windowId.length - 1) return null;
  const suffix = windowId.slice(idx + 1);
  return suffix === "0_0" ? null : suffix;
}

function sameProcess(
  focusedId: string,
  targetHandle: string | null,
  focusedExe: string | null,
  targetExe: string | null,
): boolean {
  const focusedSuffix = processIdentitySuffix(focusedId);
  const targetSuffix = processIdentitySuffix(targetHandle);
  if (focusedSuffix && targetSuffix) {
    return focusedSuffix === targetSuffix;
  }
  const normalizedFocusedExe = normalizeExe(focusedExe);
  return normalizedFocusedExe !== null && normalizedFocusedExe === targetExe;
}

function isUntitledNonFullscreenWindow(focused: FocusedWindowInfo): boolean {
  return !focused.isMaximized && !focused.isFullscreened && focused.title.trim() === "";
}

export function isAllowedContextFocus(
  focused: FocusedWindowInfo,
  target: TrayContextTarget,
  interactiveWindowIds: ReadonlySet<string>,
  now: number,
): boolean {
  // Native Win32 popup menu window class (#32768) is never a regular app window; allow it briefly
  // even if spawned across processes without a direct Win32 owner.
  if (focused.class === "#32768" && now - target.startedAt <= NATIVE_MENU_GRACE_MS) {
    return true;
  }

  const isSameProcess = sameProcess(focused.id, target.windowHandle, focused.exe, target.exe);

  // Interactive user windows (including an app whose main window is also its tray callback
  // window) must dismiss the always-on-top tray popup. Exception: standalone frameless Electron
  // menus (Chrome_WidgetWin_1, untitled, newly shown after the click) may temporarily appear in
  // the interactive list when they omit WS_EX_TOOLWINDOW and owner.
  if (interactiveWindowIds.has(focused.id)) {
    const isFreshElectronMenu = focused.class === "Chrome_WidgetWin_1" &&
      isSameProcess &&
      isUntitledNonFullscreenWindow(focused) &&
      !target.preClickInteractiveIds.has(focused.id);
    if (!isFreshElectronMenu) {
      return false;
    }
  }

  // Hidden tray callback window itself becoming foreground (standard Win32 TrackPopupMenu).
  if (target.windowHandle && focused.id === target.windowHandle) {
    return true;
  }

  // Titled or maximized/fullscreen windows (including owned dialogs such as Preferences/Settings
  // that are excluded from UserAppWindows by `interactable.rs`) must dismiss the popup.
  if (!isUntitledNonFullscreenWindow(focused)) {
    return false;
  }

  if (target.windowHandle && focused.ownerId === target.windowHandle) {
    return true;
  }

  return isSameProcess;
}

/**
 * Focus-loss dismissal controller for the `@seelen/system-tray` popup.
 *
 * Keeps the popup open while focus temporarily moves to a tray icon's native/custom context menu
 * triggered by a right-click inside the popup, and hides it as soon as focus moves to an unrelated
 * window or an interactive/titled application window.
 */
export class TrayFocusDismiss {
  private readonly selfWindowId: string;
  private readonly onHide: () => void;
  private readonly scheduler: HideScheduler;
  private readonly hideDelayMs: number;
  private readonly now: () => number;

  private visible = false;
  private wasFocused = false;
  private contextTarget: TrayContextTarget | null = null;
  private sawExternalContextFocus = false;
  private interactiveWindowIds: Set<string> = new Set();
  private lastFocused: FocusedWindowInfo | null = null;
  private cancelScheduledHide: (() => void) | null = null;

  constructor(options: {
    selfWindowId: string;
    onHide: () => void;
    scheduler?: HideScheduler;
    hideDelayMs?: number;
    now?: () => number;
  }) {
    this.selfWindowId = options.selfWindowId;
    this.onHide = options.onHide;
    this.scheduler = options.scheduler ?? defaultScheduler;
    this.hideDelayMs = options.hideDelayMs ?? DEFAULT_HIDE_DELAY_MS;
    this.now = options.now ?? (() => Date.now());
  }

  public setVisible(visible: boolean): void {
    this.visible = visible;
    if (!visible) {
      this.wasFocused = false;
      this.contextTarget = null;
      this.sawExternalContextFocus = false;
      this.lastFocused = null;
      this.cancelHide();
    }
  }

  public setInteractiveWindowIds(ids: Iterable<string>): void {
    this.interactiveWindowIds = new Set(ids);

    // Handle event ordering races where GlobalFocusChanged arrives slightly before
    // UserAppWindowsChanged when a menu item opens or restores the app's main window.
    // Only re-evaluate when the currently focused window is actually in the interactive list,
    // so unrelated window-list churn cannot expire an already-open native #32768 menu.
    if (
      this.visible &&
      this.contextTarget &&
      this.sawExternalContextFocus &&
      this.lastFocused &&
      this.interactiveWindowIds.has(this.lastFocused.id) &&
      !isAllowedContextFocus(
        this.lastFocused,
        this.contextTarget,
        this.interactiveWindowIds,
        this.now(),
      )
    ) {
      this.contextTarget = null;
      this.sawExternalContextFocus = false;
      if (this.wasFocused) {
        this.scheduleHide();
      }
      this.wasFocused = false;
    }
  }

  public onRightClick(target: TrayContextTargetInput): void {
    if (this.visible) {
      this.wasFocused = true;
    }
    this.contextTarget = {
      windowHandle: target.windowHandle ?? null,
      exe: normalizeExe(target.executablePath),
      startedAt: this.now(),
      preClickInteractiveIds: new Set(this.interactiveWindowIds),
    };
    this.sawExternalContextFocus = false;
    this.cancelHide();
  }

  public onPrimaryAction(): void {
    if (this.visible) {
      this.wasFocused = true;
    }
    this.contextTarget = null;
    this.sawExternalContextFocus = false;
  }

  public onFocusChanged(focused: FocusedWindowInfo): void {
    this.lastFocused = focused;

    if (focused.id === this.selfWindowId || focused.ownerId === this.selfWindowId) {
      this.wasFocused = true;
      this.cancelHide();
      if (this.sawExternalContextFocus) {
        this.contextTarget = null;
        this.sawExternalContextFocus = false;
      }
      return;
    }

    if (!this.visible) {
      this.wasFocused = false;
      return;
    }

    if (
      this.contextTarget &&
      isAllowedContextFocus(focused, this.contextTarget, this.interactiveWindowIds, this.now())
    ) {
      this.sawExternalContextFocus = true;
      this.cancelHide();
      return;
    }

    this.contextTarget = null;
    this.sawExternalContextFocus = false;
    if (this.wasFocused) {
      this.scheduleHide();
    }
    this.wasFocused = false;
  }

  public dispose(): void {
    this.cancelHide();
  }

  private scheduleHide(): void {
    this.cancelHide();
    this.cancelScheduledHide = this.scheduler.schedule(() => {
      this.cancelScheduledHide = null;
      this.onHide();
    }, this.hideDelayMs);
  }

  private cancelHide(): void {
    if (this.cancelScheduledHide) {
      this.cancelScheduledHide();
      this.cancelScheduledHide = null;
    }
  }
}
