<script lang="ts">
  import { type SysTrayIcon, SystrayIconAction } from "@seelen-ui/lib/types";
  import { convertFileSrc } from "@tauri-apps/api/core";
  import { invoke, SeelenCommand } from "@seelen-ui/lib";
  import { createSortable } from "@dnd-kit/svelte/sortable";
  import { FileIcon } from "libs/ui/svelte/components/Icon";
  import Icon from "libs/ui/svelte/components/Icon/Icon.svelte";
  import { t } from "libs/ui/svelte/utils/i18n";

  interface Props {
    item: SysTrayIcon;
    index: number;
    onRightClick?: (item: SysTrayIcon) => void;
    onPrimaryAction?: () => void;
  }

  let { item, index, onRightClick, onPrimaryAction }: Props = $props();

  const sortable = createSortable({
    get id() {
      return item.sessionId;
    },
    get index() {
      return index;
    },
  });

  function sendAction(id: string, action: SystrayIconAction) {
    invoke(SeelenCommand.SendSystemTrayIconAction, {
      id,
      action,
    });
  }

  function setPinned(id: string, promoted: boolean) {
    invoke(SeelenCommand.SetSystemTrayIconPromoted, {
      id,
      promoted,
    });
  }
</script>

<li
  {@attach sortable.attach}
  class="system-tray-entry"
  data-dragging={sortable.isDragging}
>
  <button
    class="system-tray-item"
    data-skin="transparent"
    data-blinking={item.isBlinking}
    data-tooltip={item.tooltip || undefined}
    onclick={(e) => {
      if (e.detail !== 2) {
        onPrimaryAction?.();
        sendAction(item.sessionId, SystrayIconAction.LeftClick);
      }
    }}
    ondblclick={(e) => {
      e.preventDefault();
      e.stopPropagation();
      onPrimaryAction?.();
      sendAction(item.sessionId, SystrayIconAction.LeftDoubleClick);
    }}
    onauxclick={(e) => {
      // `auxclick` is also fired for the right button, already handled by `oncontextmenu`
      if (e.button === 1) {
        onPrimaryAction?.();
        sendAction(item.sessionId, SystrayIconAction.MiddleClick);
      }
    }}
    oncontextmenu={(e) => {
      e.preventDefault();
      onRightClick?.(item);
      sendAction(item.sessionId, SystrayIconAction.RightClick);
    }}
    onmouseenter={() => {
      // invoke(SeelenCommand.SendSystemTrayIconAction, {
      //   id: item.sessionId,
      //   action: SystrayIconAction.HoverEnter,
      // });
    }}
    onmousemove={() => {
      // invoke(SeelenCommand.SendSystemTrayIconAction, {
      //   id: item.sessionId,
      //   action: SystrayIconAction.HoverMove,
      // });
    }}
    onmouseleave={() => {
      // invoke(SeelenCommand.SendSystemTrayIconAction, {
      //   id: item.sessionId,
      //   action: SystrayIconAction.HoverLeave,
      // });
    }}
  >
    <div class="system-tray-item-icon-box">
      {#if !!item.iconPath}
        {#if item.isGlyph}
          <!-- single color glyph drawn for the taskbar theme, tinted by the theme instead -->
          <span
            class="system-tray-item-icon system-tray-item-icon-glyph"
            style:--icon-url={`url("${convertFileSrc(item.iconPath)}?hash=${item.iconImageHash || "null"}")`}
          ></span>
        {:else}
          <img
            class="system-tray-item-icon"
            src={convertFileSrc(item.iconPath) + `?hash=${item.iconImageHash || "null"}`}
            alt=""
            draggable="false"
          />
        {/if}
      {:else}
        <FileIcon path={item.executablePath || undefined} class="system-tray-item-icon" />
      {/if}
    </div>

    <span class="system-tray-item-label">
      {item.tooltip || item.guid || `${item.windowHandle}::${item.uid}`}
    </span>
  </button>

  <button
    data-skin="transparent"
    class="system-tray-item-pin"
    disabled={!item.key}
    title={$t(item.isPromoted ? "unpin" : "pin")}
    aria-label={$t(item.isPromoted ? "unpin" : "pin")}
    onclick={() => setPinned(item.sessionId, !item.isPromoted)}
  >
    <Icon name={item.isPromoted ? "TbPinnedOff" : "TbPin"} />
  </button>
</li>
