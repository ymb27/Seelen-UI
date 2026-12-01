<script lang="ts">
  import { state as gState } from "./state.svelte";
  import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
  import { DragDropProvider } from "@dnd-kit/svelte";
  import { move } from "@dnd-kit/helpers";
  import { onDestroy, onMount, untrack } from "svelte";
  import { createDragDropManager } from "libs/ui/dnd.ts";
  import { t } from "libs/ui/svelte/utils/i18n";
  import TrayEntry from "./TrayEntry.svelte";
  import { getTrayViewIcons } from "./trayView.ts";

  const widget = Widget.getCurrent();
  $effect(() => {
    widget.ready();
  });

  let showPinned = $state(false);
  const items = $derived(getTrayViewIcons(gState.trayItems, showPinned));
  onMount(() => widget.onVisibilityChange((visible) => {
    if (!visible) {
      showPinned = false;
    }
  }));

  // Workaround for https://github.com/clauderic/dnd-kit/issues/2112
  const manager = createDragDropManager();
  onDestroy(() => manager.destroy());

  // svelte-ignore state_referenced_locally
  let itemsSnapshot = $state.raw(items);
  // svelte-ignore state_referenced_locally
  let snapshotIds = items.map((item) => item.sessionId);
  $effect(() => {
    const ids = items.map((item) => item.sessionId);
    const sameIcons = ids.length === snapshotIds.length && ids.every((id, i) => id === snapshotIds[i]);
    snapshotIds = ids;

    if (sameIcons) {
      // only the data of the icons changed (tooltip, image...), refresh them keeping the
      // order of the drag in progress instead of cancelling it
      const byId = new Map(items.map((item) => [item.sessionId, item]));
      itemsSnapshot = untrack(() => itemsSnapshot).map((item) => byId.get(item.sessionId) ?? item);
      return;
    }

    manager.actions.stop({ canceled: true });
    itemsSnapshot = items;
  });

  function handleDragOver(event: any) {
    const currentKeys = itemsSnapshot.map((item) => item.sessionId);
    const newKeys = move(currentKeys, event);
    if (newKeys === currentKeys) {
      return;
    }
    const byKey = new Map(itemsSnapshot.map((item) => [item.sessionId, item]));
    itemsSnapshot = newKeys.map((key) => byKey.get(key)!);
  }

  function handleDragEnd(event: any) {
    if (event.canceled) {
      itemsSnapshot = items;
      return;
    }
    const currentKeys = items.map((item) => item.sessionId);
    const newKeys = itemsSnapshot.map((item) => item.sessionId);
    if (newKeys.every((key, i) => key === currentKeys[i])) {
      return;
    }
    invoke(SeelenCommand.SetSystemTrayIconsOrder, { ids: newKeys });
  }
</script>

<div
  class={["slu-std-popover", "system-tray"]}
  role="region"
  aria-label={$t("title")}
>
  <DragDropProvider {manager} onDragOver={handleDragOver} onDragEnd={handleDragEnd}>
    {#each itemsSnapshot as item, index (item.sessionId)}
      <TrayEntry {item} {index} />
    {:else}
      <p class="system-tray-empty" role="status">{$t(showPinned ? "no_pinned_icons" : "no_hidden_icons")}</p>
    {/each}
  </DragDropProvider>
  <button
    class="system-tray-view-toggle"
    data-skin="transparent"
    onclick={() => (showPinned = !showPinned)}
  >
    {$t(showPinned ? "show_hidden" : "manage_pins")}
  </button>
</div>
