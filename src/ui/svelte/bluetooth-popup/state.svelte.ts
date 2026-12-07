import { invoke, SeelenCommand, SeelenEvent, Settings, subscribe, Widget } from "@seelen-ui/lib";
import { RadioDeviceKind } from "@seelen-ui/lib/types";
import { locale } from "./i18n/index.ts";
import { lazyRune } from "libs/ui/svelte/utils/LazyRune.svelte.ts";
import {
  BluetoothOperationTracker,
  BluetoothScanController,
  hasActiveBluetoothOperation,
  shouldInhibitBluetoothIdleClose,
} from "./pairingGuard.ts";

let widget = Widget.getCurrent();

const settings = lazyRune(() => Settings.getAsync());
Settings.onChange((s) => (settings.value = s));
await settings.init();

const isDevtoolsEnabled = $derived(settings.value.devTools);

$effect.root(() => {
  $effect(() => {
    locale.set(settings.value.language);
  });
});

let devices = lazyRune(() => invoke(SeelenCommand.GetBluetoothDevices));
subscribe(SeelenEvent.BluetoothDevicesChanged, devices.setByPayload);

let radios = lazyRune(() => invoke(SeelenCommand.GetRadios));
subscribe(SeelenEvent.RadiosChanged, radios.setByPayload);

await Promise.all([devices.init(), radios.init()]);

export enum BluetoothOperation {
  Connecting = "connecting",
  Disconnecting = "disconnecting",
  Pairing = "pairing",
  Unpairing = "unpairing",
}

let isScanning = $state(false);
let scanInFlight = $state(false);
let selectedDeviceId = $state<string | null>(null);
let loadingCounts = $state<Record<string, number>>({});
let loadingOps = $state<Record<string, BluetoothOperation>>({});
let activeOperationCount = $state(0);
let pendingPairingCount = $state(0);

const operationTracker = new BluetoothOperationTracker<BluetoothOperation>((snap) => {
  loadingCounts = snap.loadingCounts;
  loadingOps = snap.loadingOps;
  activeOperationCount = snap.activeOperationCount;
  pendingPairingCount = snap.pendingPairingCount;
});

const scanController = new BluetoothScanController({
  startScan: () => invoke(SeelenCommand.StartBluetoothScanning),
  stopScan: () => invoke(SeelenCommand.StopBluetoothScanning),
  onStateChange: (next) => {
    isScanning = next.isScanning;
    scanInFlight = next.scanInFlight;
  },
  onError: (action, err) => {
    console.error(`Failed to ${action} Bluetooth scanning:`, err);
  },
});

const inhibitIdleClose = $derived(
  shouldInhibitBluetoothIdleClose({
    activeOperationCount,
    pendingPairingCount,
    isScanning,
    scanInFlight,
  }),
);

$effect.root(() => {
  $effect(() => {
    if (!inhibitIdleClose) return;
    return widget.inhibitIdleClose();
  });
});

function clearSelectionIfIdle(): void {
  if (!hasActiveBluetoothOperation({ activeOperationCount, pendingPairingCount })) {
    selectedDeviceId = null;
  }
}

widget.window.onFocusChanged((e) => {
  if (e.payload) {
    void scanController.sync(true);
  } else {
    void scanController.sync(false);
    clearSelectionIfIdle();
  }
});

widget.onVisibilityChange((visible) => {
  if (!visible) {
    void scanController.sync(false);
    clearSelectionIfIdle();
  }
});

class State {
  get bluetoothRadio() {
    return radios.value.find((radio) => radio.kind === RadioDeviceKind.Bluetooth);
  }

  get devices() {
    return devices.value;
  }

  get isScanning() {
    return isScanning;
  }
  set isScanning(value: boolean) {
    isScanning = value;
  }

  get selectedDeviceId() {
    return selectedDeviceId;
  }
  set selectedDeviceId(value: string | null) {
    selectedDeviceId = value;
  }

  isDeviceLoading(deviceId: string): boolean {
    return (loadingCounts[deviceId] ?? 0) > 0;
  }

  getDeviceLoadingOperation(deviceId: string): BluetoothOperation | null {
    return loadingOps[deviceId] ?? null;
  }

  beginDeviceOperation(deviceId: string, operation: BluetoothOperation): () => void {
    return operationTracker.beginOperation(deviceId, operation);
  }

  beginPairingToken(deviceId: string): number {
    return operationTracker.beginPairingToken(deviceId);
  }

  endPairingToken(token: number | null): void {
    operationTracker.endPairingToken(token);
  }

  enqueueDevicePairing<T>(deviceId: string, fn: () => Promise<T>): Promise<T> {
    return operationTracker.enqueueDevicePairing(deviceId, fn);
  }

  get operationTracker(): BluetoothOperationTracker<BluetoothOperation> {
    return operationTracker;
  }

  get isDevtoolsEnabled() {
    return isDevtoolsEnabled;
  }

  get hasPendingPairing(): boolean {
    return pendingPairingCount > 0;
  }
}

export const globalState = new State();
