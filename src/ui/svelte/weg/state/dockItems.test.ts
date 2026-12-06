import assert from "node:assert/strict";
import { test } from "node:test";
import type { UserAppWindow, WegItem } from "@seelen-ui/lib/types";
import type { AppOrFileWegItem } from "../types.ts";
import {
  deduplicateAppItems,
  findWindowOwner,
  getWindowsForItem,
  isSameAppOrFile,
  normalizeWorkingDir,
  reconcileDockItems,
  resolveLaunchRequest,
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

test("Pinned shortcuts with distinct working dirs, case-sensitive args, or .lnk paths stay separate", () => {
  const exe = "C:\\Tools\\app.exe";
  const makePinned = (
    id: string,
    path: string,
    args: string | null,
    workingDir: string | null,
    umid: string | null = null,
  ) =>
    makeItem({
      id,
      displayName: id,
      path,
      umid,
      pinned: true,
      relaunch: { command: exe, args, workingDir, icon: null },
    });

  // Drive root vs subfolder workingDir
  assert.equal(
    deduplicateAppItems([
      makePinned("root", exe, null, "C:\\"),
      makePinned("work", exe, null, "C:\\Work"),
    ]).items.length,
    2,
  );

  // Case-sensitive args
  assert.equal(
    deduplicateAppItems([
      makePinned("upper", exe, "-Profile Dev", null),
      makePinned("lower", exe, "-profile dev", null),
    ]).items.length,
    2,
  );

  // Empty args vs non-empty args
  assert.equal(
    deduplicateAppItems([
      makePinned("plain", exe, null, null),
      makePinned("flag", exe, "--work", null),
    ]).items.length,
    2,
  );

  // Same UMID but different workingDir
  assert.equal(
    deduplicateAppItems([
      makePinned("code-a", exe, null, "C:\\RepoA", "VSCode"),
      makePinned("code-b", exe, null, "C:\\RepoB", "VSCode"),
    ]).items.length,
    2,
  );

  // Two distinct .lnk shortcuts pointing to same exe
  assert.equal(
    deduplicateAppItems([
      makePinned("lnk-a", "C:\\Shortcuts\\A.lnk", null, null),
      makePinned("lnk-b", "C:\\Shortcuts\\B.lnk", null, null),
    ]).items.length,
    2,
  );
});

test("Unpinned running item before two pinned shortcuts preserves pinned identity and launch target", () => {
  const exe = "C:\\Program Files\\Demo\\demo.exe";
  const unpinned = makeItem({
    id: "temp",
    displayName: "Demo Window",
    umid: "Vendor.Demo",
    path: exe,
    pinned: false,
  });
  const pinnedA = makeItem({
    id: "pinned-a",
    displayName: "Demo Work",
    umid: null,
    path: "C:\\Shortcuts\\DemoWork.lnk",
    pinned: true,
    relaunch: { command: exe, args: "--work", workingDir: "C:\\Work", icon: null },
  });
  const pinnedB = makeItem({
    id: "pinned-b",
    displayName: "Demo Play",
    umid: null,
    path: "C:\\Shortcuts\\DemoPlay.lnk",
    pinned: true,
    relaunch: { command: exe, args: "--play", workingDir: "C:\\Play", icon: null },
  });

  const { items } = deduplicateAppItems([unpinned, pinnedA, pinnedB]);
  assert.equal(items.length, 2);
  const first = items[0] as AppOrFileWegItem;
  const second = items[1] as AppOrFileWegItem;
  assert.equal(first.id, "pinned-a");
  assert.equal(first.pinned, true);
  assert.equal(first.path, "C:\\Shortcuts\\DemoWork.lnk");
  assert.equal(first.umid, null);
  assert.equal(second.id, "pinned-b");
  assert.equal(second.relaunch?.args, "--play");
});

test("MSIX empty path vs resolved path and same .lnk with/without relaunch deduplicate to one item", () => {
  const msixEmpty = makeItem({
    id: "msix-1",
    displayName: "Terminal",
    umid: "Microsoft.WindowsTerminal!App",
    path: "",
    pinned: true,
  });
  const msixResolved = makeItem({
    id: "msix-2",
    displayName: "Terminal",
    umid: "Microsoft.WindowsTerminal!App",
    path: "C:\\Program Files\\WindowsApps\\Microsoft.WindowsTerminal\\wt.exe",
    pinned: true,
  });
  const msixRes = deduplicateAppItems([msixEmpty, msixResolved]);
  assert.equal(msixRes.items.length, 1);
  assert.equal((msixRes.items[0] as AppOrFileWegItem).path, msixResolved.path);

  const lnkPath = "C:\\Shortcuts\\Code.lnk";
  const importedLnk = makeItem({
    id: "lnk-1",
    displayName: "VS Code",
    umid: "Microsoft.VisualStudioCode",
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Apps\\Code.exe", args: null, workingDir: null, icon: null },
  });
  const repinnedLnk = makeItem({
    id: "lnk-2",
    displayName: "VS Code",
    umid: "Microsoft.VisualStudioCode",
    path: lnkPath,
    pinned: true,
    relaunch: null,
  });
  assert.equal(deduplicateAppItems([importedLnk, repinnedLnk]).items.length, 1);
});

test("normalizeWorkingDir distinguishes C: from C:\\ and \\ from empty", () => {
  assert.equal(normalizeWorkingDir("C:"), "c:");
  assert.equal(normalizeWorkingDir("C:\\"), "c:\\");
  assert.equal(normalizeWorkingDir("C:\\\\"), "c:\\");
  assert.equal(normalizeWorkingDir("\\"), "\\");
  assert.equal(normalizeWorkingDir("\\\\"), "\\");
  assert.equal(normalizeWorkingDir(""), "");
  assert.equal(normalizeWorkingDir("C:\\Work\\"), "c:\\work");
});

test("resolveLaunchRequest launches .lnk shortcuts directly even when UMID is present", () => {
  const lnkItem = makeItem({
    id: "lnk",
    umid: "Microsoft.VisualStudioCode",
    path: "C:\\Shortcuts\\CodeWork.lnk",
    pinned: true,
    relaunch: null,
  });
  assert.deepEqual(resolveLaunchRequest(lnkItem, false), {
    program: "C:\\Shortcuts\\CodeWork.lnk",
    args: null,
    workingDir: null,
    elevated: false,
  });

  const msixItem = makeItem({
    id: "msix",
    umid: "Microsoft.WindowsTerminal!App",
    path: "",
    pinned: true,
    relaunch: null,
  });
  assert.deepEqual(resolveLaunchRequest(msixItem, true), {
    program: "shell:AppsFolder\\Microsoft.WindowsTerminal!App",
    args: null,
    workingDir: null,
    elevated: true,
  });
});

test("Two pinned items sharing the same UMID claim each running window uniquely", () => {
  const exe = "C:\\Apps\\Code.exe";
  const itemA = makeItem({
    id: "code-a",
    umid: "VSCode",
    path: exe,
    pinned: true,
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoA", icon: null },
  });
  const itemB = makeItem({
    id: "code-b",
    umid: "VSCode",
    path: exe,
    pinned: true,
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoB", icon: null },
  });
  const winPlain = makeWindow({ id: "w1", umid: "VSCode", path: exe });
  const winRepoB = makeWindow({
    id: "w2",
    umid: "VSCode",
    path: exe,
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoB", icon: null },
  });
  const all = [itemA, itemB];

  assert.deepEqual(getWindowsForItem(itemA, [winPlain, winRepoB], all).map((w) => w.id), ["w1"]);
  assert.deepEqual(getWindowsForItem(itemB, [winPlain, winRepoB], all).map((w) => w.id), ["w2"]);
});

test("Same .lnk without UMID dedupes relaunch vs none, keeps differing explicit relaunches, and ignores running relaunch", () => {
  const lnkPath = "C:\\Shortcuts\\Tool.lnk";
  const imported = makeItem({
    id: "lnk-imp",
    umid: null,
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Tools\\tool.exe", args: null, workingDir: null, icon: null },
  });
  const repinned = makeItem({
    id: "lnk-repin",
    umid: null,
    path: lnkPath,
    pinned: true,
    relaunch: null,
  });
  assert.equal(deduplicateAppItems([imported, repinned]).items.length, 1);

  const diffCmd = makeItem({
    id: "lnk-other",
    umid: null,
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Tools\\other.exe", args: null, workingDir: null, icon: null },
  });
  const withArgs = makeItem({
    id: "lnk-args",
    umid: null,
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Tools\\tool.exe", args: "--work", workingDir: null, icon: null },
  });
  assert.equal(deduplicateAppItems([imported, diffCmd]).items.length, 2);
  assert.equal(deduplicateAppItems([imported, withArgs]).items.length, 2);

  // Order-independent immutability: running window with relaunch must never overwrite pinned .lnk launch target
  const pinnedLnk = makeItem({
    id: "pinned-work",
    umid: "Vendor.App",
    path: "C:\\Shortcuts\\work.lnk",
    pinned: true,
    relaunch: null,
  });
  const runningDefault = makeItem({
    id: "running-default",
    umid: "Vendor.App",
    path: "C:\\Apps\\app.exe",
    pinned: false,
    relaunch: { command: "C:\\Apps\\app.exe", args: "--default", workingDir: null, icon: null },
  });
  for (const pair of [[pinnedLnk, runningDefault], [runningDefault, pinnedLnk]]) {
    const res = deduplicateAppItems(pair);
    assert.equal(res.items.length, 1);
    const merged = res.items[0] as AppOrFileWegItem;
    assert.equal(merged.pinned, true);
    assert.equal(merged.relaunch, null);
    assert.equal(resolveLaunchRequest(merged, false).program, "C:\\Shortcuts\\work.lnk");
  }

  // All 6 permutations of [bare .lnk (no UMID/relaunch), --work (UMID), --play (UMID)] keep
  // both launch specs AND assign --work / --play windows to their own dock items.
  const bareLnk = makeItem({ id: "bare", umid: null, path: lnkPath, pinned: true, relaunch: null });
  const lnkWork = makeItem({
    id: "work",
    umid: "Vendor.Tool",
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Tools\\tool.exe", args: "--work", workingDir: null, icon: null },
  });
  const lnkPlay = makeItem({
    id: "play",
    umid: "Vendor.Tool",
    path: lnkPath,
    pinned: true,
    relaunch: { command: "C:\\Tools\\tool.exe", args: "--play", workingDir: null, icon: null },
  });
  const winWork = makeWindow({
    id: "w-work",
    umid: "Vendor.Tool",
    path: "C:\\Tools\\tool.exe",
    relaunch: { command: "C:\\Tools\\tool.exe", args: "--work", workingDir: null, icon: null },
  });
  const winPlay = makeWindow({
    id: "w-play",
    umid: "Vendor.Tool",
    path: "C:\\Tools\\tool.exe",
    relaunch: { command: "C:\\Tools\\tool.exe", args: "--play", workingDir: null, icon: null },
  });
  for (
    const triple of [
      [bareLnk, lnkWork, lnkPlay],
      [bareLnk, lnkPlay, lnkWork],
      [lnkWork, bareLnk, lnkPlay],
      [lnkWork, lnkPlay, bareLnk],
      [lnkPlay, bareLnk, lnkWork],
      [lnkPlay, lnkWork, bareLnk],
    ]
  ) {
    const res = deduplicateAppItems(triple);
    assert.equal(res.items.length, 2);
    const deduped = res.items as AppOrFileWegItem[];
    const workItem = deduped.find((i) => i.relaunch?.args === "--work")!;
    const playItem = deduped.find((i) => i.relaunch?.args === "--play")!;
    assert.ok(workItem && playItem);
    assert.equal(workItem.umid, "Vendor.Tool");
    assert.equal(playItem.umid, "Vendor.Tool");
    assert.deepEqual(getWindowsForItem(workItem, [winWork, winPlay], deduped).map((w) => w.id), ["w-work"]);
    assert.deepEqual(getWindowsForItem(playItem, [winWork, winPlay], deduped).map((w) => w.id), ["w-play"]);
  }

  // Packaged MSIX (AppsFolder launch) vs explicit helper.exe sharing the same UMID stay separate
  // and route helper windows to helper in both orders.
  const msixAppsFolder = makeItem({ id: "msix", umid: "Pkg!App", path: "", pinned: true, relaunch: null });
  const customHelper = makeItem({
    id: "helper",
    umid: "Pkg!App",
    path: "",
    pinned: true,
    relaunch: { command: "C:\\Tools\\helper.exe", args: null, workingDir: null, icon: null },
  });
  const winHelper = makeWindow({
    id: "w-helper",
    umid: "Pkg!App",
    path: "C:\\Tools\\helper.exe",
    relaunch: { command: "C:\\Tools\\helper.exe", args: null, workingDir: null, icon: null },
  });
  const winMsix = makeWindow({
    id: "w-msix",
    umid: "Pkg!App",
    path: "C:\\WindowsApps\\Pkg\\app.exe",
  });
  for (const pair of [[msixAppsFolder, customHelper], [customHelper, msixAppsFolder]]) {
    const deduped = deduplicateAppItems(pair).items as AppOrFileWegItem[];
    assert.equal(deduped.length, 2);
    assert.deepEqual(getWindowsForItem(msixAppsFolder, [winHelper, winMsix], deduped).map((w) => w.id), ["w-msix"]);
    assert.deepEqual(getWindowsForItem(customHelper, [winHelper, winMsix], deduped).map((w) => w.id), ["w-helper"]);
  }
});

test("Pinned PWA.A never steals running PWA.B sharing exe, and unknown window workingDir matches by args", () => {
  const edgeExe = "C:\\Program Files\\Edge\\msedge.exe";
  const pwaA = makeItem({ id: "pwa-a", umid: "MSEdge._crx_A", path: edgeExe, pinned: true });
  const winPwaB = makeWindow({ id: "w-b", umid: "MSEdge._crx_B", path: edgeExe });

  assert.equal(findWindowOwner(winPwaB, [pwaA]), null);
  assert.deepEqual(getWindowsForItem(pwaA, [winPwaB], [pwaA]), []);
  const reconciled = reconcileDockItems([pwaA, { id: SEP_RIGHT, type: "Separator" }], [winPwaB], SEP_RIGHT);
  assert.ok(reconciled, "reconcileDockItems must add a temporary dock item for PWA.B");
  const appItems = reconciled.filter((i): i is AppOrFileWegItem => i.type === "AppOrFile");
  assert.equal(appItems.length, 2);
  assert.equal(appItems[1]!.umid, "MSEdge._crx_B");

  const appExe = "C:\\Apps\\app.exe";
  const work = makeItem({
    id: "work",
    umid: "Vendor.App",
    path: appExe,
    pinned: true,
    relaunch: { command: appExe, args: "--work", workingDir: "C:\\Work", icon: null },
  });
  const play = makeItem({
    id: "play",
    umid: "Vendor.App",
    path: appExe,
    pinned: true,
    relaunch: { command: appExe, args: "--play", workingDir: "C:\\Play", icon: null },
  });
  const winPlay = makeWindow({
    id: "w-play",
    umid: "Vendor.App",
    path: appExe,
    relaunch: { command: appExe, args: "--play", workingDir: null, icon: null },
  });
  assert.deepEqual(getWindowsForItem(work, [winPlay], [work, play]), []);
  assert.deepEqual(getWindowsForItem(play, [winPlay], [work, play]).map((w) => w.id), ["w-play"]);
});
