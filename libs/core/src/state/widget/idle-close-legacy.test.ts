import { deepStrictEqual as assertEquals, ok as assert } from "node:assert/strict";
import { test } from "node:test";
import { type Widget as WidgetDefinition, WidgetPreset } from "@seelen-ui/types";

const callbacks: Array<(event: { payload: unknown }) => void> = [];
let triggerWidget: typeof callbacks[number] | undefined;
const invokedCommands: string[] = [];
const dataset: Record<string, string> = {};

const testWindow = {
  metadata: {
    currentWindow: { label: "tooltip-test" },
    currentWebview: { label: "QHNlZWxlbi90b29sdGlw" },
  },
  transformCallback(callback: (event: { payload: unknown }) => void): number {
    return callbacks.push(callback) - 1;
  },
  invoke(command: string, args?: Record<string, unknown>): unknown {
    invokedCommands.push(command);
    if (command === "plugin:event|listen") {
      if (args?.event === "widget::triggered") {
        triggerWidget = callbacks[Number(args.handler)];
      }
      return Promise.resolve(0);
    }
    if (command === "plugin:window|is_visible") return Promise.resolve(false);
    if (command === "plugin:window|outer_size") return Promise.resolve({ width: 120, height: 32 });
    if (command === "plugin:window|outer_position") return Promise.resolve({ x: 0, y: 0 });
    if (
      command === "plugin:window|show" ||
      command === "plugin:window|hide" ||
      command === "plugin:window|close"
    ) {
      return Promise.resolve();
    }
    if (command === "get_self_window_handle") return Promise.resolve("43");
    if (command === "state_get_performance_mode") return Promise.resolve("Disabled");
    if (command === "get_connected_monitors") {
      return Promise.resolve([{ rect: { left: 0, top: 0, right: 1920, bottom: 1080 }, isPrimary: true }]);
    }
    if (["set_current_widget_status", "set_self_position"].includes(command)) {
      return Promise.resolve();
    }
    throw new Error(`Unexpected command: ${command}`);
  },
};

Object.assign(globalThis, {
  window: { __TAURI_INTERNALS__: testWindow, devicePixelRatio: 1 },
  document: {
    body: {},
    visibilityState: "visible",
    getAnimations: () => [],
    documentElement: {
      dataset,
      toggleAttribute(name: string, present: boolean): void {
        if (name !== "data-widget-hidden") return;
        if (present) dataset.widgetHidden = "";
        else delete dataset.widgetHidden;
      },
    },
  },
  getComputedStyle: () => ({ opacity: "0" }),
  requestAnimationFrame: (callback: () => void) => {
    callback();
    return 0;
  },
  cancelAnimationFrame: () => {},
});

const { Widget } = await import("./mod.ts");
const channel = {
  subscribe(): Promise<() => void> {
    return Promise.resolve(() => {});
  },
};
(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("@seelen-ui/lib/events-channel")] = channel;

const wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

test("non-opt-in overlay widget keeps legacy window.close and ignores repeated hide triggers", async () => {
  globalThis.__SLU_WIDGET = {
    id: "@seelen/tooltip",
    preset: WidgetPreset.Overlay,
    lazy: true,
  } as WidgetDefinition;

  const widget = Widget.self;
  await widget.init({
    useThemes: false,
    disableCssAnimations: true,
    hideOnFocusLoss: false,
    closeOnHide: true,
    closeOnHideDelayMs: 40,
  });
  await widget.ready();

  // Mirror tooltip/state.svelte.ts registering an onTrigger listener that handles `{ show: false }`.
  widget.onTrigger(() => {});

  // Non-arbitrated legacy lazy widgets must NOT close automatically after ready() without hide().
  invokedCommands.length = 0;
  await wait(70);
  assert(
    !invokedCommands.includes("plugin:window|close"),
    "non-opt-in lazy widget must not close on ready() before hide() is ever called",
  );
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
  );

  invokedCommands.length = 0;
  await widget.hide();
  await wait(10);
  // Repeated `{ show: false }` trigger like tooltip emits on pointerleave must NOT cancel scheduled close.
  assert(triggerWidget);
  triggerWidget({ payload: { customArgs: { show: false } } });
  await wait(70);

  assert(invokedCommands.includes("plugin:window|close"), "non-opt-in widget must preserve window.close");
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
  );
});

declare global {
  var __SLU_WIDGET: WidgetDefinition;
  var __SLU_WIDGET_INSTANCE: ReturnType<typeof Widget.getCurrent> | undefined;
}
