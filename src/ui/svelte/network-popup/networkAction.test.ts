import { deepStrictEqual as assertEquals } from "node:assert/strict";
import { test } from "node:test";
import { HotspotToggleController, runWlanConnectionSnapshot, snapshotWlanConnectionAction } from "./networkAction.ts";

test("WlanEntry hidden-network submission preserves click-time ssid and password even if popup hides mid-lease", async () => {
  let formSsid = "Corp-Hidden";
  let formPassword = "secret-password";
  let leaseReleased = 0;
  const connectCalls: Array<{ ssid: string; password: string | null; hidden: boolean }> = [];
  let resolveLease!: (release: (() => void) | null) => void;

  const snapshot = snapshotWlanConnectionAction({
    connected: false,
    known: false,
    entrySsid: null,
    showFields: true,
    ssid: formSsid,
    password: formPassword,
  });

  const promise = runWlanConnectionSnapshot(snapshot, {
    acquireIdleCloseLease: () =>
      new Promise<(() => void) | null>((resolve) => {
        resolveLease = resolve;
      }),
    disconnect: () => Promise.resolve(),
    connect: (args) => {
      connectCalls.push(args);
      return Promise.resolve(true);
    },
    onKnownProfileResult: () => {},
  });

  // Simulate popup hiding and resetting form fields while awaiting the idle-close lease.
  formSsid = "";
  formPassword = "";
  void formSsid;
  void formPassword;

  resolveLease(() => {
    leaseReleased++;
  });
  await promise;

  assertEquals(connectCalls, [
    { ssid: "Corp-Hidden", password: "secret-password", hidden: true },
  ]);
  assertEquals(leaseReleased, 1);

  // Rejected lease sends zero commands.
  const rejectedConnectCalls: Array<{ ssid: string; password: string | null; hidden: boolean }> = [];
  const rejected = runWlanConnectionSnapshot(snapshot, {
    acquireIdleCloseLease: () => Promise.resolve(null),
    disconnect: () => Promise.resolve(),
    connect: (args) => {
      rejectedConnectCalls.push(args);
      return Promise.resolve(true);
    },
    onKnownProfileResult: () => {},
  });
  await rejected;
  assertEquals(rejectedConnectCalls, []);
});

test("HotspotToggleController snapshots target state and prevents double-toggle while lease is pending", async () => {
  let currentIsOn = false;
  let busy = false;
  let leaseReleased = 0;
  const sentStates: boolean[] = [];
  let resolveLease!: (release: (() => void) | null) => void;

  const controller = new HotspotToggleController((nextBusy) => {
    busy = nextBusy;
  });

  const firstToggle = controller.toggle({
    hasHotspot: true,
    isBusy: false,
    isOn: currentIsOn,
    acquireIdleCloseLease: () =>
      new Promise<(() => void) | null>((resolve) => {
        resolveLease = resolve;
      }),
    setHotspotState: (enabled) => {
      sentStates.push(enabled);
      return Promise.resolve();
    },
  });
  assertEquals(busy, true, "hotspot toggle must lock busy synchronously before lease await");

  // External state flips and a duplicate toggle arrives while lease is pending.
  currentIsOn = true;
  const duplicateToggle = controller.toggle({
    hasHotspot: true,
    isBusy: false,
    isOn: currentIsOn,
    acquireIdleCloseLease: () => Promise.resolve(() => {}),
    setHotspotState: (enabled) => {
      sentStates.push(enabled);
      return Promise.resolve();
    },
  });

  resolveLease(() => {
    leaseReleased++;
  });
  await Promise.all([firstToggle, duplicateToggle]);

  assertEquals(sentStates, [true], "must submit snapshotted !false (true) once, never inverted");
  assertEquals(busy, false);
  assertEquals(leaseReleased, 1);
});
