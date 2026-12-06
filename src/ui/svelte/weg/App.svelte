<script lang="ts">
  import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
  import { ZOrder } from "@seelen-ui/lib/types";
  import { onDestroy, onMount } from "svelte";
  import { debounce } from "lodash";
  import { shouldShowShellBar } from "libs/ui/svelte/utils/shellBarVisibility.ts";
  import Dock from "./components/Dock.svelte";
  import { clearDockPreviewHold } from "./state/hidden.svelte.ts";
  import { windowsState } from "./state/windows.svelte.ts";
  import { settingsState } from "./state/settings.svelte.ts";

  const showWidget = $derived(
    shouldShowShellBar(windowsState.isMonitorFullscreen, windowsState.focusedIsAppsMenu),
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
      if (showWidget && windowsState.focusedIsAppsMenu) {
        setWidgetVisibility.flush();
      }
    }
  });

  onMount(() => {
    Widget.self.ready({ show: false }).then(() => {
      settingsState.isReady = true;
    });
  });

  onDestroy(() => {
    setWidgetVisibility.cancel();
  });
</script>

<Dock />
