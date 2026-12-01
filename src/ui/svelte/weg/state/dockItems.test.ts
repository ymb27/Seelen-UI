import assert from "node:assert/strict";
import { test } from "node:test";
import type { UserAppWindow, WegItem } from "@seelen-ui/lib/types";
import type { AppOrFileWegItem } from "../types.ts";
import {
  deduplicateAppItems,
  getWindowsForItem,
  isSameAppOrFile,
  reconcileDockItems,
} from "./dockItems.ts";

const SEP_RIGHT = "hardcoded-separator-2";

function makeWindow(overrides: Partial<UserAppWindow> & { id: string; path?: string }): UserAppWindow {
  return {
    id: overrides.id,
    hwnd: overrides.id,
    monitor: "monitor-a",
    title: overrides.title ?? "Window",
    appName: overrides.appName ?? "App",
    isZoomed: false,
    isIconic: false,
    isFullscreen: false,
    umid: overrides.umid ?? null,
    process: { id: 1, path: overrides.path ?? null },
    preventPinning: false,
    relaunch: overrides.relaunch ?? null,
    rect: null,
    lastForegroundAt: 0,
    attention: "None" as UserAppWindow["attention"],
    badgeIconPath: null,
    badgeUpdatedAt: 0,
    badgeValue: null,
  };
}

function makeItem(overrides: Partial<AppOrFileWegItem> & { id: string; path: string }): AppOrFileWegItem {
  return {
    type: "AppOrFile",
    id: overrides.id,
    displayName: overrides.displayName ?? "App",
    umid: overrides.umid ?? null,
    path: overrides.path,
    pinned: overrides.pinned ?? false,
    preventPinning: false,
    relaunch: overrides.relaunch ?? null,
  };
}

test("Battle.net windows (one with UMID, one without) collapse into a single dock item", () => {
  const bnetPath = "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe";
  const winWithoutUmid = makeWindow({
    id: "1_1_1",
    appName: "Battle․net",
    umid: null,
    path: bnetPath,
  });
  const winWithUmid = makeWindow({
    id: "2_1_1",
    appName: "Battle.net",
    umid: "BlizzardEntertainment.Battlenet.beta",
    path: bnetPath,
    relaunch: { command: bnetPath, args: null, workingDir: null, icon: `${bnetPath},-130` },
  });

  const baseItems: WegItem[] = [{ id: SEP_RIGHT, type: "Separator" }];
  const reconciled = reconcileDockItems(baseItems, [winWithoutUmid, winWithUmid], SEP_RIGHT)!;
  const appItems = reconciled.filter((i): i is AppOrFileWegItem => i.type === "AppOrFile");

  assert.equal(appItems.length, 1);
  assert.equal(appItems[0]!.umid, "BlizzardEntertainment.Battlenet.beta");
  assert.equal(getWindowsForItem(appItems[0]!, [winWithoutUmid, winWithUmid], appItems).length, 2);
});

test("Late UMID assignment upgrades existing unpinned item instead of spawning a duplicate", () => {
  const bnetPath = "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe";
  const initialItem = makeItem({
    id: "bnet-initial",
    displayName: "Battle․net",
    umid: null,
    path: bnetPath,
    pinned: false,
  });
  const winWithUmid = makeWindow({
    id: "2_1_1",
    appName: "Battle.net",
    umid: "BlizzardEntertainment.Battlenet.beta",
    path: bnetPath,
  });

  const reconciled = reconcileDockItems(
    [initialItem, { id: SEP_RIGHT, type: "Separator" }],
    [winWithUmid],
    SEP_RIGHT,
  )!;
  const appItems = reconciled.filter((i): i is AppOrFileWegItem => i.type === "AppOrFile");

  assert.equal(appItems.length, 1);
  assert.equal(appItems[0]!.id, "bnet-initial");
  assert.equal(appItems[0]!.umid, "BlizzardEntertainment.Battlenet.beta");
});

test("Pre-existing duplicate Battle.net items in state.yml are merged into one", () => {
  const bnetPath = "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe";
  const itemNoUmid = makeItem({
    id: "10624cfd",
    displayName: "Battle․net",
    umid: null,
    path: bnetPath,
    pinned: false,
  });
  const itemWithUmid = makeItem({
    id: "117fcdf8",
    displayName: "Battle.net",
    umid: "BlizzardEntertainment.Battlenet.beta",
    path: bnetPath,
    pinned: false,
    relaunch: { command: bnetPath, args: null, workingDir: null, icon: `${bnetPath},-130` },
  });

  const { items, changed } = deduplicateAppItems([itemNoUmid, itemWithUmid]);
  assert.equal(changed, true);
  assert.equal(items.length, 1);
  const merged = items[0] as AppOrFileWegItem;
  assert.equal(merged.umid, "BlizzardEntertainment.Battlenet.beta");
  assert.equal(merged.displayName, "Battle.net");
  assert.equal(merged.relaunch?.icon, `${bnetPath},-130`);
});

test("Browser and its PWAs with distinct UMIDs stay separate", () => {
  const edgePath = "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
  const edgeItem = makeItem({
    id: "edge",
    displayName: "Microsoft Edge",
    umid: "MSEdge",
    path: "C:\\Users\\Admin\\Edge.lnk",
    pinned: true,
    relaunch: { command: edgePath, args: null, workingDir: null, icon: null },
  });
  const pwaItem = makeItem({
    id: "pwa",
    displayName: "YouTube",
    umid: "MSEdge._crx_youtube",
    path: edgePath,
    pinned: true,
  });

  assert.equal(isSameAppOrFile(edgeItem, pwaItem), false);

  const edgeWin = makeWindow({ id: "1_1_1", umid: "MSEdge", path: edgePath });
  const pwaWin = makeWindow({ id: "2_1_1", umid: "MSEdge._crx_youtube", path: edgePath });
  const transientNoUmid = makeWindow({ id: "3_1_1", umid: null, path: edgePath });
  const all = [edgeItem, pwaItem];

  assert.deepEqual(
    getWindowsForItem(edgeItem, [edgeWin, pwaWin, transientNoUmid], all).map((w) => w.id),
    ["1_1_1", "3_1_1"],
  );
  assert.deepEqual(
    getWindowsForItem(pwaItem, [edgeWin, pwaWin, transientNoUmid], all).map((w) => w.id),
    ["2_1_1"],
  );
});

test("UMID-less item does not steal windows owned by an exact UMID item", () => {
  const edgePath = "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
  const genericEdge = makeItem({ id: "generic", umid: null, path: edgePath, pinned: true });
  const pwaItem = makeItem({ id: "pwa", umid: "MSEdge._crx_youtube", path: edgePath, pinned: true });
  const pwaWin = makeWindow({ id: "2_1_1", umid: "MSEdge._crx_youtube", path: edgePath });

  assert.equal(getWindowsForItem(genericEdge, [pwaWin], [genericEdge, pwaItem]).length, 0);
  assert.equal(getWindowsForItem(pwaItem, [pwaWin], [genericEdge, pwaItem]).length, 1);
});
