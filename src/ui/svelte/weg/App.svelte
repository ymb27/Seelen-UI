<script lang="ts">
  import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
  import { ZOrder } from "@seelen-ui/lib/types";
  import { onDestroy, onMount } from "svelte";
  import { debounce } from "lodash";
  import { shouldShowShellBar } from "libs/ui/svelte/utils/shellBarVisibility.ts";
  import Dock from "./components/Dock.svelte";
  import { clearDockPreviewHold, dismissDockShortcutReveal, dockRevealedByShortcut } from "./state/hidden.svelte.ts";
  import { windowsState } from "./state/windows.svelte.ts";
  import { settingsState } from "./state/settings.svelte.ts";

  const showWidget = $derived(
    shouldShowShellBar(
      windowsState.isMonitorFullscreen,
      windowsState.focusedIsAppsMenu || dockRevealedByShortcut.value,
    ),
  );
  const setWidgetVisibility = debounce(async (value: boolean) => {
    if (value) {
      await Widget.self.show();
      if (Widget.self.visible) {
        await invoke(SeelenCommand.SetSelfZOrder, { zOrder: ZOrder.TopMost }).catch(() => {});
      }
    } else {
      await Widget.self.hide();
    }
  }, 100);

  $effect(() => {
    if (!showWidget) {
      clearDockPreviewHold();
    }
    if (settingsState.isReady) {
      setWidgetVisibility(showWidget);
      if (showWidget && (windowsState.focusedIsAppsMenu || dockRevealedByShortcut.value)) {
        setWidgetVisibility.flush();
      }
    }
  });

  function onKeyDown(e: KeyboardEvent) {
    if (e.key === "Escape" && dockRevealedByShortcut.value) {
      e.preventDefault();
      dismissDockShortcutReveal({ restoreFocus: true, immediateHide: true });
    }
  }

  onMount(() => {
    Widget.self.ready({ show: false }).then(() => {
      settingsState.isReady = true;
    });
  });

  onDestroy(() => {
    setWidgetVisibility.cancel();
  });
</script>

<svelte:window onkeydown={onKeyDown} />
<Dock />
