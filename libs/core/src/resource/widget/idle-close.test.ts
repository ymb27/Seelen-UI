import { deepStrictEqual as assertEquals, ok as assert } from "node:assert/strict";
import { test } from "node:test";
import { type Widget as WidgetDefinition, WidgetPreset } from "@seelen-ui/types";

const callbacks = new Map<number, (event: { payload: unknown }) => void>();
let nextCallbackId = 1;
let nextEventId = 1;
const tauriEventListeners: Record<string, Record<string, { target: unknown; handlerId: number }>> = Object.create(null);
let registeredDocumentId: string | undefined;
let triggerListenAttempts = 0;
let failFirstTriggerListen = true;
const triggerListenRejectDelayMs = 20;
const triggerListenResolveDelayMs = 30;
const invokedCommands: string[] = [];
const idleCloseArgs: Array<Record<string, unknown> | undefined> = [];
const completedAt = (index: number): number => Number(idleCloseArgs[index]?.completedTriggers);
const inhibitArgs: Array<Record<string, unknown> | undefined> = [];
const dataset: Record<string, string> = {};
let nextIdleCloseResults: boolean[] = [true];
let nextInhibitResults: boolean[] = [];
let statefulArbiterMode = false;
let backendReadyDocId: string | null = null;
let backendInhibited = false;
let backendInhibitSeq = 0;
let failNextInhibitFalse = false;

const testWindow = {
  metadata: {
    currentWindow: { label: "calendar-test" },
    currentWebview: { label: "QHNlZWxlbi9jYWxlbmRhci1wb3B1cA" },
  },
  callbacks,
  transformCallback(callback: (event: { payload: unknown }) => void): number {
    const id = nextCallbackId++;
    callbacks.set(id, callback);
    return id;
  },
  runCallback(id: number, data: { payload: unknown }): void {
    callbacks.get(id)?.(data);
  },
  invoke(command: string, args?: Record<string, unknown>): unknown {
    invokedCommands.push(command);
    if (command === "plugin:event|listen") {
      const eventName = String(args?.event ?? "");
      if (eventName === "widget::triggered") {
        triggerListenAttempts++;
        if (failFirstTriggerListen) {
          failFirstTriggerListen = false;
          // Reject asynchronously AFTER `widget.ready()` has already joined the in-flight promise.
          return new Promise((_, reject) => {
            setTimeout(
              () => reject(new Error("delayed transient listen install failure")),
              triggerListenRejectDelayMs,
            );
          });
        }
        return new Promise((resolve) => {
          setTimeout(() => {
            if (!tauriEventListeners[eventName]) {
              tauriEventListeners[eventName] = Object.create(null);
            }
            const eventId = nextEventId++;
            // Mirror Tauri 2.12.0 `listen_js_script`: defines a non-enumerable property on the event map.
            Object.defineProperty(tauriEventListeners[eventName], String(eventId), {
              value: { target: args?.target ?? { kind: "Any" }, handlerId: Number(args?.handler) },
              configurable: true,
            });
            resolve(eventId);
          }, triggerListenResolveDelayMs);
        });
      }
      if (!tauriEventListeners[eventName]) {
        tauriEventListeners[eventName] = Object.create(null);
      }
      const eventId = nextEventId++;
      Object.defineProperty(tauriEventListeners[eventName], String(eventId), {
        value: { target: args?.target ?? { kind: "Any" }, handlerId: Number(args?.handler) },
        configurable: true,
      });
      return Promise.resolve(eventId);
    }
    if (command === "mark_widget_ready_with_document") {
      registeredDocumentId = String(args?.documentId ?? "");
      backendReadyDocId = registeredDocumentId;
      backendInhibited = false;
      backendInhibitSeq = 0;
      return Promise.resolve();
    }
    if (command === "plugin:window|is_visible") return Promise.resolve(false);
    if (command === "plugin:window|outer_size") return Promise.resolve({ width: 320, height: 320 });
    if (command === "plugin:window|outer_position") return Promise.resolve({ x: 0, y: 0 });
    if (
      command === "plugin:window|show" ||
      command === "plugin:window|hide" ||
      command === "plugin:window|close"
    ) {
      return Promise.resolve();
    }
    if (command === "plugin:window|set_focusable" || command === "plugin:window|set_resizable") {
      return Promise.resolve();
    }
    if (command === "set_idle_close_inhibited") {
      inhibitArgs.push(args);
      if (statefulArbiterMode) {
        const docId = String(args?.documentId ?? "");
        const inhibited = Boolean(args?.inhibited);
        const seq = Number(args?.seq ?? 0);
        if (!inhibited && failNextInhibitFalse) {
          failNextInhibitFalse = false;
          return Promise.reject(new Error("simulated lost release confirmation"));
        }
        if (backendReadyDocId !== docId) {
          return Promise.resolve(false);
        }
        if (seq < backendInhibitSeq) {
          return Promise.resolve(false);
        }
        backendInhibitSeq = seq;
        backendInhibited = inhibited;
        return Promise.resolve(true);
      }
      return Promise.resolve(nextInhibitResults.length > 0 ? nextInhibitResults.shift()! : true);
    }
    if (command === "request_idle_close") {
      idleCloseArgs.push(args);
      if (statefulArbiterMode) {
        const docId = args?.documentId ? String(args.documentId) : null;
        const seq = args?.inhibitSeq == null ? null : Number(args.inhibitSeq);
        if (docId !== backendReadyDocId) {
          return Promise.resolve(false);
        }
        if (backendInhibited || (seq !== null && seq !== backendInhibitSeq)) {
          return Promise.resolve(false);
        }
        return Promise.resolve(true);
      }
      return Promise.resolve(nextIdleCloseResults.shift() ?? true);
    }
    if (command === "get_self_window_handle") return Promise.resolve("42");
    if (command === "state_get_performance_mode") return Promise.resolve("Disabled");
    if (command === "get_connected_monitors") {
      return Promise.resolve([{ rect: { left: 0, top: 0, right: 1920, bottom: 1080 }, isPrimary: true }]);
    }
    if (["request_focus", "set_current_widget_status", "set_self_position"].includes(command)) {
      return Promise.resolve();
    }
    throw new Error(`Unexpected command: ${command}`);
  },
};

Object.assign(globalThis, {
  window: {
    __TAURI_INTERNALS__: testWindow,
    __internal_unstable_listeners_object_id__: tauriEventListeners,
    devicePixelRatio: 1,
  },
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
const { invoke: coreInvoke, SeelenCommand: CoreSeelenCommand } = await import("../../handlers/mod.ts");

// Compile-time backward-compatibility guard: legacy 2-field RequestIdleClose calls without
// `inhibitSeq` must continue to type-check without TS2345.
const _legacyTwoFieldRequestIdleCloseCheck = (
  completedTriggers: number | null,
  documentId: string | null,
): Promise<boolean> =>
  coreInvoke(CoreSeelenCommand.RequestIdleClose, {
    completedTriggers,
    documentId,
  });
void _legacyTwoFieldRequestIdleCloseCheck;
const channel = {
  subscribe(): Promise<() => void> {
    return Promise.resolve(() => {});
  },
};
(globalThis as unknown as Record<symbol, unknown>)[Symbol.for("@seelen-ui/lib/events-channel")] = channel;

const wait = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

test("opt-in arbitrated idle close retries on decline and serializes consecutive cold clicks", async () => {
  globalThis.__SLU_WIDGET_INSTANCE = undefined;
  globalThis.__SLU_WIDGET = {
    id: "@seelen/calendar-popup",
    preset: WidgetPreset.Popup,
    lazy: true,
  } as WidgetDefinition;

  const widget = Widget.self;
  await widget.init({
    useThemes: false,
    disableCssAnimations: true,
    hideOnFocusLoss: false,
    closeOnHide: true,
    closeOnHideDelayMs: 60,
    arbitratedIdleClose: true,
  });

  // First `plugin:event|listen` during init is still in-flight when `widget.ready()` begins and
  // rejects AFTER 20ms; a SINGLE `widget.ready()` call must perform one bounded retry, wait for
  // the 30ms delayed install, and never emit `mark_widget_ready_with_document` prematurely.
  const readyPromise = widget.ready();
  await wait(30);
  assert(
    !invokedCommands.includes("mark_widget_ready_with_document"),
    "Ready must not be published before retried widget::triggered listener finishes installing",
  );
  await readyPromise;

  // Document identity + Ready must be sent via ONE single atomic IPC after retry succeeded.
  assertEquals(triggerListenAttempts, 2, "failed listen install must retry cleanly before Ready");
  assert(registeredDocumentId && registeredDocumentId.length > 0);
  assertEquals(globalThis.__SLU_ACTIVE_DOC_ID, registeredDocumentId);
  assert(invokedCommands.includes("mark_widget_ready_with_document"));
  assert(!invokedCommands.includes("set_current_widget_status"));
  assert(!invokedCommands.includes("register_idle_close_document"));

  const webviewLabel = testWindow.metadata.currentWebview.label;
  // Mirrors Rust `encode_trigger_eval_script` single-path Tauri 2.12.0 instance eval dispatcher.
  const runInstanceEval = (p: Record<string, unknown>, d: string | null, event = "widget::triggered"): void => {
    if (d !== null && globalThis.__SLU_ACTIVE_DOC_ID !== d) return;
    const w = globalThis.window as unknown as Record<string, unknown>;
    const r = w["__internal_unstable_listeners_object_id__"] as
      | Record<string, Record<string, { target?: { kind?: string; label?: string }; handlerId: number }>>
      | undefined;
    const m = r && r[event];
    const i = w.__TAURI_INTERNALS__ as typeof testWindow | undefined;
    if (!m || !i || typeof i.runCallback !== "function") return;
    for (const k of Object.getOwnPropertyNames(m)) {
      const l = m[k];
      if (!l || !l.target || typeof l.target !== "object") continue;
      const t = l.target;
      const ok = t.kind === "Any" ||
        ((t.kind === "Window" ||
          t.kind === "Webview" ||
          t.kind === "WebviewWindow" ||
          t.kind === "AnyLabel") &&
          t.label === webviewLabel);
      if (!ok) continue;
      if (i.callbacks && !i.callbacks.has(l.handlerId)) continue;
      i.runCallback(l.handlerId, { payload: p });
    }
  };

  // 0. Hidden-reload case: `ready()` while hidden (no click, no `hide()`) arms TTL and fires `request_idle_close`.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  nextIdleCloseResults = [true];
  await wait(90);
  assertEquals(
    idleCloseArgs,
    [{ completedTriggers: 0, documentId: registeredDocumentId, inhibitSeq: 0 }],
    "hidden lazy widget after ready() (e.g. session-unlock reload) must arm TTL and request close",
  );

  // 0b. First cold-start drained click right after Ready opens the popup and records completedTriggers=1.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  nextIdleCloseResults = [true];
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  await wait(20);
  assertEquals(widget.visible, true, "first drained cold-start click must open popup");
  await widget.hide();
  await wait(90);
  assertEquals(idleCloseArgs, [
    { completedTriggers: 1, documentId: registeredDocumentId, inhibitSeq: 0 },
  ]);

  // 1. Declined first request_idle_close reschedules automatically until approved, sending exact completedTriggers + documentId.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  nextIdleCloseResults = [false, true];
  await widget.hide();
  await wait(170);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close").length,
    2,
    "expected retry after initial false response",
  );
  assertEquals(idleCloseArgs, [
    { completedTriggers: 1, documentId: registeredDocumentId, inhibitSeq: 0 },
    { completedTriggers: 1, documentId: registeredDocumentId, inhibitSeq: 1 },
  ]);
  assert(!invokedCommands.includes("plugin:window|close"), "opt-in popup must not call bare window.close");

  // 2. Stale document trigger is ignored; two matching clicks serialize strictly into show -> hide and report completedTriggers=3.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  nextIdleCloseResults = [true];
  runInstanceEval({ source: "Click" }, "stale-previous-document");
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  await wait(90);
  const visOps = invokedCommands.filter(
    (cmd) => cmd === "plugin:window|show" || cmd === "plugin:window|hide",
  );
  assertEquals(visOps, ["plugin:window|show", "plugin:window|hide"]);
  assertEquals(widget.visible, false);
  assertEquals(idleCloseArgs, [
    { completedTriggers: 3, documentId: registeredDocumentId, inhibitSeq: 1 },
  ]);

  // 3. Incoming open trigger before TTL cancels the pending idle close.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  await widget.hide();
  await wait(15);
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  await wait(90);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
  );
  assertEquals(widget.visible, true);

  // 4. Single-path Tauri target matching:
  //    - Current SDK + a second SDK bundle on the same page BOTH receive 1 call (never shadowed to 0).
  //    - Direct `Any` listener receives 1 call.
  //    - `App`-only listener and foreign-label listener receive 0 calls.
  //    - Unlistened callback receives 0 calls.
  let sdk1Count = 0;
  let sdk2Count = 0;
  let anyCount = 0;
  let appOnlyCount = 0;
  let otherLabelCount = 0;
  let unlistenedCount = 0;

  const unsubSdk1 = widget.onTrigger(() => {
    sdk1Count++;
  });
  const sdk2HandlerId = testWindow.transformCallback(() => {
    sdk2Count++;
  });
  const anyHandlerId = testWindow.transformCallback(() => {
    anyCount++;
  });
  const appHandlerId = testWindow.transformCallback(() => {
    appOnlyCount++;
  });
  const otherLabelHandlerId = testWindow.transformCallback(() => {
    otherLabelCount++;
  });
  const unlistenedHandlerId = testWindow.transformCallback(() => {
    unlistenedCount++;
  });

  Object.defineProperty(tauriEventListeners["widget::triggered"], "901", {
    value: { target: { kind: "Webview", label: webviewLabel }, handlerId: sdk2HandlerId },
    configurable: true,
  });
  Object.defineProperty(tauriEventListeners["widget::triggered"], "902", {
    value: { target: { kind: "Any" }, handlerId: anyHandlerId },
    configurable: true,
  });
  Object.defineProperty(tauriEventListeners["widget::triggered"], "903", {
    value: { target: { kind: "App" }, handlerId: appHandlerId },
    configurable: true,
  });
  Object.defineProperty(tauriEventListeners["widget::triggered"], "904", {
    value: { target: { kind: "Webview", label: "some-other-widget" }, handlerId: otherLabelHandlerId },
    configurable: true,
  });
  Object.defineProperty(tauriEventListeners["widget::triggered"], "905", {
    value: { target: { kind: "Any" }, handlerId: unlistenedHandlerId },
    configurable: true,
  });
  callbacks.delete(unlistenedHandlerId);

  try {
    runInstanceEval({ source: "Click" }, registeredDocumentId);
    assertEquals(sdk1Count, 1, "first SDK copy must fire exactly once");
    assertEquals(sdk2Count, 1, "second SDK copy on the same page must fire exactly once");
    assertEquals(anyCount, 1, "direct Any listener must fire exactly once");
    assertEquals(appOnlyCount, 0, "App-targeted listener must NOT match emit_to(webview)");
    assertEquals(otherLabelCount, 0, "foreign-label listener must NOT match");
    assertEquals(unlistenedCount, 0, "unlistened callback must be skipped");
  } finally {
    unsubSdk1();
  }
  // Wait for step 4's toggle-hide click to finish before starting lease tests.
  await wait(20);
  assertEquals(widget.visible, false);

  // 5. Reference-counted `inhibitIdleClose()` leases block TTL across hide and reschedule only
  //    when the last active lease releases (with idempotent release calls).
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  nextIdleCloseResults = [true];
  const releaseLeaseA = widget.inhibitIdleClose();
  const releaseLeaseB = widget.inhibitIdleClose();
  await widget.hide();
  await wait(110);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
    "active idle-close leases must prevent TTL close while hidden",
  );
  // Releasing lease A twice must NOT drop lease B.
  releaseLeaseA();
  releaseLeaseA();
  await wait(90);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
    "duplicate release of lease A must not clear lease B",
  );
  // Releasing the final lease B reschedules TTL and triggers request_idle_close.
  releaseLeaseB();
  await wait(100);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close").length,
    1,
    "releasing final idle-close lease while hidden must reschedule and fire request_idle_close",
  );

  // Acquiring a lease AFTER hide cancels an in-flight TTL timer; releasing while visible does not close.
  invokedCommands.length = 0;
  await widget.hide();
  await wait(15);
  const releaseLate = widget.inhibitIdleClose();
  await wait(90);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
    "late idle-close lease must cancel an already scheduled TTL timer",
  );
  await widget.show();
  releaseLate();
  await wait(90);
  assertEquals(
    invokedCommands.filter((cmd) => cmd === "request_idle_close"),
    [],
    "releasing lease while widget is visible must not trigger idle close",
  );

  // 6. `acquireIdleCloseLease()` arbitrates atomically with backend:
  //    - When backend rejects (already DestroySubmitted), returns `null` without leaking local lease.
  //    - When backend grants (cancelling unsubmitted Scheduled close), returns release fn and syncs true -> false.
  invokedCommands.length = 0;
  inhibitArgs.length = 0;
  nextInhibitResults = [false];
  const rejectedLease = await widget.acquireIdleCloseLease();
  assertEquals(rejectedLease, null, "must return null when backend already committed destroy");
  assertEquals(
    inhibitArgs.map((a) => a?.inhibited),
    [true, false],
    "rejected lease must clean up immediately without leaking an active inhibitor",
  );

  inhibitArgs.length = 0;
  idleCloseArgs.length = 0;
  nextInhibitResults = [true, true];
  nextIdleCloseResults = [true];
  await widget.hide();
  const confirmedLease = await widget.acquireIdleCloseLease();
  assert(typeof confirmedLease === "function", "granted lease must return release callback");
  await wait(90);
  assertEquals(
    idleCloseArgs,
    [],
    "confirmed lease must keep idle close blocked until released",
  );
  confirmedLease();
  await wait(100);
  assertEquals(
    idleCloseArgs.length,
    1,
    "releasing confirmed lease while hidden must sync uninhibit and fire request_idle_close",
  );
  assertEquals(
    inhibitArgs.map((a) => a?.inhibited),
    [true, false],
  );

  // Cancellation before the queued open runs must not leak its idle-close lease or skip its ack.
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  runInstanceEval({}, registeredDocumentId, "widget::dismissed");
  await wait(100);
  assertEquals(widget.visible, false);
  assert(!invokedCommands.includes("plugin:window|show"));
  assertEquals(idleCloseArgs.length, 1);
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  await wait(20);
  assertEquals(widget.visible, true);
  runInstanceEval({}, registeredDocumentId, "widget::dismissed");
  await wait(100);
  assertEquals(widget.visible, false);
  assertEquals(idleCloseArgs.length, 2);
  assertEquals(completedAt(1), completedAt(0) + 1);

  // A click supersedes a queued hover, but two real clicks still toggle twice.
  invokedCommands.length = 0;
  runInstanceEval({ source: "Hover" }, registeredDocumentId);
  runInstanceEval({ source: "Click" }, registeredDocumentId);
  await wait(20);
  assertEquals(widget.visible, true);
  assertEquals(invokedCommands.filter((cmd) => cmd === "plugin:window|show").length, 1);
  assert(!invokedCommands.includes("plugin:window|hide"));
  await widget.hide();
  await wait(100);
  assertEquals(completedAt(2), completedAt(1) + 2);
});

test("idle-close recovers from pre-Ready lease cycles and lost release confirmations", async () => {
  statefulArbiterMode = true;
  backendReadyDocId = null;
  backendInhibited = false;
  backendInhibitSeq = 0;
  failNextInhibitFalse = false;
  failFirstTriggerListen = false;
  invokedCommands.length = 0;
  idleCloseArgs.length = 0;
  inhibitArgs.length = 0;

  try {
    globalThis.__SLU_WIDGET_INSTANCE = undefined;
    globalThis.__SLU_WIDGET = {
      id: "@seelen/bluetooth-popup",
      preset: WidgetPreset.Popup,
      lazy: true,
    } as WidgetDefinition;

    const widget = Widget.self;
    await widget.init({
      useThemes: false,
      disableCssAnimations: true,
      hideOnFocusLoss: false,
      closeOnHide: true,
      closeOnHideDelayMs: 50,
      arbitratedIdleClose: true,
    });

    // 1. Pre-Ready acquire + release: backend has NOT registered the document yet, so both IPCs
    //    return false and backend starts at inhibit_seq = 0 when MarkWidgetReadyWithDocument runs.
    const releasePreReady = widget.inhibitIdleClose();
    releasePreReady();
    await wait(15);

    await widget.ready();
    await wait(90);
    assertEquals(
      idleCloseArgs.length,
      1,
      "pre-Ready acquire/release must reconcile seq after Ready instead of permanently failing",
    );
    assertEquals(idleCloseArgs[0]?.inhibitSeq, backendInhibitSeq);
    assertEquals(backendInhibited, false);

    // 2. Lost release confirmation: acquire succeeds (backend inhibited=true), release IPC rejects
    //    (backend remains inhibited=true at stale seq). On TTL, SDK must re-sync uninhibited state
    //    with backend before sending RequestIdleClose so the popup is NOT stuck open forever.
    idleCloseArgs.length = 0;
    inhibitArgs.length = 0;
    const lease = await widget.acquireIdleCloseLease();
    assert(typeof lease === "function", "expected backend-confirmed lease");
    assertEquals(backendInhibited, true);

    failNextInhibitFalse = true;
    lease();
    await wait(15);
    assertEquals(backendInhibited, true, "simulated lost release must leave backend inhibited");

    await wait(100);
    assertEquals(backendInhibited, false, "TTL path must re-sync uninhibited state with backend");
    assertEquals(
      idleCloseArgs.length,
      1,
      "after re-syncing lost release confirmation, RequestIdleClose must be approved cleanly",
    );
    assertEquals(idleCloseArgs[0]?.inhibitSeq, backendInhibitSeq);
  } finally {
    statefulArbiterMode = false;
    failNextInhibitFalse = false;
  }
});

declare global {
  var __SLU_WIDGET: WidgetDefinition;
  var __SLU_WIDGET_INSTANCE: ReturnType<typeof Widget.getCurrent> | undefined;
  var __SLU_ACTIVE_DOC_ID: string | null | undefined;
}
