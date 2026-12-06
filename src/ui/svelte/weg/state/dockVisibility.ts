import { HideMode, type UserAppWindow, WegAttentionReveal, WindowAttention } from "@seelen-ui/lib/types";

export const DOCK_PREVIEW_HOLD_EVENT = "weg::preview-hold";

export interface DockPreviewHoldPayload {
  sourceLabel: string;
  session: number;
  active: boolean;
}

export interface DockAutohideInput {
  hideMode: HideMode;
  isTouchPrimary: boolean;
  isDockOverlapped: boolean;
  isSelfFocused: boolean;
  isMouseOverEdge: boolean;
  isPointerOverDock: boolean;
  isDraggingItem: boolean;
  focusedIsAppsMenu: boolean;
  isPreviewHeld: boolean;
  isRevealedByAttention: boolean;
  currentlyHidden: boolean;
}

export interface DockAutohideDecision {
  hidden: boolean;
  flush: boolean;
}

/**
 * Whether any window shown on this dock currently requests user attention according to the
 * configured `revealOnAttention` policy.
 *
 * - `Never`: never auto-reveal.
 * - `WhileFlashing`: reveal only while actively flashing.
 * - `UntilActivated`: reveal while flashing AND while highlighted until the window is activated.
 */
export function isDockRevealedByAttention(
  reveal: WegAttentionReveal,
  dockWindows: readonly Pick<UserAppWindow, "attention">[],
): boolean {
  switch (reveal) {
    case WegAttentionReveal.Never:
      return false;
    case WegAttentionReveal.WhileFlashing:
      return dockWindows.some((w) => w.attention === WindowAttention.Flashing);
    case WegAttentionReveal.UntilActivated:
      return dockWindows.some((w) => w.attention !== WindowAttention.None);
  }
}

/**
 * Pure auto-hide decision for the Dock bar.
 *
 * Note: `isPointerOverDock` only keeps an already-visible dock open so a hidden dock is never
 * woken up by stale hover coordinates; waking a hidden dock requires `isMouseOverEdge` (or drag,
 * Start Menu, attention, non-overlap, etc.).
 */
export function computeDockAutohide(input: DockAutohideInput): DockAutohideDecision {
  const {
    hideMode,
    isTouchPrimary,
    isDockOverlapped,
    isSelfFocused,
    isMouseOverEdge,
    isPointerOverDock,
    isDraggingItem,
    focusedIsAppsMenu,
    isPreviewHeld,
    isRevealedByAttention,
    currentlyHidden,
  } = input;

  const keepOpenByPointer = !currentlyHidden && isPointerOverDock;
  let hidden = false;
  let flush = false;

  switch (hideMode) {
    case HideMode.Never:
      hidden = false;
      flush = true;
      break;
    case HideMode.Always:
      hidden = !isTouchPrimary && !isSelfFocused && !isMouseOverEdge && !keepOpenByPointer;
      flush = isTouchPrimary;
      break;
    case HideMode.OnOverlap:
      hidden = !isTouchPrimary &&
        isDockOverlapped &&
        !isSelfFocused &&
        !isMouseOverEdge &&
        !keepOpenByPointer;
      flush = isTouchPrimary;
      break;
  }

  if (isDraggingItem || focusedIsAppsMenu) {
    hidden = false;
    flush = true;
  }

  if (hidden && (isPreviewHeld || isRevealedByAttention)) {
    hidden = false;
  }

  return { hidden, flush };
}

/**
 * Tracks ownership of the single-instance `@seelen/weg-preview` popup across monitors/docks.
 *
 * Re-triggering the preview from another monitor transfers ownership immediately even when the
 * popup stays continuously visible (no hide/show visibility edge). Stale releases from older
 * sessions are ignored.
 */
export class DockPreviewHoldTracker {
  private activeOwner: { sourceLabel: string; session: number } | null = null;
  private readonly latestSessionBySource = new Map<string, number>();

  apply(payload: DockPreviewHoldPayload): boolean {
    const { sourceLabel, session, active } = payload;
    if (!sourceLabel || !Number.isFinite(session)) {
      return false;
    }

    const latestForSource = this.latestSessionBySource.get(sourceLabel) ?? -Infinity;
    if (session < latestForSource) {
      return false;
    }
    this.latestSessionBySource.set(sourceLabel, session);

    if (active) {
      this.activeOwner = { sourceLabel, session };
      return true;
    }

    if (
      this.activeOwner &&
      this.activeOwner.sourceLabel === sourceLabel &&
      session >= this.activeOwner.session
    ) {
      this.activeOwner = null;
      return true;
    }

    return false;
  }

  isHeldBy(sourceLabel: string): boolean {
    return this.activeOwner?.sourceLabel === sourceLabel;
  }

  clearFor(sourceLabel: string): boolean {
    if (this.activeOwner?.sourceLabel === sourceLabel) {
      this.activeOwner = null;
      return true;
    }
    return false;
  }
}
