import { invoke, SeelenCommand, SeelenEvent, subscribe } from "@seelen-ui/lib";
import type { SysTrayIcon } from "@seelen-ui/lib/types";
import { lazyRune } from "libs/ui/svelte/utils";
import { locale } from "libs/ui/svelte/utils/i18n";

const settings = lazyRune(() => invoke(SeelenCommand.StateGetSettings, { path: null }));
const trayItems = lazyRune<SysTrayIcon[]>(() => invoke(SeelenCommand.GetSystemTrayIcons));

// listen first, so a change emitted while the icons are fetched is not lost
await Promise.all([
  subscribe(SeelenEvent.StateSettingsChanged, settings.setByPayload),
  subscribe(SeelenEvent.SystemTrayChanged, trayItems.setByPayload),
]);
await Promise.all([settings.init(), trayItems.init(), locale.set("en")]);

$effect.root(() => {
  $effect(() => {
    locale.set(settings.value.language);
  });
});

class TrayState {
  get trayItems() {
    return trayItems.value;
  }
}

export const state = new TrayState();
