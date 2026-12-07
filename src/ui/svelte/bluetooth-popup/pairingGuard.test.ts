import { deepStrictEqual as assertEquals } from "node:assert/strict";
import { test } from "node:test";
import {
  BluetoothDeviceActionController,
  BluetoothOperationTracker,
  BluetoothScanController,
  hasActiveBluetoothOperation,
  shouldInhibitBluetoothIdleClose,
} from "./pairingGuard.ts";

test("bluetooth idle-close guard inhibits during pairing confirmation, loading, or active scanning", () => {
  assertEquals(
    shouldInhibitBluetoothIdleClose({
      activeOperationCount: 0,
      pendingPairingCount: 0,
      isScanning: false,
      scanInFlight: false,
    }),
    false,
  );
  assertEquals(
    shouldInhibitBluetoothIdleClose({
      activeOperationCount: 1,
      pendingPairingCount: 0,
      isScanning: false,
      scanInFlight: false,
    }),
    true,
  );
  assertEquals(
    shouldInhibitBluetoothIdleClose({
      activeOperationCount: 0,
      pendingPairingCount: 1,
      isScanning: false,
      scanInFlight: false,
    }),
    true,
  );
  assertEquals(
    shouldInhibitBluetoothIdleClose({
      activeOperationCount: 0,
      pendingPairingCount: 0,
      isScanning: true,
      scanInFlight: false,
    }),
    true,
  );
  assertEquals(
    shouldInhibitBluetoothIdleClose({
      activeOperationCount: 0,
      pendingPairingCount: 0,
      isScanning: false,
      scanInFlight: true,
    }),
    true,
  );

  assertEquals(
    hasActiveBluetoothOperation({ activeOperationCount: 0, pendingPairingCount: 0 }),
    false,
  );
  assertEquals(
    hasActiveBluetoothOperation({ activeOperationCount: 0, pendingPairingCount: 1 }),
    true,
  );
});

test("BluetoothOperationTracker isolates concurrent devices and prevents stale cancel from clearing new pairing", async () => {
  let latest = {
    loadingCounts: {} as Record<string, number>,
    loadingOps: {} as Record<string, string>,
    activeOperationCount: 0,
    pendingPairingCount: 0,
  };
  const tracker = new BluetoothOperationTracker<string>((snap) => {
    latest = snap;
  });

  // 1. Concurrent ops on Device A and Device B: finishing B must NOT clear A's loading or active count.
  const endA = tracker.beginOperation("dev-A", "connecting");
  const endB = tracker.beginOperation("dev-B", "pairing");
  assertEquals(latest.activeOperationCount, 2);
  assertEquals(latest.loadingCounts["dev-A"], 1);
  assertEquals(latest.loadingCounts["dev-B"], 1);

  endB();
  endB(); // idempotent
  assertEquals(latest.activeOperationCount, 1);
  assertEquals(latest.loadingCounts["dev-A"], 1);
  assertEquals(latest.loadingCounts["dev-B"], undefined);

  endA();
  assertEquals(latest.activeOperationCount, 0);

  // 2. Cancel-then-immediate-re-pair on Device A:
  //    - Per-device serialization ensures cancel completes BEFORE new requestPair starts.
  //    - Monotonic pairing tokens ensure old cancel's finally NEVER clears the new ProvidePin token.
  const events: string[] = [];
  let finishCancel!: () => void;

  const oldToken = tracker.beginPairingToken("dev-A");
  const cancelPromise = tracker.enqueueDevicePairing("dev-A", async () => {
    events.push("cancel-start");
    await new Promise<void>((resolve) => {
      finishCancel = resolve;
    });
    events.push("cancel-end");
    tracker.endPairingToken(oldToken);
  });

  let newToken: number | null = null;
  const rePairPromise = tracker.enqueueDevicePairing("dev-A", () => {
    events.push("repair-start");
    newToken = tracker.beginPairingToken("dev-A");
    return Promise.resolve();
  });

  await Promise.resolve();
  assertEquals(events, ["cancel-start"], "re-pair must wait behind in-flight cancel on same device");
  assertEquals(latest.pendingPairingCount, 1);

  finishCancel();
  await Promise.all([cancelPromise, rePairPromise]);

  assertEquals(events, ["cancel-start", "cancel-end", "repair-start"]);
  assertEquals(latest.pendingPairingCount, 1, "new ProvidePin token must remain protected");

  // Re-ending the old token again is a strict no-op and never wipes newToken.
  tracker.endPairingToken(oldToken);
  assertEquals(latest.pendingPairingCount, 1);

  tracker.endPairingToken(newToken);
  assertEquals(latest.pendingPairingCount, 0);
});

test("BluetoothScanController stops immediately when hidden/blurred mid-startScan", async () => {
  const calls: string[] = [];
  let resolveStart!: () => void;
  let lastState = { isScanning: false, scanInFlight: false };

  const controller = new BluetoothScanController({
    startScan: () =>
      new Promise<void>((resolve) => {
        calls.push("start");
        resolveStart = resolve;
      }),
    stopScan: () => {
      calls.push("stop");
      return Promise.resolve();
    },
    onStateChange: (next) => {
      lastState = next;
    },
  });

  const startPromise = controller.sync(true);
  await Promise.resolve();
  assertEquals(calls, ["start"]);
  assertEquals(lastState, { isScanning: false, scanInFlight: true });

  const stopPromise = controller.sync(false);
  resolveStart();
  await Promise.all([startPromise, stopPromise]);

  assertEquals(calls, ["start", "stop"]);
  assertEquals(lastState, { isScanning: false, scanInFlight: false });
});

test("BluetoothScanController recovers cleanly when startScan or stopScan rejects", async () => {
  const errors: string[] = [];
  let lastState = { isScanning: false, scanInFlight: false };
  let failStart = true;

  const controller = new BluetoothScanController({
    startScan: () => {
      if (failStart) {
        failStart = false;
        return Promise.reject(new Error("adapter unavailable"));
      }
      return Promise.resolve();
    },
    stopScan: () => Promise.reject(new Error("stop timeout")),
    onStateChange: (next) => {
      lastState = next;
    },
    onError: (action) => {
      errors.push(action);
    },
  });

  await controller.sync(true);
  assertEquals(errors, ["start"]);
  assertEquals(lastState, { isScanning: false, scanInFlight: false });

  await controller.sync(true);
  assertEquals(lastState, { isScanning: true, scanInFlight: false });

  await controller.sync(false);
  assertEquals(errors, ["start", "stop"]);
  assertEquals(lastState, { isScanning: false, scanInFlight: false });
});

test("BluetoothDeviceActionController locks synchronously before lease await to prevent double-click Pair from confirming", async () => {
  const tracker = new BluetoothOperationTracker<string>(() => {});
  const calls: string[] = [];
  let resolveLease!: (release: (() => void) | null) => void;
  let pairingAction: { needs: string } | null = null;
  let activeToken: number | null = null;
  let leaseReleased = 0;

  const controller = new BluetoothDeviceActionController<string, { needs: string }>({
    tracker,
    pairingOp: "pairing",
    acquireIdleCloseLease: () =>
      new Promise<(() => void) | null>((resolve) => {
        resolveLease = resolve;
      }),
    inhibitIdleClose: () => () => {},
    requestPair: (id) => {
      calls.push(`request:${id}`);
      return Promise.resolve({ needs: "ProvidePin" });
    },
    confirmPairing: (id, answer) => {
      calls.push(`confirm:${id}:${answer.accept}`);
      return Promise.resolve();
    },
    getPairingAction: () => pairingAction,
    getActivePairingToken: () => activeToken,
    setPairingState: (action, token) => {
      pairingAction = action;
      activeToken = token;
    },
    clearInputs: () => {},
    isInactive: () => false,
    onError: () => {},
  });

  // 1. Click "Pair" twice rapidly before acquireIdleCloseLease resolves:
  //    First click locks loading synchronously; second click is ignored and NEVER calls Confirm(accept=true).
  const firstClick = controller.triggerPair({
    deviceId: "dev-A",
    pin: null,
    username: null,
    password: null,
  });
  assertEquals(tracker.isDeviceLoading("dev-A"), true, "loading must lock synchronously before await");

  const secondClick = controller.triggerPair({
    deviceId: "dev-A",
    pin: null,
    username: null,
    password: null,
  });

  resolveLease(() => {
    leaseReleased++;
  });
  await Promise.all([firstClick, secondClick]);

  assertEquals(calls, ["request:dev-A"]);
  assertEquals(pairingAction, { needs: "ProvidePin" });
  assertEquals(leaseReleased, 1);
  assertEquals(tracker.isDeviceLoading("dev-A"), false);

  // 2. Click "Confirm" then cancel/deselect while acquireIdleCloseLease is still pending:
  //    Cancel clears token synchronously and sends Confirm(accept=false); Confirm never fires accept=true.
  calls.length = 0;
  const confirmClick = controller.triggerPair({
    deviceId: "dev-A",
    pin: "1234",
    username: null,
    password: null,
  });
  const cancelPromise = controller.cancelPair("dev-A");
  resolveLease(() => {
    leaseReleased++;
  });
  await Promise.all([confirmClick, cancelPromise]);
  assertEquals(calls, ["confirm:dev-A:false"]);
  assertEquals(pairingAction, null);
  assertEquals(activeToken, null);
  assertEquals(tracker.snapshot().pendingPairingCount, 0);

  // 3. Rejected lease (backend already committed destroy): clears loading synchronously and sends 0 commands.
  calls.length = 0;
  const rejectedClick = controller.triggerPair({
    deviceId: "dev-A",
    pin: null,
    username: null,
    password: null,
  });
  assertEquals(tracker.isDeviceLoading("dev-A"), true);
  resolveLease(null);
  await rejectedClick;
  assertEquals(calls, []);
  assertEquals(tracker.isDeviceLoading("dev-A"), false);
});
