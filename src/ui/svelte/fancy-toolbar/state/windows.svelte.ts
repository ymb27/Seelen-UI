import { Widget } from "@seelen-ui/lib";
import { FancyToolbarSide, type UserAppWindowColors } from "@seelen-ui/lib/types";
import {
  isDockFocusedOnMonitor,
  isMonitorFullscreen,
  isShellBarOverlapped,
  isStartMenuFocused,
  selectMonitorActiveWindows,
  shouldRevealOnShellFocus,
} from "libs/ui/svelte/utils/shellBarVisibility.ts";
import { settingsState } from "./settings.svelte.ts";
import { focused, interactables, virtualDesktops, widgetStatuses, windowsColors } from "./getters.svelte.ts";

export { focused, interactables, widgetStatuses, windowsColors };

const widget = Widget.getCurrent();

const _activeMonitorWindows = $derived(
  selectMonitorActiveWindows(interactables.value, virtualDesktops.value, widget.decoded.monitorId),
);

const _topInteractableWindow = $derived(
  _activeMonitorWindows
    .toSorted((a, b) => b.lastForegroundAt - a.lastForegroundAt)[0],
);

const _revealOnShellFocus = $derived(shouldRevealOnShellFocus(settingsState.hideMode, settingsState.showOnShellFocus));
const _revealedByShellFocus = $derived(
  _revealOnShellFocus &&
    (isStartMenuFocused(focused.value, widgetStatuses.value) ||
      isDockFocusedOnMonitor(focused.value, widgetStatuses.value, widget.decoded.monitorId)),
);

const _isMonitorFullscreen = $derived(
  isMonitorFullscreen(_topInteractableWindow, focused.value, widget.decoded.monitorId),
);

const _thereIsMaximizedOnBg = $derived(
  _activeMonitorWindows.some((w) => w.isZoomed),
);

const _isTbOverlapped = $derived(
  isShellBarOverlapped({
    showOnShellFocus: _revealOnShellFocus,
    barRect: settingsState.widgetRect,
    monitorId: widget.decoded.monitorId,
    focused: focused.value,
    interactables: interactables.value,
    virtualDesktops: virtualDesktops.value,
    widgetStatuses: widgetStatuses.value,
    selfWindowId: Widget.self.windowId,
  }),
);

const _currentMonitorMaximizedColors = $derived.by((): UserAppWindowColors | null => {
  const maximized = _activeMonitorWindows
    .toSorted((a, b) => b.lastForegroundAt - a.lastForegroundAt)
    .find((w) => w.isZoomed);
  if (!maximized) return null;
  return windowsColors.value[maximized.id] ?? null;
});

class WindowsState {
  get topInteractableWindow() {
    return _topInteractableWindow;
  }

  get revealedByShellFocus() {
    return _revealedByShellFocus;
  }

  get isMonitorFullscreen() {
    return _isMonitorFullscreen;
  }

  get thereIsMaximizedOnBg() {
    return _thereIsMaximizedOnBg;
  }

  get isTbOverlapped() {
    return _isTbOverlapped;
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

    const toGradient = (stops: typeof colors.top) =>
      `linear-gradient(to right,${
        stops
          .map((c, i) => `${toRgba(c)} ${((i / (stops.length - 1)) * 100).toFixed(1)}%`)
          .join(",")
      })`;

    if (settingsState.position === FancyToolbarSide.Top) {
      root.style.setProperty("--window-gradient", toGradient(colors.top));
    } else {
      root.style.setProperty("--window-gradient", toGradient(colors.bottom));
    }
  });
});
