import assert from "node:assert/strict";
import { test } from "node:test";
import type { UserAppWindow } from "@seelen-ui/lib/types";
import type { AppOrFileWegItem } from "../types.ts";
import { AppWindowsIndex } from "./appWindowsIndex.ts";

function window(id: string, umid: string | null, path: string): UserAppWindow {
  return { id, umid, process: { path } } as UserAppWindow;
}

const item = {
  umid: "app-id",
  path: "C:\\Apps\\App.exe",
  relaunch: { command: "C:\\Apps\\Relaunch.exe" },
} as AppOrFileWegItem;

test("merges AUMID and both path matches in source order without duplicates", () => {
  const windows = [
    window("path-first", null, "c:\\apps\\app.exe"),
    window("umid", "app-id", "C:\\Other.exe"),
    window("relaunch", null, "c:\\apps\\relaunch.exe"),
    window("unrelated", "other", "C:\\Other.exe"),
  ];
  const index = new AppWindowsIndex(windows);
  const matches = index.get(item);
  assert.deepEqual(matches.map((match) => match.id), ["path-first", "umid", "relaunch"]);
  assert.equal(index.get(item), matches);
  assert.deepEqual(index.get({ ...item, umid: "other" }).map((match) => match.id), [
    "path-first",
    "relaunch",
    "unrelated",
  ]);
});

test("does not match empty paths", () => {
  const index = new AppWindowsIndex([window("empty", null, "")]);
  assert.deepEqual(index.get({ ...item, umid: null, path: "", relaunch: null }), []);
});

test("assigns unique window owner across items sharing the same UMID", () => {
  const exe = "C:\\Apps\\Code.exe";
  const itemA = {
    id: "code-a",
    umid: "VSCode",
    path: exe,
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoA", icon: null },
  } as AppOrFileWegItem;
  const itemB = {
    id: "code-b",
    umid: "VSCode",
    path: exe,
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoB", icon: null },
  } as AppOrFileWegItem;

  const winPlain = { id: "w1", umid: "VSCode", process: { path: exe }, relaunch: null } as UserAppWindow;
  const winRepoB = {
    id: "w2",
    umid: "VSCode",
    process: { path: exe },
    relaunch: { command: exe, args: null, workingDir: "C:\\RepoB", icon: null },
  } as UserAppWindow;

  const index = new AppWindowsIndex([winPlain, winRepoB]);
  const all = [itemA, itemB];
  assert.deepEqual(index.get(itemA, all).map((w) => w.id), ["w1"]);
  assert.deepEqual(index.get(itemB, all).map((w) => w.id), ["w2"]);

  // Unknown window workingDir still routes by known relaunch args; distinct PWA UMID is never claimed.
  const work = {
    id: "work",
    umid: "Vendor.App",
    path: exe,
    relaunch: { command: exe, args: "--work", workingDir: "C:\\Work", icon: null },
  } as AppOrFileWegItem;
  const play = {
    id: "play",
    umid: "Vendor.App",
    path: exe,
    relaunch: { command: exe, args: "--play", workingDir: "C:\\Play", icon: null },
  } as AppOrFileWegItem;
  const winPlay = {
    id: "w-play",
    umid: "Vendor.App",
    process: { path: exe },
    relaunch: { command: exe, args: "--play", workingDir: null, icon: null },
  } as UserAppWindow;
  const pwaA = { id: "pwa-a", umid: "MSEdge._crx_A", path: exe, relaunch: null } as AppOrFileWegItem;
  const winPwaB = { id: "w-pwa-b", umid: "MSEdge._crx_B", process: { path: exe }, relaunch: null } as UserAppWindow;

  const index2 = new AppWindowsIndex([winPlay, winPwaB]);
  assert.deepEqual(index2.get(work, [work, play]), []);
  assert.deepEqual(index2.get(play, [work, play]).map((w) => w.id), ["w-play"]);
  assert.deepEqual(index2.get(pwaA, [pwaA]), []);

  // Packaged MSIX (empty path) vs explicit helper.exe sharing the same UMID routes deterministically
  // in both orders.
  const msix = { id: "msix", umid: "Pkg!App", path: "", relaunch: null } as AppOrFileWegItem;
  const helper = {
    id: "helper",
    umid: "Pkg!App",
    path: "",
    relaunch: { command: "C:\\Tools\\helper.exe", args: null, workingDir: null, icon: null },
  } as AppOrFileWegItem;
  const winHelper = {
    id: "w-helper",
    umid: "Pkg!App",
    process: { path: "C:\\Tools\\helper.exe" },
    relaunch: { command: "C:\\Tools\\helper.exe", args: null, workingDir: null, icon: null },
  } as UserAppWindow;
  const winMsix = {
    id: "w-msix",
    umid: "Pkg!App",
    process: { path: "C:\\WindowsApps\\Pkg\\app.exe" },
    relaunch: null,
  } as UserAppWindow;

  const index3 = new AppWindowsIndex([winHelper, winMsix]);
  for (const pair of [[msix, helper], [helper, msix]]) {
    assert.deepEqual(index3.get(msix, pair).map((w) => w.id), ["w-msix"]);
    assert.deepEqual(index3.get(helper, pair).map((w) => w.id), ["w-helper"]);
  }
});
