import { SeelenEvent } from "@seelen-ui/lib";
import { window as TauriWindow } from "@seelen-ui/lib/tauri";

export interface LayeredHitboxRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface LayeredHitboxControllerOptions {
  getPhysicalRect: () => LayeredHitboxRect;
  shouldAllowMouseEvent?: (element: Element) => boolean;
  onHoverChange?: (hovered: boolean) => void;
  elementFromPoint: (x: number, y: number) => Element | null;
  getDevicePixelRatio: () => number;
  setIgnoreCursorEvents: (ignore: boolean) => Promise<void> | void;
}

export interface LayeredHitboxSyncHandle {
  sync: (pos?: readonly [number, number] | null) => void;
}

export interface LayeredHitboxOptions {
  getPhysicalRect: () => LayeredHitboxRect;
  shouldAllowMouseEvent?: (element: Element) => boolean;
  onHoverChange?: (hovered: boolean) => void;
  onReady?: (handle: LayeredHitboxSyncHandle) => void;
  signal?: AbortSignal;
}

export function isPointInsidePhysicalRect(
  x: number,
  y: number,
  rect: LayeredHitboxRect,
): boolean {
  return rect.width > 0 &&
    rect.height > 0 &&
    x >= rect.x &&
    x < rect.x + rect.width &&
    y >= rect.y &&
    y < rect.y + rect.height;
}

export class LayeredHitboxController {
  private readonly getPhysicalRect: () => LayeredHitboxRect;
  private readonly shouldAllowMouseEvent: (element: Element) => boolean;
  private readonly onHoverChange?: (hovered: boolean) => void;
  private readonly elementFromPoint: (x: number, y: number) => Element | null;
  private readonly getDevicePixelRatio: () => number;
  private readonly setIgnoreCursorEvents: (ignore: boolean) => Promise<void> | void;

  private appliedIgnore: boolean | null = null;
  private desiredIgnore = true;
  private inFlight = false;
  private isInteractiveHovered = false;
  private lastMousePos: readonly [number, number] | null = null;
  private disposed = false;

  constructor(options: LayeredHitboxControllerOptions) {
    this.getPhysicalRect = options.getPhysicalRect;
    this.shouldAllowMouseEvent = options.shouldAllowMouseEvent ?? ((element) => element !== document.body);
    this.onHoverChange = options.onHoverChange;
    this.elementFromPoint = options.elementFromPoint;
    this.getDevicePixelRatio = options.getDevicePixelRatio;
    this.setIgnoreCursorEvents = options.setIgnoreCursorEvents;
  }

  get hovered(): boolean {
    return this.isInteractiveHovered;
  }

  get isIgnoringCursorEvents(): boolean {
    return this.desiredIgnore;
  }

  async initialize(): Promise<void> {
    if (this.disposed) return;
    await this.applyIgnoreState(true);
  }

  handleMouseMove(mouseX: number, mouseY: number): void {
    if (this.disposed) return;
    this.lastMousePos = [mouseX, mouseY];
    this.evaluateAt(mouseX, mouseY);
  }

  sync(pos?: readonly [number, number] | null): void {
    if (this.disposed) return;
    if (pos) {
      this.lastMousePos = pos;
    }
    if (!this.lastMousePos) {
      this.updateInteractiveState(false);
      return;
    }
    this.evaluateAt(this.lastMousePos[0], this.lastMousePos[1]);
  }

  handleTouchStart(target: Element | null): void {
    if (this.disposed) return;
    const shouldAllow = target != null && this.shouldAllowMouseEvent(target);
    this.updateInteractiveState(shouldAllow);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.setHovered(false);
    this.desiredIgnore = false;
    this.appliedIgnore = null;
    try {
      const result = this.setIgnoreCursorEvents(false);
      if (result && typeof (result as Promise<void>).catch === "function") {
        (result as Promise<void>).catch(() => {});
      }
    } catch {
      // ignore disposal errors when window is already closing
    }
  }

  private evaluateAt(mouseX: number, mouseY: number): void {
    const rect = this.getPhysicalRect();
    if (!isPointInsidePhysicalRect(mouseX, mouseY, rect)) {
      this.updateInteractiveState(false);
      return;
    }

    const rawDpr = this.getDevicePixelRatio();
    const dpr = Number.isFinite(rawDpr) && rawDpr > 0 ? rawDpr : 1;
    const adjustedX = (mouseX - rect.x) / dpr;
    const adjustedY = (mouseY - rect.y) / dpr;

    const elementAtPoint = this.elementFromPoint(adjustedX, adjustedY);
    const shouldAllow = elementAtPoint != null && this.shouldAllowMouseEvent(elementAtPoint);
    this.updateInteractiveState(shouldAllow);
  }

  private updateInteractiveState(shouldAllow: boolean): void {
    this.setHovered(shouldAllow);
    void this.applyIgnoreState(!shouldAllow);
  }

  private setHovered(next: boolean): void {
    if (this.isInteractiveHovered !== next) {
      this.isInteractiveHovered = next;
      this.onHoverChange?.(next);
    }
  }

  private async applyIgnoreState(ignore: boolean): Promise<void> {
    this.desiredIgnore = ignore;
    if (this.inFlight || this.appliedIgnore === ignore) {
      return;
    }

    this.inFlight = true;
    try {
      while (!this.disposed && this.appliedIgnore !== this.desiredIgnore) {
        const target = this.desiredIgnore;
        try {
          await this.setIgnoreCursorEvents(target);
          if (!this.disposed) {
            this.appliedIgnore = target;
          }
        } catch {
          // Keep appliedIgnore unknown so the next move/sync retries native synchronization.
          this.appliedIgnore = null;
          break;
        }
      }
    } finally {
      this.inFlight = false;
    }
  }
}

export async function declareDocumentAsLayeredHitbox(
  options: LayeredHitboxOptions,
): Promise<() => void> {
  const {
    getPhysicalRect,
    shouldAllowMouseEvent = (element) => element !== document.body,
    onHoverChange,
    onReady,
    signal,
  } = options;
  const window = TauriWindow.getCurrentWindow();

  const controller = new LayeredHitboxController({
    getPhysicalRect,
    shouldAllowMouseEvent,
    onHoverChange,
    elementFromPoint: (x, y) => document.elementFromPoint(x, y),
    getDevicePixelRatio: () => globalThis.devicePixelRatio || 1,
    setIgnoreCursorEvents: (ignore) => window.setIgnoreCursorEvents(ignore),
  });

  if (signal?.aborted) {
    return () => {};
  }

  let unlistenMouseMove: (() => void) | null = null;
  let cleanedUp = false;

  const onTouchStart = (e: TouchEvent) => {
    controller.handleTouchStart(e.target instanceof Element ? e.target : null);
  };

  const cleanup = () => {
    if (cleanedUp) return;
    cleanedUp = true;
    signal?.removeEventListener("abort", cleanup);
    unlistenMouseMove?.();
    unlistenMouseMove = null;
    globalThis.removeEventListener("touchstart", onTouchStart);
    controller.dispose();
  };

  signal?.addEventListener("abort", cleanup, { once: true });

  await controller.initialize();
  if (cleanedUp || signal?.aborted) {
    cleanup();
    return () => {};
  }

  const unlisten = await window.listen<[x: number, y: number]>(SeelenEvent.GlobalMouseMove, (event) => {
    const [mouseX, mouseY] = event.payload;
    controller.handleMouseMove(mouseX, mouseY);
  });

  if (cleanedUp || signal?.aborted) {
    unlisten();
    cleanup();
    return () => {};
  }

  unlistenMouseMove = unlisten;
  globalThis.addEventListener("touchstart", onTouchStart);
  onReady?.({
    sync: (pos) => controller.sync(pos),
  });

  return cleanup;
}
