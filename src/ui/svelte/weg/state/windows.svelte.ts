import { SeelenEvent, subscribe, Widget } from "@seelen-ui/lib";
import { type FocusedApp, SeelenWegSide, type UserAppWindowColors } from "@seelen-ui/lib/types";
import {
  isMonitorFullscreen,
  isShellBarOverlapped,
  isStartMenuFocused,
  selectMonitorActiveWindows,
  shouldRevealOnShellFocus,
} from "libs/ui/svelte/utils/shellBarVisibility.ts";
import { settingsState } from "./settings.svelte.ts";
import { debounce } from "lodash";
import type { AppOrFileWegItem } from "../types.ts";
import { focused, interactables, selfWinId, virtualDesktops, widgetStatuses, windowsColors } from "./getters.svelte.ts";
import { AppWindowsIndex } from "./appWindowsIndex.ts";
import { selectDockWindows } from "./dockWindows.ts";

export { focused, interactables, widgetStatuses, windowsColors };

const widget = Widget.getCurrent();

let _delayedFocused = $state<FocusedApp | null>(focused.value);
const setDelayedFocused = debounce((v: FocusedApp) => {
  _delayedFocused = v;
}, 200);

subscribe(SeelenEvent.GlobalFocusChanged, (e) => {
  setDelayedFocused(e.payload);
  if (e.payload.id !== selfWinId.value) {
    setDelayedFocused.flush();
  }
});

/** windows that belong to this dock, honoring the temporal items visibility setting */
const _dockWindows = $derived(
  selectDockWindows(
    interactables.value,
    settingsState.value.temporalItemsVisibility,
    widget.decoded.monitorId,
    virtualDesktops.value,
  ),
);

const _allWindowsIndex = $derived(new AppWindowsIndex(interactables.value));
const _dockWindowsIndex = $derived(new AppWindowsIndex(_dockWindows));

const _activeMonitorWindows = $derived(
  selectMonitorActiveWindows(interactables.value, virtualDesktops.value, widget.decoded.monitorId),
);

const _topInteractableWindow = $derived(
  _activeMonitorWindows
    .toSorted((a, b) => b.lastForegroundAt - a.lastForegroundAt)[0],
);

const _isThisWebviewFocused = $derived(
  Boolean(selfWinId.value) &&
    (focused.value?.id === selfWinId.value || focused.value?.ownerId === selfWinId.value),
);

const _revealOnShellFocus = $derived(shouldRevealOnShellFocus(settingsState.hideMode, settingsState.showOnShellFocus));
const _focusedIsAppsMenu = $derived(_revealOnShellFocus && isStartMenuFocused(focused.value, widgetStatuses.value));

const _isMonitorFullscreen = $derived(
  isMonitorFullscreen(_topInteractableWindow, focused.value, widget.decoded.monitorId),
);

const _currentMonitorMaximizedColors = $derived.by((): UserAppWindowColors | null => {
  const maximized = _activeMonitorWindows
    .toSorted((a, b) => b.lastForegroundAt - a.lastForegroundAt)
    .find((w) => w.isZoomed);
  if (!maximized) return null;
  return windowsColors.value[maximized.id] ?? null;
});

const _isDockOverlapped = $derived(
  isShellBarOverlapped({
    showOnShellFocus: _revealOnShellFocus,
    barRect: settingsState.widgetRect.hitboxRect,
    monitorId: widget.decoded.monitorId,
    focused: focused.value,
    interactables: interactables.value,
    virtualDesktops: virtualDesktops.value,
    widgetStatuses: widgetStatuses.value,
    selfWindowId: selfWinId.value,
  }),
);

class WindowsState {
  get dockWindows() {
    return _dockWindows;
  }

  windowsFor(item: AppOrFileWegItem, allAppItems?: readonly AppOrFileWegItem[]) {
    return _dockWindowsIndex.get(item, allAppItems);
  }

  allWindowsFor(item: AppOrFileWegItem, allAppItems?: readonly AppOrFileWegItem[]) {
    return _allWindowsIndex.get(item, allAppItems);
  }

  get topInteractableWindow() {
    return _topInteractableWindow;
  }

  get focusedIsAppsMenu() {
    return _focusedIsAppsMenu;
  }

  get isThisWebviewFocused() {
    return _isThisWebviewFocused;
  }

  get isMonitorFullscreen() {
    return _isMonitorFullscreen;
  }

  get delayedFocused(): FocusedApp | null {
    return _delayedFocused;
  }

  get isDockOverlapped() {
    return _isDockOverlapped;
  }
}

export const windowsState = new WindowsState();

$effect.root(() => {
  $effect(() => {
    const colors = _currentMonitorMaximizedColors;
    const root = document.documentElement;

    root.dataset.thereIsMaximizedOnBg = `${!!colors}`;

    if (!colors) {
      root.style.removeProperty("--window-gradient");
      return;
    }

    const toRgba = ({ r, g, b, a }: { r: number; g: number; b: number; a: number }) =>
      `rgba(${r},${g},${b},${(a / 255).toFixed(3)})`;

    const toHGradient = (stops: typeof colors.top) =>
      `linear-gradient(to right,${
        stops
          .map((c, i) => `${toRgba(c)} ${((i / (stops.length - 1)) * 100).toFixed(1)}%`)
          .join(",")
      })`;

    const toVGradient = (stops: typeof colors.left) =>
      `linear-gradient(to bottom,${
        stops
          .map((c, i) => `${toRgba(c)} ${((i / (stops.length - 1)) * 100).toFixed(1)}%`)
          .join(",")
      })`;

    const pos = settingsState.position;
    if (pos === SeelenWegSide.Top) {
      root.style.setProperty("--window-gradient", toHGradient(colors.top));
    } else if (pos === SeelenWegSide.Bottom) {
      root.style.setProperty("--window-gradient", toHGradient(colors.bottom));
    } else if (pos === SeelenWegSide.Left) {
      root.style.setProperty("--window-gradient", toVGradient(colors.left));
    } else {
      root.style.setProperty("--window-gradient", toVGradient(colors.right));
    }
  });
});
