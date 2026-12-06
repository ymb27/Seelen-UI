import { Widget } from "@seelen-ui/lib";
import { listen } from "@tauri-apps/api/event";
import { declareDocumentAsLayeredHitbox, type LayeredHitboxSyncHandle } from "libs/ui/react/utils/layered.ts";
import { isTouchPrimary } from "libs/ui/svelte/utils";
import { untrack } from "svelte";
import {
  computeDockAutohide,
  DOCK_PREVIEW_HOLD_EVENT,
  type DockPreviewHoldPayload,
  DockPreviewHoldTracker,
  isDockRevealedByAttention,
} from "./dockVisibility.ts";
import { mousePos, virtualDesktops } from "./getters.svelte.ts";
import { settingsState } from "./settings.svelte.ts";
import { systemState } from "./system.svelte.ts";
import { windowsState } from "./windows.svelte.ts";

const selfLabel = Widget.self.window.label;
const previewHoldTracker = new DockPreviewHoldTracker();

const isSwitchingWorkspace = $derived(virtualDesktops.value.switching);

/** a window shown on this dock asks for attention and the user wants to see it */
const isRevealedByAttention = $derived(
  isDockRevealedByAttention(settingsState.value.revealOnAttention, windowsState.dockWindows),
);

let _hiddenByAutohide = $state(false);
let _isDraggingItem = $state(false);
let _isPointerOverDock = $state(false);
let _isPreviewHeld = $state(false);

listen<DockPreviewHoldPayload>(DOCK_PREVIEW_HOLD_EVENT, ({ payload }) => {
  if (previewHoldTracker.apply(payload)) {
    _isPreviewHeld = previewHoldTracker.isHeldBy(selfLabel);
  }
}).catch(console.error);

export const dockShouldBeHidden = {
  get value() {
    return _hiddenByAutohide;
  },
};

export function setDockIsDraggingItem(isDragging: boolean): void {
  _isDraggingItem = isDragging;
}

export function clearDockPreviewHold(): void {
  if (previewHoldTracker.clearFor(selfLabel)) {
    _isPreviewHeld = false;
  }
}

export const dockIsDragging = {
  get value() {
    return _isDraggingItem;
  },
};

$effect.root(() => {
  let timeout: ReturnType<typeof setTimeout> | null = null;
  let hitboxHandle: LayeredHitboxSyncHandle | null = null;

  $effect(() => {
    if (isTouchPrimary.value) {
      _isPointerOverDock = false;
      return;
    }

    const abortController = new AbortController();
    let cleanupHitbox: (() => void) | null = null;

    const syncAtLatestMouse = () => {
      const pos = untrack(() => mousePos.value);
      hitboxHandle?.sync([pos.x, pos.y]);
    };

    const rootEl = document.getElementById("root");
    const onTransitionEnd = (e: TransitionEvent) => {
      if (e.target === rootEl && e.propertyName === "transform") {
        syncAtLatestMouse();
      }
    };
    rootEl?.addEventListener("transitionend", onTransitionEnd);

    void declareDocumentAsLayeredHitbox({
      getPhysicalRect: () => {
        const r = settingsState.widgetRect.webviewRect;
        return { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top };
      },
      shouldAllowMouseEvent: (element) => !_hiddenByAutohide && Boolean(element.closest(".taskbar")),
      onHoverChange: (hovered) => {
        _isPointerOverDock = hovered;
      },
      onReady: (handle) => {
        if (abortController.signal.aborted) return;
        hitboxHandle = handle;
        syncAtLatestMouse();
      },
      signal: abortController.signal,
    }).then((unlistenFn) => {
      if (abortController.signal.aborted) {
        unlistenFn();
        return;
      }
      cleanupHitbox = unlistenFn;
    });

    return () => {
      abortController.abort();
      rootEl?.removeEventListener("transitionend", onTransitionEnd);
      hitboxHandle = null;
      cleanupHitbox?.();
      _isPointerOverDock = false;
    };
  });

  $effect(() => {
    // Re-evaluate layered hit-testing immediately when visibility or bounds change, since
    // GlobalMouseMove only emits when cursor coordinates move.
    void _hiddenByAutohide;
    void settingsState.widgetRect.webviewRect;
    const pos = untrack(() => mousePos.value);
    hitboxHandle?.sync([pos.x, pos.y]);
  });

  $effect(() => {
    if (isSwitchingWorkspace) {
      if (timeout) {
        clearTimeout(timeout);
        timeout = null;
      }
      return;
    }

    const { delayToHide, delayToShow, hideMode, position } = settingsState;
    const isMouseOverEdge = systemState.mouseAtEdge === position;

    const { hidden, flush } = computeDockAutohide({
      hideMode,
      isTouchPrimary: isTouchPrimary.value,
      isDockOverlapped: windowsState.isDockOverlapped,
      isSelfFocused: windowsState.isThisWebviewFocused,
      isMouseOverEdge,
      isPointerOverDock: _isPointerOverDock,
      isDraggingItem: _isDraggingItem,
      focusedIsAppsMenu: windowsState.focusedIsAppsMenu,
      isPreviewHeld: _isPreviewHeld,
      isRevealedByAttention,
      currentlyHidden: _hiddenByAutohide,
    });

    if (hidden === _hiddenByAutohide) {
      return;
    }

    if (hidden) {
      timeout = setTimeout(() => {
        _hiddenByAutohide = true;
      }, delayToHide);
    } else {
      if (flush) {
        _hiddenByAutohide = false;
      } else {
        timeout = setTimeout(() => {
          _hiddenByAutohide = false;
        }, delayToShow);
      }
    }

    return () => {
      if (timeout) {
        clearTimeout(timeout);
        timeout = null;
      }
    };
  });
});
