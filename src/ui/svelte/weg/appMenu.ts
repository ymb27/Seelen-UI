import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
import {
  type Alignment,
  type ContextMenu,
  type ContextMenuItem,
  JumpListCategoryKind,
  type UserAppWindow,
  type WidgetId,
  type WindowIdentity,
} from "@seelen-ui/lib/types";
import { convertFileSrc } from "@tauri-apps/api/core";
import type { AppOrFileWegItem } from "./types.ts";
import { dockStateActions } from "./state/items.svelte.ts";
import { fullSettings } from "./state/settings.svelte.ts";
import { jumpListsState } from "./state/jumpLists.ts";
import { iconPackManager } from "libs/ui/svelte/components/Icon/index.ts";
import { prefersDarkColorScheme } from "libs/ui/svelte/runes/DarkMode.svelte.ts";
import { trayState } from "./state/getters.svelte.ts";
import { getEndTaskTargets } from "./endTask.ts";
import { resolveLaunchRequest } from "./state/dockItems.ts";

const identifier = crypto.randomUUID();
const onAppMenuClick = "weg::app_menu_click";

interface MenuArgs {
  t: (key: string) => string;
  item: AppOrFileWegItem;
  windows: UserAppWindow[];
  alignX?: Alignment;
  alignY?: Alignment;
}

type OpenMenu = MenuArgs & { targets: WindowIdentity[] };
let current: OpenMenu | null = null;

Widget.self.webview.listen(onAppMenuClick, ({ payload }) => {
  const { key, value } = payload as { key: string; value?: string };
  if (!current) return;
  const args = current;
  const { item, windows } = args;

  if (key === "unpin") {
    if (windows.length) {
      dockStateActions.unpinApp(item.id);
    } else {
      dockStateActions.remove(item.id);
    }
  } else if (key === "pin") {
    dockStateActions.pinApp(item.id);
  } else if (key === "run") {
    launchItem(item, false);
  } else if (key === "open_location") {
    invoke(SeelenCommand.SelectFileOnExplorer, { path: item.path });
  } else if (key === "run_as") {
    launchItem(item, true);
  } else if (key === "copy_hwnd") {
    navigator.clipboard.writeText(JSON.stringify(windows.map((w) => w.id.split("_")[0])));
  } else if (key === "close") {
    windows.forEach((w) => invoke(SeelenCommand.WegCloseApp, { id: w.id }));
  } else if (key === "kill") {
    for (const id of args.targets) {
      invoke(SeelenCommand.WegKillApp, { id }).catch(console.error);
    }
  } else if (key === "edit_app_icon") {
    const entry = iconPackManager.value.getIconEntry({ path: item.path, umid: item.umid });
    invoke(SeelenCommand.TriggerWidget, {
      payload: {
        id: "@seelen/icon-editor" as WidgetId,
        customArgs: { entry },
      },
    });
  } else if (key === "jump_list_launch") {
    invoke(SeelenCommand.LaunchJumpListEntry, { entryId: value! }).catch(console.error);
  } else if (key === "jump_list_remove") {
    invoke(SeelenCommand.RemoveJumpListEntry, { entryId: value! })
      .then(() => refreshOpenMenu(args))
      .catch(console.error);
  } else if (key === "jump_list_pin" || key === "jump_list_unpin") {
    invoke(SeelenCommand.SetJumpListEntryPinned, {
      entryId: value!,
      pinned: key === "jump_list_pin",
    })
      .then(() => refreshOpenMenu(args))
      .catch(console.error);
  }
});

/** Secondary actions keep the menu open: trigger it again once its Jump List is reloaded. */
async function refreshOpenMenu(args: MenuArgs) {
  await jumpListsState.reload(args.item);
  if (current === args) openUserApplicationContextMenu(args);
}

export function openUserApplicationContextMenu(args: MenuArgs) {
  const targets = fullSettings.value.byWidget["@seelen/weg"].showEndTask
    ? getEndTaskTargets(args.item, args.windows, trayState.icons)
    : [];
  current = { ...args, targets };
  invoke(SeelenCommand.TriggerContextMenu, {
    menu: buildUserApplicationContextMenu(current),
    forwardTo: null,
  }).catch(console.error);
}

function buildUserApplicationContextMenu({ t, item, windows, alignX, alignY, targets }: OpenMenu): ContextMenu {
  const items: ContextMenuItem[] = [];

  for (const category of jumpListsState.get(item)?.categories ?? []) {
    if (!category.items.length) continue;
    items.push({ type: "Header", label: category.title || t(JUMP_LIST_LABELS[category.kind]) });
    for (const entry of category.items) {
      items.push({
        type: "Item",
        key: "jump_list_launch",
        value: entry.id,
        icon: entry.iconPath ? convertFileSrc(entry.iconPath) : JUMP_LIST_ICONS[category.kind],
        label: entry.title,
        tooltip: entry.description || entry.targetPath || entry.title,
        callbackEvent: onAppMenuClick,
        // like the native taskbar: every destination can be pinned / unpinned, tasks can't
        secondaryAction: category.kind !== JumpListCategoryKind.Tasks
          ? category.kind === JumpListCategoryKind.Pinned
            ? {
              key: "jump_list_unpin",
              value: entry.id,
              icon: "RiUnpinLine",
              tooltip: t("app_menu.jump_list_unpin"),
              callbackEvent: onAppMenuClick,
            }
            : {
              key: "jump_list_pin",
              value: entry.id,
              icon: "RiPushpinLine",
              tooltip: t("app_menu.jump_list_pin"),
              callbackEvent: onAppMenuClick,
            }
          : null,
      });
    }
  }
  if (items.length) {
    items.push({ type: "Separator" });
  }

  if (!item.preventPinning) {
    if (item.pinned) {
      items.push({
        type: "Item",
        key: "unpin",
        icon: "RiUnpinLine",
        label: t("app_menu.unpin"),
        callbackEvent: onAppMenuClick,
      });
    } else {
      items.push({
        type: "Item",
        key: "pin",
        icon: "RiPushpinLine",
        label: t("app_menu.pin"),
        callbackEvent: onAppMenuClick,
      });
    }
    items.push({ type: "Separator" });
  }

  const foundIcon = iconPackManager.value.getIcon({ path: item.path, umid: item.umid });
  const iconSrc = (prefersDarkColorScheme.value ? foundIcon?.dark : foundIcon?.light) || foundIcon?.base;

  items.push(
    {
      type: "Item",
      key: "run",
      icon: iconSrc ?? "IoOpenOutline",
      label: item.displayName,
      callbackEvent: onAppMenuClick,
    },
    {
      type: "Item",
      key: "run_as",
      icon: "MdOutlineAdminPanelSettings",
      label: t("app_menu.run_as"),
      callbackEvent: onAppMenuClick,
    },
    {
      type: "Item",
      key: "open_location",
      icon: "MdOutlineMyLocation",
      label: t("app_menu.open_file_location"),
      callbackEvent: onAppMenuClick,
    },
    {
      type: "Item",
      key: "edit_app_icon",
      icon: "RiEditBoxLine",
      label: t("app_menu.edit_app_icon"),
      callbackEvent: onAppMenuClick,
    },
  );

  if (windows.length) {
    items.push({ type: "Separator" });

    if (fullSettings.value.devTools) {
      items.push({
        type: "Item",
        key: "copy_hwnd",
        icon: "AiOutlineCopy",
        label: t("app_menu.copy_handles"),
        callbackEvent: onAppMenuClick,
      });
    }

    items.push({
      type: "Item",
      key: "close",
      icon: "BiWindowClose",
      label: windows.length > 1 ? t("app_menu.close_multiple") : t("app_menu.close"),
      callbackEvent: onAppMenuClick,
      danger: true,
    });
  }

  if (targets.length) {
    if (!windows.length) items.push({ type: "Separator" });
    items.push({
      type: "Item",
      key: "kill",
      icon: "MdOutlineDangerous",
      label: targets.length > 1 ? t("app_menu.kill_multiple") : t("app_menu.kill"),
      callbackEvent: onAppMenuClick,
      danger: true,
    });
  }

  return { identifier, items, alignX, alignY };
}

const JUMP_LIST_LABELS: Record<JumpListCategoryKind, string> = {
  [JumpListCategoryKind.Pinned]: "app_menu.jump_list_pinned",
  [JumpListCategoryKind.Recent]: "app_menu.jump_list_recent",
  [JumpListCategoryKind.Frequent]: "app_menu.jump_list_frequent",
  [JumpListCategoryKind.Tasks]: "app_menu.jump_list_tasks",
  [JumpListCategoryKind.Custom]: "app_menu.jump_list_tasks",
};

const JUMP_LIST_ICONS: Record<JumpListCategoryKind, string> = {
  [JumpListCategoryKind.Pinned]: "RiPushpinLine",
  [JumpListCategoryKind.Recent]: "IoTimeOutline",
  [JumpListCategoryKind.Frequent]: "IoTimeOutline",
  [JumpListCategoryKind.Tasks]: "IoFlashOutline",
  [JumpListCategoryKind.Custom]: "IoDocumentOutline",
};

export function launchItem(item: AppOrFileWegItem, elevated: boolean) {
  return invoke(SeelenCommand.Run, resolveLaunchRequest(item, elevated));
}
