export type WlanConnectionSnapshot =
  | { kind: "disconnect" }
  | { kind: "connectKnown"; ssid: string }
  | { kind: "connectCredentials"; ssid: string; password: string | null; hidden: boolean };

/**
 * Captures the exact WLAN command and form parameters synchronously at click time so hiding
 * or deselecting the popup while `acquireIdleCloseLease()` awaits never clears submitted fields.
 */
export function snapshotWlanConnectionAction(input: {
  connected: boolean;
  known: boolean;
  entrySsid: string | null;
  showFields: boolean;
  ssid: string;
  password: string;
}): WlanConnectionSnapshot {
  if (input.connected) {
    return { kind: "disconnect" };
  }
  if (!input.showFields && input.known && input.entrySsid) {
    return { kind: "connectKnown", ssid: input.entrySsid };
  }
  return {
    kind: "connectCredentials",
    ssid: input.ssid,
    password: input.password || null,
    hidden: !input.entrySsid,
  };
}

export async function runWlanConnectionSnapshot(
  snapshot: WlanConnectionSnapshot,
  deps: {
    acquireIdleCloseLease: () => Promise<(() => void) | null>;
    disconnect: () => Promise<void>;
    connect: (args: { ssid: string; password: string | null; hidden: boolean }) => Promise<boolean>;
    onKnownProfileResult: (success: boolean) => void;
  },
): Promise<void> {
  const release = await deps.acquireIdleCloseLease();
  if (!release) {
    return;
  }
  try {
    if (snapshot.kind === "disconnect") {
      await deps.disconnect();
      return;
    }
    if (snapshot.kind === "connectKnown") {
      const success = await deps.connect({
        ssid: snapshot.ssid,
        password: null,
        hidden: false,
      });
      deps.onKnownProfileResult(success);
      return;
    }
    const success = await deps.connect({
      ssid: snapshot.ssid,
      password: snapshot.password,
      hidden: snapshot.hidden,
    });
    if (!success) {
      throw new Error("Connection failed");
    }
  } finally {
    release();
  }
}

/**
 * Coordinates hotspot toggle clicks by snapshotting `targetEnabled = !currentIsOn` and locking
 * synchronously BEFORE awaiting `acquireIdleCloseLease()`.
 */
export class HotspotToggleController {
  private inFlight = false;
  private readonly onBusyChange: (busy: boolean) => void;

  constructor(onBusyChange: (busy: boolean) => void) {
    this.onBusyChange = onBusyChange;
  }

  public async toggle(params: {
    hasHotspot: boolean;
    isBusy: boolean;
    isOn: boolean;
    acquireIdleCloseLease: () => Promise<(() => void) | null>;
    setHotspotState: (enabled: boolean) => Promise<void>;
  }): Promise<void> {
    if (!params.hasHotspot || params.isBusy || this.inFlight) {
      return;
    }
    const targetEnabled = !params.isOn;
    this.inFlight = true;
    this.onBusyChange(true);
    let release: (() => void) | null = null;
    try {
      release = await params.acquireIdleCloseLease();
      if (!release) {
        return;
      }
      await params.setHotspotState(targetEnabled);
    } finally {
      this.inFlight = false;
      this.onBusyChange(false);
      release?.();
    }
  }
}
