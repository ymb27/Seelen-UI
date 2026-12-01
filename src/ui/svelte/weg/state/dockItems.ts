import type { RelaunchArguments, UserAppWindow, WegItem } from "@seelen-ui/lib/types";
import { stableUUID } from "libs/ui/utils.ts";
import type { AppOrFileWegItem } from "../types.ts";

export function normalizeAppPath(path: string | null | undefined): string {
  if (!path) return "";
  return path.trim().replace(/\//g, "\\").toLowerCase();
}

export function getItemExecutablePath(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
): string {
  return normalizeAppPath(item.relaunch?.command) || normalizeAppPath(item.path);
}

function normalizeRelaunchArgs(args: RelaunchArguments | null | undefined): string {
  if (!args) return "";
  return (Array.isArray(args) ? args.join(" ") : args).trim().toLowerCase();
}

function hasConflictingRelaunchArgs(
  a: Pick<AppOrFileWegItem, "relaunch">,
  b: Pick<AppOrFileWegItem, "relaunch">,
): boolean {
  const argsA = normalizeRelaunchArgs(a.relaunch?.args);
  const argsB = normalizeRelaunchArgs(b.relaunch?.args);
  return argsA !== "" && argsB !== "" && argsA !== argsB;
}

/**
 * Returns true when two dock app entries represent the same application:
 * - Both have a UMID: must match exactly (keeps browser profiles / PWAs separate).
 * - At least one lacks a UMID: same normalized executable path (unless they carry different launch args).
 */
export function isSameAppOrFile(
  a: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch">,
  b: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch">,
): boolean {
  if (a.umid && b.umid) {
    return a.umid === b.umid;
  }
  const pathA = getItemExecutablePath(a);
  const pathB = getItemExecutablePath(b);
  if (!pathA || pathA !== pathB) {
    return false;
  }
  return !hasConflictingRelaunchArgs(a, b);
}

export function itemMatchesWindowPath(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
  win: Pick<UserAppWindow, "process">,
): boolean {
  const winPath = normalizeAppPath(win.process.path);
  if (!winPath) return false;
  const itemCommand = normalizeAppPath(item.relaunch?.command);
  const itemPath = normalizeAppPath(item.path);
  return itemCommand === winPath || itemPath === winPath;
}

/**
 * Matches running windows to a dock item.
 *
 * Keep in sync with `src/background/widgets/weg/cli.rs` (`get_windows_for_item`).
 */
export function getWindowsForItem(
  item: Pick<AppOrFileWegItem, "id" | "umid" | "path" | "relaunch">,
  windows: readonly UserAppWindow[],
  allAppItems?: readonly Pick<AppOrFileWegItem, "id" | "umid" | "path" | "relaunch">[],
): UserAppWindow[] {
  return windows.filter((w) => {
    if (w.umid) {
      if (item.umid) {
        return item.umid === w.umid;
      }
      if (allAppItems?.some((other) => other.umid === w.umid)) {
        return false;
      }
      return itemMatchesWindowPath(item, w);
    }

    if (!itemMatchesWindowPath(item, w)) {
      return false;
    }

    if (allAppItems) {
      const owner = allAppItems.find((other) => itemMatchesWindowPath(other, w));
      if (owner && owner.id !== item.id) {
        return false;
      }
    }
    return true;
  });
}

function mergeAppItems(existing: AppOrFileWegItem, duplicate: AppOrFileWegItem): AppOrFileWegItem {
  const pinned = existing.pinned || duplicate.pinned;
  const existingHasUmid = Boolean(existing.umid);
  const duplicateHasUmid = Boolean(duplicate.umid);

  if (!existingHasUmid && duplicateHasUmid) {
    const keepShortcutPath = existing.pinned && existing.path.toLowerCase().endsWith(".lnk");
    return {
      ...existing,
      pinned,
      umid: duplicate.umid,
      displayName: existing.pinned ? existing.displayName : duplicate.displayName || existing.displayName,
      path: keepShortcutPath ? existing.path : duplicate.path || existing.path,
      relaunch: existing.relaunch ?? duplicate.relaunch,
      preventPinning: existing.preventPinning && duplicate.preventPinning,
    };
  }

  return {
    ...existing,
    pinned,
    relaunch: existing.relaunch ?? duplicate.relaunch,
    preventPinning: existing.preventPinning && duplicate.preventPinning,
  };
}

/**
 * Collapses duplicate `AppOrFile` items (such as an unpinned `umid: null` entry and a `umid`-bearing
 * entry for the same `.exe`) while preserving order and non-app items.
 */
export function deduplicateAppItems(items: readonly WegItem[]): {
  items: WegItem[];
  changed: boolean;
} {
  const result: WegItem[] = [];
  let changed = false;

  for (const item of items) {
    if (item.type !== "AppOrFile") {
      result.push(item);
      continue;
    }

    const existingIdx = result.findIndex(
      (candidate): candidate is AppOrFileWegItem =>
        candidate.type === "AppOrFile" && isSameAppOrFile(candidate, item),
    );

    if (existingIdx === -1) {
      result.push(item);
      continue;
    }

    result[existingIdx] = mergeAppItems(result[existingIdx] as AppOrFileWegItem, item);
    changed = true;
  }

  return { items: result, changed };
}

/**
 * Reconciles dock items with the current interactable windows.
 * Returns `null` if no changes are needed.
 */
export function reconcileDockItems(
  items: readonly WegItem[],
  windows: readonly UserAppWindow[],
  rightSeparatorId: string,
): WegItem[] | null {
  const deduped = deduplicateAppItems(items);
  let changed = deduped.changed;

  const workingItems = [...deduped.items];
  const appItems = workingItems.filter(
    (item): item is AppOrFileWegItem => item.type === "AppOrFile",
  );

  // Upgrade unpinned UMID-less items in-place when their matched windows now carry a single UMID
  // (e.g. apps like Battle.net that assign PKEY_AppUserModel_ID after initial window creation).
  const upgradedItems = workingItems.map((item) => {
    if (item.type !== "AppOrFile" || item.pinned || item.umid) {
      return item;
    }
    const matched = getWindowsForItem(item, windows, appItems);
    const umids = [...new Set(matched.map((w) => w.umid).filter((u): u is string => Boolean(u)))];
    if (umids.length !== 1) {
      return item;
    }
    const source = matched.find((w) => w.umid === umids[0])!;
    changed = true;
    return {
      ...item,
      umid: source.umid ?? null,
      displayName: source.appName || item.displayName,
      relaunch: item.relaunch ?? source.relaunch ?? null,
    };
  });

  const upgradedAppItems = upgradedItems.filter(
    (item): item is AppOrFileWegItem => item.type === "AppOrFile",
  );

  const itemsToRemove = new Set(
    upgradedAppItems
      .filter((item) => !item.pinned && getWindowsForItem(item, windows, upgradedAppItems).length === 0)
      .map((item) => item.id),
  );

  const remainingAppItems = upgradedAppItems.filter((item) => !itemsToRemove.has(item.id));
  const uncoveredWindows = windows.filter(
    (w) => !remainingAppItems.some((item) => getWindowsForItem(item, [w], remainingAppItems).length > 0),
  );

  const orderedUncovered = [
    ...uncoveredWindows.filter((w) => Boolean(w.umid)),
    ...uncoveredWindows.filter((w) => !w.umid),
  ];

  const newItems: AppOrFileWegItem[] = [];
  for (const w of orderedUncovered) {
    if (newItems.some((item) => getWindowsForItem(item, [w], newItems).length > 0)) {
      continue;
    }

    const key = w.umid ?? normalizeAppPath(w.process.path);
    if (!key) continue;

    newItems.push({
      id: stableUUID(key),
      type: "AppOrFile",
      displayName: w.appName,
      umid: w.umid ?? null,
      path: w.process.path?.toString() ?? "",
      pinned: false,
      preventPinning: w.preventPinning,
      relaunch: w.relaunch ?? null,
    });
  }

  if (!changed && itemsToRemove.size === 0 && newItems.length === 0) {
    return null;
  }

  const filteredItems = upgradedItems.filter((item) => !itemsToRemove.has(item.id));
  const separatorRightIdx = filteredItems.findIndex((i) => i.id === rightSeparatorId);
  if (separatorRightIdx === -1) {
    return [...filteredItems, ...newItems];
  }

  return [
    ...filteredItems.slice(0, separatorRightIdx),
    ...newItems,
    ...filteredItems.slice(separatorRightIdx),
  ];
}
