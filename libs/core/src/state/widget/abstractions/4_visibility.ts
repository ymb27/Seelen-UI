import { getCurrentWindow } from "@tauri-apps/api/window";
import { invoke, SeelenCommand } from "../../../handlers/mod.ts";
import { Widget_3 } from "./3_autosize.ts";

/** Max time given to widgets to play their hide animation before the window is really hidden */
const HIDE_ANIMATION_MAX_MS = 200;

/** Default idle delay before closing a hidden lazy widget */
const DEFAULT_IDLE_CLOSE_DELAY_MS = 30_000;

export class Widget_4 extends Widget_3 {
  protected _destroyOnHide = false;
  protected _arbitratedIdleClose = false;
  protected _documentId: string | null = null;
  protected _closeOnHideDelayMs = DEFAULT_IDLE_CLOSE_DELAY_MS;
  private _idleCloseTimer: ReturnType<typeof setTimeout> | null = null;
  private _openingTriggerCount = 0;
  private _completedTriggers = 0;
  /**
   * Incremented on every show/hide call, so any in-flight call can detect it was superseded
   * by a newer one after each `await` and bail out.
   */
  private _visibilityToken = 0;
  protected _visible = false;

  /** Cancels any pending idle-close timer synchronously. */
  protected cancelScheduledClose(): void {
    if (this._idleCloseTimer !== null) {
      clearTimeout(this._idleCloseTimer);
      this._idleCloseTimer = null;
    }
  }

  /** Marks an async popup open sequence as in flight so idle close does not fire mid-open. */
  protected beginOpeningTrigger(): void {
    this._openingTriggerCount++;
    this.cancelScheduledClose();
  }

  protected endOpeningTrigger(): void {
    if (this._openingTriggerCount > 0) {
      this._openingTriggerCount--;
    }
  }

  /** Records completion of one handled `WidgetTriggered` event for per-generation backend ack. */
  protected markTriggerCompleted(): void {
    this._completedTriggers++;
  }

  private scheduleIdleClose(expectedToken: number): void {
    this.cancelScheduledClose();
    const delayMs = Math.max(0, this._closeOnHideDelayMs);
    this._idleCloseTimer = setTimeout(() => {
      this._idleCloseTimer = null;
      if (
        this._visible ||
        this._openingTriggerCount > 0 ||
        expectedToken !== this._visibilityToken
      ) {
        return;
      }

      if (!this._arbitratedIdleClose) {
        // Preserve legacy `window.close()` semantics (including `CloseRequested` hooks)
        // for widgets that have not opted into backend-arbitrated idle closure.
        void (async (): Promise<void> => {
          const window = getCurrentWindow();
          if (!(await window.isVisible()) && expectedToken === this._visibilityToken) {
            await window.close();
          }
        })().catch((err) => {
          console.warn("Idle close failed:", err);
        });
        return;
      }

      // Delegate close arbitration to the Rust backend with the exact document identity and
      // completed trigger count so pre-reload documents or in-flight opens are rejected.
      void invoke(SeelenCommand.RequestIdleClose, {
        completedTriggers: this._completedTriggers,
        documentId: this._documentId,
      })
        .then((closed) => {
          if (
            !closed &&
            this._destroyOnHide &&
            !this._visible &&
            this._openingTriggerCount === 0 &&
            expectedToken === this._visibilityToken
          ) {
            // Backend declined or rolled back a failed destroy; retry after another idle window
            // so a hidden widget does not remain resident forever.
            this.scheduleIdleClose(expectedToken);
          }
        })
        .catch((err) => {
          console.warn("RequestIdleClose failed:", err);
        });
    }, delayMs);
  }

  /**
   * Cached visibility, updated synchronously on `show()`/`hide()` calls (a hide in progress counts as hidden).
   * Windows shown/hidden directly via `window.show()`/`window.hide()` are not tracked.
   */
  public get visible(): boolean {
    return this._visible;
  }

  private _visibilitySubs = new Set<(visible: boolean) => void>();
  /**
   * Called synchronously when `show()`/`hide()` change the cached visibility, before the hide
   * animation plays (so the widget can follow it).
   */
  public onVisibilityChange(cb: (visible: boolean) => void): () => void {
    this._visibilitySubs.add(cb);
    return () => {
      this._visibilitySubs.delete(cb);
    };
  }

  private setVisible(visible: boolean): void {
    if (this._visible === visible) return;
    this._visible = visible;
    this._visibilitySubs.forEach((cb) => cb(visible));
  }

  public async show(): Promise<void> {
    const token = ++this._visibilityToken;
    // Start the CSS transition before the native window becomes visible.
    delete globalThis.document.documentElement.dataset.widgetHidden;
    this.setVisible(true);
    this.cancelScheduledClose();
    await this.window.show();
    // a hide() was called while showing, it already owns the attribute.
    if (token === this._visibilityToken) {
      delete globalThis.document.documentElement.dataset.widgetHidden;
    }
  }

  public async hide(): Promise<void> {
    const token = ++this._visibilityToken;
    this.cancelScheduledClose();
    globalThis.document.documentElement.dataset.widgetHidden = "";
    this.setVisible(false);

    await this.waitHideAnimations();
    if (token !== this._visibilityToken) {
      return;
    }
    await this.window.hide();
    // a show() may have been called while the window was hiding, don't schedule the close.
    if (this._destroyOnHide && token === this._visibilityToken) {
      this.scheduleIdleClose(token);
    }
  }

  /**
   * Resolves once the finite animations/transitions triggered by the visibility change end.
   * Canceled animations (e.g. a transition reversed by a new show) also resolve it.
   */
  private async waitHideAnimations(): Promise<void> {
    // `getAnimations` forces a style recalc, so it already includes the ones just triggered
    const animations = globalThis.document
      .getAnimations()
      .filter((animation) => animation.effect?.getComputedTiming().iterations !== Infinity);
    if (animations.length === 0) {
      return;
    }

    let timeout: ReturnType<typeof setTimeout>;
    await Promise.race([
      Promise.allSettled(animations.map((animation) => animation.finished)),
      new Promise((resolve) => (timeout = setTimeout(resolve, HIDE_ANIMATION_MAX_MS))),
    ]);
    clearTimeout(timeout!);
  }
}
