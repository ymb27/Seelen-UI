export interface BluetoothIdleState {
  activeOperationCount: number;
  pendingPairingCount: number;
  isScanning: boolean;
  scanInFlight: boolean;
}

/**
 * Returns true while Bluetooth has any in-flight device operation or pending pairing confirmation
 * that must survive focus loss and block idle TTL destruction.
 */
export function hasActiveBluetoothOperation(
  state: Pick<BluetoothIdleState, "activeOperationCount" | "pendingPairingCount">,
): boolean {
  return state.activeOperationCount > 0 || state.pendingPairingCount > 0;
}

/**
 * Returns true whenever `@seelen/bluetooth-popup` must hold an `inhibitIdleClose()` lease:
 * - Any pairing confirmation (`DevicePairingNeededAction`) or cancel/confirm IPC is pending
 * - Any connect/disconnect/pair/unpair operation is loading
 * - Bluetooth discovery scanning is active or still stopping
 */
export function shouldInhibitBluetoothIdleClose(state: BluetoothIdleState): boolean {
  return hasActiveBluetoothOperation(state) || state.isScanning || state.scanInFlight;
}

export interface BluetoothOperationSnapshot<Op extends string = string> {
  loadingCounts: Record<string, number>;
  loadingOps: Record<string, Op>;
  activeOperationCount: number;
  pendingPairingCount: number;
}

/**
 * Pure per-device concurrency coordinator for Bluetooth operations and pairing confirmations:
 * - Tracks per-device operation counts independently so Device B finishing NEVER clears Device A's
 *   loading indicator or idle-close protection.
 * - Tags each pairing confirmation/cancellation with a monotonic token so an older cancel's
 *   `finally` block can NEVER wipe out a newer pairing request's pending flag on the same device.
 * - Serializes pairing IPCs per device so cancel-then-immediate-re-pair runs strictly in order.
 */
export class BluetoothOperationTracker<Op extends string = string> {
  private nextOpToken = 0;
  private nextPairingToken = 0;
  private activeOps = new Map<number, { deviceId: string; op: Op }>();
  private activePairings = new Map<number, string>();
  private devicePairingChains = new Map<string, Promise<void>>();
  private readonly onChange: (snapshot: BluetoothOperationSnapshot<Op>) => void;

  constructor(onChange: (snapshot: BluetoothOperationSnapshot<Op>) => void) {
    this.onChange = onChange;
  }

  public beginOperation(deviceId: string, op: Op): () => void {
    const token = ++this.nextOpToken;
    this.activeOps.set(token, { deviceId, op });
    this.emit();
    let ended = false;
    return () => {
      if (ended) return;
      ended = true;
      this.activeOps.delete(token);
      this.emit();
    };
  }

  public isDeviceLoading(deviceId: string): boolean {
    for (const entry of this.activeOps.values()) {
      if (entry.deviceId === deviceId) {
        return true;
      }
    }
    return false;
  }

  public beginPairingToken(deviceId: string): number {
    const token = ++this.nextPairingToken;
    this.activePairings.set(token, deviceId);
    this.emit();
    return token;
  }

  public endPairingToken(token: number | null): void {
    if (token === null) return;
    if (this.activePairings.delete(token)) {
      this.emit();
    }
  }

  public enqueueDevicePairing<T>(deviceId: string, fn: () => Promise<T>): Promise<T> {
    const prev = this.devicePairingChains.get(deviceId) ?? Promise.resolve();
    const run = prev.then(fn, fn);
    const tail = run.then(
      () => undefined,
      () => undefined,
    );
    this.devicePairingChains.set(deviceId, tail);
    void tail.finally(() => {
      if (this.devicePairingChains.get(deviceId) === tail) {
        this.devicePairingChains.delete(deviceId);
      }
    });
    return run;
  }

  public snapshot(): BluetoothOperationSnapshot<Op> {
    const loadingCounts: Record<string, number> = {};
    const loadingOps: Record<string, Op> = {};
    for (const { deviceId, op } of this.activeOps.values()) {
      loadingCounts[deviceId] = (loadingCounts[deviceId] ?? 0) + 1;
      loadingOps[deviceId] = op;
    }
    return {
      loadingCounts,
      loadingOps,
      activeOperationCount: this.activeOps.size,
      pendingPairingCount: this.activePairings.size,
    };
  }

  private emit(): void {
    this.onChange(this.snapshot());
  }
}

export interface BluetoothScanHooks {
  startScan: () => Promise<void>;
  stopScan: () => Promise<void>;
  onStateChange: (state: { isScanning: boolean; scanInFlight: boolean }) => void;
  onError?: (action: "start" | "stop", error: unknown) => void;
}

/**
 * Serializes `StartBluetoothScanning` / `StopBluetoothScanning` calls so an out-of-order
 * `startScan` resolving AFTER blur/hide immediately stops scanning instead of leaking an
 * active background scan and permanently blocking idle-close.
 */
export class BluetoothScanController {
  private desired = false;
  private isScanning = false;
  private inFlight = false;
  private chain: Promise<void> = Promise.resolve();
  private readonly hooks: BluetoothScanHooks;

  constructor(hooks: BluetoothScanHooks) {
    this.hooks = hooks;
  }

  public sync(desired: boolean): Promise<void> {
    this.desired = desired;
    this.chain = this.chain.then(() => this.reconcile());
    return this.chain;
  }

  private emit(): void {
    this.hooks.onStateChange({
      isScanning: this.isScanning,
      scanInFlight: this.inFlight,
    });
  }

  private async reconcile(): Promise<void> {
    if (this.desired && !this.isScanning) {
      this.inFlight = true;
      this.emit();
      try {
        await this.hooks.startScan();
        if (this.desired) {
          this.isScanning = true;
        } else {
          // Focus/visibility was lost while `startScan` was awaiting; stop immediately so
          // discovery never stays running in the background or blocks idle-close.
          try {
            await this.hooks.stopScan();
          } catch (stopErr) {
            this.hooks.onError?.("stop", stopErr);
          }
          this.isScanning = false;
        }
      } catch (startErr) {
        this.isScanning = false;
        this.hooks.onError?.("start", startErr);
      } finally {
        this.inFlight = false;
        this.emit();
      }
      return;
    }

    if (!this.desired && this.isScanning) {
      this.inFlight = true;
      this.emit();
      try {
        await this.hooks.stopScan();
      } catch (stopErr) {
        this.hooks.onError?.("stop", stopErr);
      } finally {
        this.isScanning = false;
        this.inFlight = false;
        this.emit();
      }
    }
  }
}

export interface BluetoothPairingAnswerPayload {
  accept: boolean;
  pin: string | null;
  username: string | null;
  password: string | null;
  address: string | null;
}

export interface BluetoothPairingActionLike {
  needs: string;
}

export interface BluetoothDeviceActionDeps<
  Op extends string,
  Action extends BluetoothPairingActionLike,
> {
  tracker: BluetoothOperationTracker<Op>;
  pairingOp: Op;
  acquireIdleCloseLease: () => Promise<(() => void) | null>;
  inhibitIdleClose: () => () => void;
  requestPair: (deviceId: string) => Promise<Action>;
  confirmPairing: (deviceId: string, answer: BluetoothPairingAnswerPayload) => Promise<void>;
  getPairingAction: () => Action | null;
  getActivePairingToken: () => number | null;
  setPairingState: (action: Action | null, token: number | null) => void;
  clearInputs: () => void;
  isInactive: () => boolean;
  onError: (error: unknown) => void;
  onCancelError?: (error: unknown) => void;
}

/**
 * Coordinates per-device Bluetooth actions so loading locks and user intent (Pair vs Confirm)
 * are captured synchronously BEFORE the first `await` (`acquireIdleCloseLease()`).
 */
export class BluetoothDeviceActionController<
  Op extends string,
  Action extends BluetoothPairingActionLike,
> {
  private readonly deps: BluetoothDeviceActionDeps<Op, Action>;

  constructor(deps: BluetoothDeviceActionDeps<Op, Action>) {
    this.deps = deps;
  }

  public async runOperation(
    deviceId: string,
    operation: Op,
    fn: () => Promise<void>,
  ): Promise<void> {
    if (this.deps.tracker.isDeviceLoading(deviceId)) {
      return;
    }
    const endOp = this.deps.tracker.beginOperation(deviceId, operation);
    this.deps.onError(null);
    let releaseLease: (() => void) | null = null;
    try {
      releaseLease = await this.deps.acquireIdleCloseLease();
      if (!releaseLease) {
        return;
      }
      await fn();
    } catch (err) {
      this.deps.onError(err);
    } finally {
      endOp();
      releaseLease?.();
    }
  }

  public async triggerPair(params: {
    deviceId: string;
    pin: string | null;
    username: string | null;
    password: string | null;
  }): Promise<void> {
    const { deviceId, pin, username, password } = params;
    if (this.deps.tracker.isDeviceLoading(deviceId)) {
      return;
    }
    // Snapshot user intent and expected pairing token synchronously BEFORE any await.
    const isConfirm = this.deps.getPairingAction() !== null;
    const expectedToken = this.deps.getActivePairingToken();
    this.deps.clearInputs();

    await this.runOperation(deviceId, this.deps.pairingOp, async () => {
      await this.deps.tracker.enqueueDevicePairing(deviceId, async () => {
        if (isConfirm) {
          if (
            this.deps.getPairingAction() === null ||
            this.deps.getActivePairingToken() !== expectedToken
          ) {
            return;
          }
          try {
            await this.deps.confirmPairing(deviceId, {
              accept: true,
              pin,
              username,
              password,
              address: null,
            });
          } finally {
            if (this.deps.getActivePairingToken() === expectedToken) {
              this.deps.setPairingState(null, null);
            }
            this.deps.tracker.endPairingToken(expectedToken);
          }
          return;
        }

        if (this.deps.isInactive() || this.deps.getPairingAction() !== null) {
          return;
        }

        const action = await this.deps.requestPair(deviceId);
        if (this.deps.isInactive()) {
          // Device was deselected or unmounted while awaiting WinRT pairing prompt: cancel
          // immediately so the backend deferral never leaks.
          await this.deps
            .confirmPairing(deviceId, {
              accept: false,
              pin: null,
              username: null,
              password: null,
              address: null,
            })
            .catch((err) => {
              this.deps.onCancelError?.(err);
            });
          return;
        }
        if (action.needs === "None") {
          return;
        }
        const token = this.deps.tracker.beginPairingToken(deviceId);
        this.deps.setPairingState(action, token);
      });
    });
  }

  public async cancelPair(deviceId: string): Promise<void> {
    const hadPairing = this.deps.getPairingAction() !== null;
    const tokenToClear = this.deps.getActivePairingToken();
    this.deps.setPairingState(null, null);
    this.deps.clearInputs();

    if (!hadPairing) {
      this.deps.tracker.endPairingToken(tokenToClear);
      return;
    }

    const cancelToken = tokenToClear ?? this.deps.tracker.beginPairingToken(deviceId);
    const releaseLease = this.deps.inhibitIdleClose();
    try {
      await this.deps.tracker.enqueueDevicePairing(deviceId, async () => {
        try {
          await this.deps.confirmPairing(deviceId, {
            accept: false,
            pin: null,
            username: null,
            password: null,
            address: null,
          });
        } catch (err) {
          this.deps.onCancelError?.(err);
        } finally {
          this.deps.tracker.endPairingToken(cancelToken);
        }
      });
    } finally {
      releaseLease();
    }
  }
}
