import type { RelaunchArguments, UserAppWindow, WegItem } from "@seelen-ui/lib/types";
import { stableUUID } from "libs/ui/utils.ts";
import type { AppOrFileWegItem } from "../types.ts";

export function normalizeAppPath(path: string | null | undefined): string {
  if (!path) return "";
  return path.trim().replace(/\//g, "\\").toLowerCase();
}

export function normalizeWorkingDir(path: string | null | undefined): string {
  const normalized = normalizeAppPath(path);
  if (!normalized) return "";
  const trimmed = normalized.replace(/\\+$/, "");
  if (!trimmed) {
    // Pure backslash root(s) such as `\` or `\\` must stay distinct from empty/unset.
    return "\\";
  }
  // Preserve explicit drive root (`c:\`, `c:\\` -> `c:\`) without turning drive-relative `c:`
  // into `c:\`.
  if (trimmed.length === 2 && trimmed[1] === ":") {
    return normalized.length > 2 ? `${trimmed}\\` : trimmed;
  }
  return trimmed;
}

function isShortcutPath(path: string | null | undefined): boolean {
  return Boolean(path && path.trim().toLowerCase().endsWith(".lnk"));
}

export function getItemExecutablePath(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
): string {
  return normalizeAppPath(item.relaunch?.command) || normalizeAppPath(item.path);
}

function normalizeRelaunchArgs(args: RelaunchArguments | null | undefined): string {
  if (!args) return "";
  return (Array.isArray(args) ? args.join(" ") : args).trim();
}

function getItemWorkingDir(item: Pick<AppOrFileWegItem, "relaunch">): string {
  return normalizeWorkingDir(item.relaunch?.workingDir);
}

function hasConflictingNonEmptyLaunchSpec(
  a: Pick<AppOrFileWegItem, "relaunch">,
  b: Pick<AppOrFileWegItem, "relaunch">,
): boolean {
  const argsA = normalizeRelaunchArgs(a.relaunch?.args);
  const argsB = normalizeRelaunchArgs(b.relaunch?.args);
  if (argsA !== "" && argsB !== "" && argsA !== argsB) {
    return true;
  }
  const wdA = getItemWorkingDir(a);
  const wdB = getItemWorkingDir(b);
  return wdA !== "" && wdB !== "" && wdA !== wdB;
}

function hasIdenticalPinnedLaunchSpec(
  a: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch">,
  b: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch">,
): boolean {
  const lnkA = isShortcutPath(a.path);
  const lnkB = isShortcutPath(b.path);
  if (lnkA || lnkB) {
    if (!(lnkA && lnkB)) {
      return false;
    }
    if (normalizeAppPath(a.path) !== normalizeAppPath(b.path)) {
      return false;
    }
    if (a.relaunch && b.relaunch) {
      return normalizeAppPath(a.relaunch.command) === normalizeAppPath(b.relaunch.command) &&
        normalizeRelaunchArgs(a.relaunch.args) === normalizeRelaunchArgs(b.relaunch.args) &&
        getItemWorkingDir(a) === getItemWorkingDir(b);
    }
    return true;
  }

  if (
    normalizeRelaunchArgs(a.relaunch?.args) !== normalizeRelaunchArgs(b.relaunch?.args) ||
    getItemWorkingDir(a) !== getItemWorkingDir(b)
  ) {
    return false;
  }

  // Distinguish `shell:AppsFolder\<umid>` launches (non-`.lnk`, no `relaunch`, non-empty `umid`)
  // from explicit custom `relaunch.command` launches (e.g. a helper exe sharing the same UMID).
  const launchesViaAppsFolderA = !a.relaunch && Boolean(a.umid);
  const launchesViaAppsFolderB = !b.relaunch && Boolean(b.umid);
  if (launchesViaAppsFolderA || launchesViaAppsFolderB) {
    return launchesViaAppsFolderA && launchesViaAppsFolderB && a.umid === b.umid;
  }

  const execA = getItemExecutablePath(a);
  const execB = getItemExecutablePath(b);
  return Boolean(execA && execA === execB);
}

/**
 * Returns true when two dock app entries should be deduplicated into one item.
 *
 * - Both pinned: require identical launch semantics (path, command, exact-case args, workingDir)
 *   so distinct shortcuts targeting the same executable are never collapsed.
 * - At least one unpinned: match by UMID (if both present) or normalized executable path unless
 *   both specify conflicting non-empty args or workingDir.
 */
export function isSameAppOrFile(
  a: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch" | "pinned">,
  b: Pick<AppOrFileWegItem, "umid" | "path" | "relaunch" | "pinned">,
): boolean {
  const sameShortcut = isShortcutPath(a.path) &&
    isShortcutPath(b.path) &&
    normalizeAppPath(a.path) === normalizeAppPath(b.path) &&
    (!a.umid || !b.umid || a.umid === b.umid);

  const sameTarget = sameShortcut || (a.umid && b.umid ? a.umid === b.umid : (() => {
    const pathA = getItemExecutablePath(a);
    const pathB = getItemExecutablePath(b);
    return Boolean(pathA && pathA === pathB);
  })());

  if (!sameTarget) {
    return false;
  }

  if (a.pinned && b.pinned) {
    return hasIdenticalPinnedLaunchSpec(a, b);
  }

  return !hasConflictingNonEmptyLaunchSpec(a, b);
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

export function resolveLaunchRequest(
  item: Pick<AppOrFileWegItem, "path" | "umid" | "relaunch">,
  elevated: boolean,
): {
  program: string;
  args: RelaunchArguments | null;
  workingDir: string | null;
  elevated: boolean;
} {
  if (item.relaunch) {
    return {
      program: item.relaunch.command,
      args: item.relaunch.args,
      workingDir: item.relaunch.workingDir,
      elevated,
    };
  }

  // Shortcuts (.lnk) carry their own target, arguments, and working directory; launch them
  // directly instead of routing through `shell:AppsFolder\<umid>` which discards shortcut options.
  const program = isShortcutPath(item.path) ? item.path : (item.umid ? `shell:AppsFolder\\${item.umid}` : item.path);

  return {
    program,
    args: null,
    workingDir: null,
    elevated,
  };
}

function itemMatchesWindowRelaunch(
  item: Pick<AppOrFileWegItem, "path" | "relaunch">,
  win: Pick<UserAppWindow, "relaunch">,
  ignoreUnknownWindowWorkingDir: boolean,
): boolean {
  if (!win.relaunch) return false;
  const winCmd = normalizeAppPath(win.relaunch.command);
  const itemCmd = getItemExecutablePath(item);
  if (winCmd && itemCmd !== winCmd) {
    return false;
  }
  if (normalizeRelaunchArgs(item.relaunch?.args) !== normalizeRelaunchArgs(win.relaunch.args)) {
    return false;
  }
  const winWd = normalizeWorkingDir(win.relaunch.workingDir);
  if (!winWd && ignoreUnknownWindowWorkingDir) {
    return true;
  }
  return getItemWorkingDir(item) === winWd;
}

function pickBestRelaunchOwner<
  T extends Pick<AppOrFileWegItem, "id" | "umid" | "path" | "relaunch">,
>(
  candidates: readonly T[],
  win: Pick<UserAppWindow, "process" | "relaunch">,
): T {
  // Tier 1: exact command + args + workingDir match.
  const exact = candidates.find((other) => itemMatchesWindowRelaunch(other, win, false));
  if (exact) return exact;

  // Tier 2: native window snapshots typically omit `workingDir`; match known command + args.
  if (win.relaunch && !normalizeWorkingDir(win.relaunch.workingDir)) {
    const byCmdAndArgs = candidates.find((other) => itemMatchesWindowRelaunch(other, win, true));
    if (byCmdAndArgs) return byCmdAndArgs;
  }

  // Tier 3: match window process executable path against explicit item command/path.
  const byPath = candidates.find((other) => itemMatchesWindowPath(other, win));
  if (byPath) return byPath;

  // Tier 4: prefer an unconstrained AppsFolder / default item over an unrelated explicit command.
  return candidates.find((other) => !other.relaunch) ?? candidates[0]!;
}

/**
 * Resolves the unique dock item that owns a running window among `allAppItems`.
 *
 * Keep in sync with `src/background/widgets/weg/cli.rs` (`find_window_owner`).
 */
export function findWindowOwner<
  T extends Pick<AppOrFileWegItem, "id" | "umid" | "path" | "relaunch">,
>(
  win: Pick<UserAppWindow, "umid" | "process" | "relaunch">,
  allAppItems: readonly T[],
): T | null {
  if (win.umid) {
    const umidCandidates = allAppItems.filter((other) => other.umid === win.umid);
    if (umidCandidates.length > 0) {
      return pickBestRelaunchOwner(umidCandidates, win);
    }
  }

  // Never let an item with a different non-empty UMID claim a window with `win.umid` via path
  // fallback (e.g. pinned PWA.A must not claim running PWA.B sharing the same browser executable).
  const pathCandidates = allAppItems.filter(
    (other) => (!win.umid || !other.umid) && itemMatchesWindowPath(other, win),
  );
  if (pathCandidates.length === 0) {
    return null;
  }
  return pickBestRelaunchOwner(pathCandidates, win);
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
    if (allAppItems) {
      return findWindowOwner(w, allAppItems)?.id === item.id;
    }

    if (w.umid) {
      if (item.umid) {
        return item.umid === w.umid;
      }
      return itemMatchesWindowPath(item, w);
    }

    return itemMatchesWindowPath(item, w);
  });
}

function mergeAppItems(existing: AppOrFileWegItem, duplicate: AppOrFileWegItem): AppOrFileWegItem {
  const existingHasUmid = Boolean(existing.umid);
  const duplicateHasUmid = Boolean(duplicate.umid);

  if (!existing.pinned && duplicate.pinned) {
    const keepLaunchTarget = isShortcutPath(duplicate.path) || Boolean(duplicate.relaunch);
    return {
      ...duplicate,
      umid: duplicateHasUmid || keepLaunchTarget ? duplicate.umid : existing.umid,
      preventPinning: existing.preventPinning && duplicate.preventPinning,
    };
  }

  const wasPinned = existing.pinned;
  const pinned = wasPinned || duplicate.pinned;
  // Only block unpinned running windows from injecting a UMID onto a custom pinned item;
  // two pinned copies of the same .lnk share identity and should carry the identifying UMID.
  const keepLaunchTarget = wasPinned &&
    !duplicate.pinned &&
    (isShortcutPath(existing.path) || Boolean(existing.relaunch));

  let umid = existing.umid;
  let displayName = existing.displayName;
  let path = existing.path;
  if (!existingHasUmid && duplicateHasUmid) {
    if (!keepLaunchTarget) {
      umid = duplicate.umid;
    }
    if (!wasPinned && duplicate.displayName) {
      displayName = duplicate.displayName;
    }
    if (!wasPinned && duplicate.path) {
      path = duplicate.path;
    }
  }

  // Only allow another pinned copy (never an unpinned running window) to backfill an empty
  // MSIX path or missing .lnk relaunch metadata on an already-pinned item.
  if (!path && (!wasPinned || duplicate.pinned) && duplicate.path) {
    path = duplicate.path;
  }

  let relaunch = existing.relaunch;
  if (!wasPinned && !relaunch) {
    relaunch = duplicate.relaunch;
  } else if (wasPinned && duplicate.pinned && !relaunch && duplicate.relaunch && isShortcutPath(path)) {
    relaunch = duplicate.relaunch;
  }

  return {
    ...existing,
    pinned,
    umid,
    displayName,
    path,
    relaunch,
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
      (candidate): candidate is AppOrFileWegItem => candidate.type === "AppOrFile" && isSameAppOrFile(candidate, item),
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
