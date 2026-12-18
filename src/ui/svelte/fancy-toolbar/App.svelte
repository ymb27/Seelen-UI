<script lang="ts">
  import { invoke, SeelenCommand, Widget } from "@seelen-ui/lib";
  import { ZOrder } from "@seelen-ui/lib/types";
  import { onDestroy, onMount } from "svelte";
  import { debounce } from "lodash";
  import { shouldShowShellBar } from "libs/ui/svelte/utils/shellBarVisibility.ts";
  import Toolbar from "./components/Toolbar.svelte";
  import { windowsState } from "./state/windows.svelte.ts";
  import { settingsState } from "./state/settings.svelte.ts";

  const showWidget = $derived(
    shouldShowShellBar(windowsState.isMonitorFullscreen, windowsState.revealedByShellFocus),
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
    if (settingsState.isReady) {
      setWidgetVisibility(showWidget);
      if (showWidget && windowsState.revealedByShellFocus) {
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

<Toolbar />
