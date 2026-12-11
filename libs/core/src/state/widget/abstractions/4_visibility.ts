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
  private _idleCloseInhibitors = new Set<symbol>();
  private _inhibitSeq = 0;
  private _backendDocumentRegistered = false;
  private _confirmedInhibitSeq = 0;
  private _confirmedInhibited = false;
  private _inhibitSyncChain: Promise<boolean> = Promise.resolve(true);
  private _isHiding = false;
  private _openingTriggerCount = 0;
  private _completedTriggers = 0;
  /**
   * Incremented on every show/hide call, so any in-flight call can detect it was superseded
   * by a newer one after each `await` and bail out.
   */
  private _visibilityToken = 0;
  protected _visible = false;

  protected get visibilityToken(): number {
    return this._visibilityToken;
  }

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

  private syncBackendInhibited(inhibited: boolean): Promise<boolean> {
    const seq = ++this._inhibitSeq;
    if (!this._arbitratedIdleClose || !this._documentId) {
      return Promise.resolve(true);
    }
    const documentId = this._documentId;
    const run = async (): Promise<boolean> => {
      try {
        const ok = await invoke(SeelenCommand.SetIdleCloseInhibited, {
          documentId,
          inhibited,
          seq,
        });
        if (ok && this._backendDocumentRegistered) {
          this._confirmedInhibitSeq = seq;
          this._confirmedInhibited = inhibited;
        }
        return ok;
      } catch (err) {
        console.warn("SetIdleCloseInhibited failed:", err);
        return false;
      }
    };
    const next = this._inhibitSyncChain.then(run, run);
    this._inhibitSyncChain = next;
    return next;
  }

  /**
   * Called immediately after `MarkWidgetReadyWithDocument` binds `this._documentId` on the backend
   * (where backend resets `inhibit_seq = 0`, `idle_close_inhibited = false`). Reconciles any
   * inhibitor leases acquired or released prior to `ready()` so backend seq stays in sync.
   */
  protected onArbitratedDocumentRegistered(): void {
    this._backendDocumentRegistered = true;
    this._confirmedInhibitSeq = 0;
    this._confirmedInhibited = false;
    if (this._idleCloseInhibitors.size > 0) {
      void this.syncBackendInhibited(true);
    } else if (this._inhibitSeq > 0) {
      void this.syncBackendInhibited(false);
    }
  }

  private releaseLease(lease: symbol): void {
    if (!this._idleCloseInhibitors.delete(lease)) {
      return;
    }
    if (this._idleCloseInhibitors.size > 0) {
      return;
    }
    void this.syncBackendInhibited(false).finally(() => {
      if (
        this._idleCloseInhibitors.size === 0 &&
        this._destroyOnHide &&
        !this._visible &&
        !this._isHiding &&
        this._openingTriggerCount === 0
      ) {
        this.scheduleIdleClose(this._visibilityToken);
      }
    });
  }

  /**
   * Synchronously acquires a reference-counted idle-close inhibitor lease (ideal for reactive
   * UI state such as drafts or active scanning). Notifies the Rust backend arbiter immediately
   * so any unsubmitted `Scheduled` idle close is cancelled atomically.
   */
  public inhibitIdleClose(): () => void {
    const lease = Symbol("idle-close-inhibitor");
    const wasEmpty = this._idleCloseInhibitors.size === 0;
    this._idleCloseInhibitors.add(lease);
    this.cancelScheduledClose();
    if (wasEmpty || !this._confirmedInhibited) {
      void this.syncBackendInhibited(true);
    }
    let released = false;
    return () => {
      if (released) {
        return;
      }
      released = true;
      this.releaseLease(lease);
    };
  }

  /**
   * Acquires a backend-confirmed idle-close inhibitor lease before starting a multi-step or
   * irreversible async operation. Shares a single atomic arbitration point with Rust's
   * `decide_idle_close` / `commit_close_destroy`:
   * - Returns an idempotent `release()` callback when protection is confirmed by Rust (cancelling
   *   any unsubmitted `Scheduled` close atomically).
   * - Returns `null` if the window has ALREADY committed native destruction (`DestroySubmitted`),
   *   so callers never run half a mutation on a dying webview.
   */
  public async acquireIdleCloseLease(): Promise<(() => void) | null> {
    const lease = Symbol("idle-close-confirmed-lease");
    this._idleCloseInhibitors.add(lease);
    this.cancelScheduledClose();
    const granted = await this.syncBackendInhibited(true);
    if (!granted) {
      this.releaseLease(lease);
      return null;
    }
    let released = false;
    return () => {
      if (released) {
        return;
      }
      released = true;
      this.releaseLease(lease);
    };
  }

  /** Arms idle-close TTL after `ready()` when a lazy widget loads/reloads while hidden. */
  protected scheduleIdleCloseIfHidden(): void {
    if (!this._destroyOnHide || this._visible || this._isHiding || this._openingTriggerCount > 0) {
      return;
    }
    if (this._idleCloseInhibitors.size > 0) {
      void this.syncBackendInhibited(true);
      return;
    }
    this.scheduleIdleClose(this._visibilityToken);
  }

  private scheduleIdleClose(expectedToken: number): void {
    this.cancelScheduledClose();
    if (this._idleCloseInhibitors.size > 0) {
      return;
    }
    const delayMs = Math.max(0, this._closeOnHideDelayMs);
    this._idleCloseTimer = setTimeout(() => {
      this._idleCloseTimer = null;
      if (
        this._visible ||
        this._isHiding ||
        this._openingTriggerCount > 0 ||
        this._idleCloseInhibitors.size > 0 ||
        expectedToken !== this._visibilityToken
      ) {
        return;
      }

      if (!this._arbitratedIdleClose) {
        // Preserve legacy `window.close()` semantics (including `CloseRequested` hooks)
        // for widgets that have not opted into backend-arbitrated idle closure.
        void (async (): Promise<void> => {
          const window = getCurrentWindow();
          if (
            !(await window.isVisible()) &&
            expectedToken === this._visibilityToken &&
            this._idleCloseInhibitors.size === 0
          ) {
            await window.close();
          }
        })().catch((err) => {
          console.warn("Idle close failed:", err);
        });
        return;
      }

      // Delegate close arbitration to the Rust backend with the exact document identity,
      // completed trigger count, and inhibitor seq so in-flight opens or leases are never raced.
      void (async (): Promise<void> => {
        await this._inhibitSyncChain;
        if (
          !this._destroyOnHide ||
          this._visible ||
          this._isHiding ||
          this._openingTriggerCount > 0 ||
          this._idleCloseInhibitors.size > 0 ||
          expectedToken !== this._visibilityToken
        ) {
          return;
        }

        // Reconcile any unconfirmed release (e.g. lost IPC or pre-Ready lease) before asking
        // the backend arbiter to close, so seq drift never causes permanent rejection.
        if (this._confirmedInhibited || this._confirmedInhibitSeq !== this._inhibitSeq) {
          const synced = await this.syncBackendInhibited(false);
          if (
            !this._destroyOnHide ||
            this._visible ||
            this._isHiding ||
            this._openingTriggerCount > 0 ||
            this._idleCloseInhibitors.size > 0 ||
            expectedToken !== this._visibilityToken
          ) {
            return;
          }
          if (!synced) {
            this.scheduleIdleClose(expectedToken);
            return;
          }
        }

        const closed = await invoke(SeelenCommand.RequestIdleClose, {
          completedTriggers: this._completedTriggers,
          documentId: this._documentId,
          inhibitSeq: this._inhibitSeq,
        });
        if (
          !closed &&
          this._destroyOnHide &&
          !this._visible &&
          !this._isHiding &&
          this._openingTriggerCount === 0 &&
          this._idleCloseInhibitors.size === 0 &&
          expectedToken === this._visibilityToken
        ) {
          // Backend declined or rolled back a failed destroy; invalidate cached sync state so
          // the next retry explicitly reconciles uninhibited state before retrying close.
          this._confirmedInhibitSeq = -1;
          this.scheduleIdleClose(expectedToken);
        }
      })().catch((err) => {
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
    this._isHiding = false;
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
    this._isHiding = true;
    this.cancelScheduledClose();
    globalThis.document.documentElement.dataset.widgetHidden = "";
    this.setVisible(false);

    try {
      await this.waitHideAnimations();
      if (token !== this._visibilityToken) {
        return;
      }
      await this.window.hide();
    } finally {
      if (token === this._visibilityToken) {
        this._isHiding = false;
      }
    }
    // a show() may have been called while the window was hiding, don't schedule the close.
    if (
      this._destroyOnHide &&
      token === this._visibilityToken &&
      this._idleCloseInhibitors.size === 0
    ) {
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
