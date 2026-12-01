import type { UserAppWindow } from "@seelen-ui/lib/types";
import type { AppOrFileWegItem } from "../types.ts";
import { itemMatchesWindowPath, normalizeAppPath } from "./dockItems.ts";

export class AppWindowsIndex {
  private readonly byUmid = new Map<string, UserAppWindow[]>();
  private readonly byPath = new Map<string, UserAppWindow[]>();
  private readonly byAnyPath = new Map<string, UserAppWindow[]>();
  private readonly sourceOrder = new Map<string, number>();
  private readonly matches = new WeakMap<AppOrFileWegItem, UserAppWindow[]>();

  constructor(windows: UserAppWindow[]) {
    for (const [index, window] of windows.entries()) {
      this.sourceOrder.set(window.id, index);
      const path = normalizeAppPath(window.process.path);
      if (path) {
        AppWindowsIndex.add(this.byAnyPath, path, window);
      }
      if (window.umid) {
        AppWindowsIndex.add(this.byUmid, window.umid, window);
        continue;
      }
      if (path) AppWindowsIndex.add(this.byPath, path, window);
    }
  }

  get(item: AppOrFileWegItem, allAppItems?: readonly AppOrFileWegItem[]): UserAppWindow[] {
    if (!allAppItems) {
      const cached = this.matches.get(item);
      if (cached) return cached;
    }

    const windows: UserAppWindow[] = [];
    if (item.umid) {
      windows.push(...(this.byUmid.get(item.umid) ?? []));
      for (const path of [item.relaunch?.command, item.path]) {
        const normalized = normalizeAppPath(path);
        if (!normalized) continue;
        for (const w of this.byPath.get(normalized) ?? []) {
          if (allAppItems) {
            const owner = allAppItems.find((other) => itemMatchesWindowPath(other, w));
            if (owner && owner.id !== item.id) continue;
          }
          windows.push(w);
        }
      }
    } else {
      for (const path of [item.relaunch?.command, item.path]) {
        const normalized = normalizeAppPath(path);
        if (!normalized) continue;
        for (const w of this.byAnyPath.get(normalized) ?? []) {
          if (w.umid) {
            if (allAppItems?.some((other) => other.umid === w.umid)) continue;
          } else if (allAppItems) {
            const owner = allAppItems.find((other) => itemMatchesWindowPath(other, w));
            if (owner && owner.id !== item.id) continue;
          }
          windows.push(w);
        }
      }
    }

    const uniqueWindows = [...new Map(windows.map((window) => [window.id, window])).values()]
      .sort((a, b) => this.sourceOrder.get(a.id)! - this.sourceOrder.get(b.id)!);
    if (!allAppItems) {
      this.matches.set(item, uniqueWindows);
    }
    return uniqueWindows;
  }

  private static add(
    index: Map<string, UserAppWindow[]>,
    key: string,
    window: UserAppWindow,
  ): void {
    const windows = index.get(key);
    if (windows) windows.push(window);
    else index.set(key, [window]);
  }
}
