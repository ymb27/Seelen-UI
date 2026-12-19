import { getCurrentWebview } from "@tauri-apps/api/webview";
import type { WidgetTriggerPayload } from "@seelen-ui/types";
import { SeelenEvent } from "../../../handlers/mod.ts";

import { Widget_1 } from "./1_rect.ts";

type unsubscriber = () => void;

const _triggerSubs = new Set<(args: WidgetTriggerPayload) => void>();
let _triggerListenPromise: Promise<void> | null = null;
let _triggerListenInstalled = false;

interface TriggerDocumentGlobal {
  __SLU_ACTIVE_DOC_ID?: string | null;
}

const _scope = globalThis as unknown as TriggerDocumentGlobal;

function ensureTriggerListener(): Promise<void> {
  if (_triggerListenInstalled) {
    return Promise.resolve();
  }
  if (!_triggerListenPromise) {
    // Single delivery path: backend instance eval dispatches directly into this webview's
    // Tauri `widget::triggered` listener map, so multiple SDK copies and direct subscribers
    // on the same page all receive each trigger exactly once.
    const pending = getCurrentWebview()
      .listen<WidgetTriggerPayload>(SeelenEvent.WidgetTriggered, ({ payload }) => {
        _triggerSubs.forEach((listener) => listener(payload));
      })
      .then(
        () => {
          _triggerListenInstalled = true;
        },
        (err) => {
          // Clear failed attempt so subsequent `onTrigger` or `ready()` retries cleanly.
          if (_triggerListenPromise === pending) {
            _triggerListenPromise = null;
          }
          throw err;
        },
      );
    _triggerListenPromise = pending;
  }
  return _triggerListenPromise;
}

function registerTrigger(cb: (args: WidgetTriggerPayload) => void): unsubscriber {
  _triggerSubs.add(cb);
  // Keep public `onTrigger` synchronous; `ensureTriggerListenerReady()` awaits installation
  // before publishing Ready and surfaces/retries any installation failure.
  ensureTriggerListener().catch((err) => {
    console.error("Failed to attach widget trigger listener:", err);
  });
  return () => {
    _triggerSubs.delete(cb);
  };
}

export abstract class Widget_2 extends Widget_1 {
  protected setActiveTriggerDocumentId(docId: string | null): void {
    _scope.__SLU_ACTIVE_DOC_ID = docId;
  }

  /** Awaits completion of any registered `widget::triggered` listener installation before Ready.
   *  If a pre-started installation rejects while `ready()` is awaiting it, performs one bounded
   *  retry before propagating failure so single-call `ready()` widgets recover automatically. */
  protected async ensureTriggerListenerReady(): Promise<void> {
    if (_triggerSubs.size === 0 && !_triggerListenPromise) {
      return;
    }
    const joinedPreExisting = _triggerListenPromise !== null;
    try {
      await ensureTriggerListener();
    } catch (err) {
      if (!joinedPreExisting) {
        throw err;
      }
      await ensureTriggerListener();
    }
  }

  public onTrigger(cb: (args: WidgetTriggerPayload) => void): unsubscriber {
    return registerTrigger(cb);
  }
}
