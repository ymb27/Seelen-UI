import { HideMode } from "@seelen-ui/lib/types";
import { untrack } from "svelte";
import { declareDocumentAsLayeredHitbox, type LayeredHitboxSyncHandle } from "libs/ui/react/utils/layered.ts";
import { isThisWebviewFocused, isTouchPrimary } from "libs/ui/svelte/utils/signals.svelte.ts";
import { mousePos, virtualDesktops } from "./getters.svelte.ts";
import { shouldAllowToolbarMouseEvent } from "./hitbox.ts";
import { settingsState } from "./settings.svelte.ts";
import { systemState } from "./system.svelte.ts";
import { windowsState } from "./windows.svelte.ts";

const isSwitchingWorkspace = $derived(virtualDesktops.value.switching);

let _hiddenByAutohide = $state(false);
let _isDraggingItem = $state(false);
let hitboxHandle: LayeredHitboxSyncHandle | null = null;

export const hiddenByAutohide = {
  get value() {
    return _hiddenByAutohide;
  },
};

export function setToolbarIsDraggingItem(isDragging: boolean): void {
  _isDraggingItem = isDragging;
}

$effect.root(() => {
  let timeout: ReturnType<typeof setTimeout> | null = null;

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

    let hidden = false;
    let flush = false;

    switch (hideMode) {
      case HideMode.Never:
        hidden = false;
        flush = true;
        break;
      case HideMode.Always:
        hidden = !isTouchPrimary.value && !isThisWebviewFocused.value && !isMouseOverEdge;
        flush = isTouchPrimary.value;
        break;
      case HideMode.OnOverlap:
        hidden = !isTouchPrimary.value &&
          windowsState.isTbOverlapped &&
          !isThisWebviewFocused.value &&
          !isMouseOverEdge;
        flush = isTouchPrimary.value;
        break;
    }

    if (_isDraggingItem || windowsState.revealedByShellFocus) {
      hidden = false;
      flush = true;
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

  $effect(() => {
    if (isTouchPrimary.value) return;

    const abortController = new AbortController();
    let cleanupHitbox: (() => void) | null = null;

    const syncAtLatestMouse = () => {
      const pos = untrack(() => mousePos.value);
      hitboxHandle?.sync([pos[0], pos[1]]);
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
        const r = settingsState.widgetRect;
        return { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top };
      },
      shouldAllowMouseEvent: (element) =>
        shouldAllowToolbarMouseEvent(element, {
          hiddenByAutohide: _hiddenByAutohide,
          isDraggingItem: _isDraggingItem,
        }),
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
    };
  });

  $effect(() => {
    // Re-evaluate layered hit-testing immediately when autohide, drag, or bounds change,
    // since GlobalMouseMove only emits when cursor coordinates move.
    void _hiddenByAutohide;
    void _isDraggingItem;
    void settingsState.widgetRect;
    const pos = untrack(() => mousePos.value);
    hitboxHandle?.sync([pos[0], pos[1]]);
  });
});
