import { webviewInfo } from "./_tauri";
import { emitTo, listen } from "@tauri-apps/api/event";

// important in case of unexpected crash like Out of Memory
listen<number | null>(
  "internal::liveness-ping",
  (event) => {
    emitTo(webviewInfo.rawLabel, "internal::liveness-pong", event.payload ?? null);
  },
  {
    target: {
      kind: "WebviewWindow",
      label: webviewInfo.rawLabel,
    },
  },
);
