import { deepStrictEqual as assertEquals } from "node:assert/strict";
import { test } from "node:test";
import { HoverDismissal } from "./hover.ts";

const popup = { left: 10, top: 10, right: 100, bottom: 100 };

test("a hover popup closes when the pointer already left and stopped before it opened", async () => {
  let hides = 0;
  const dismiss = new HoverDismissal(() => popup, () => {
    hides++;
    return Promise.resolve();
  }, {
    position: (): Promise<[number, number]> => Promise.resolve([200, 200]),
    listen: (): Promise<() => void> => Promise.resolve(() => {}),
  });

  dismiss.start(null);
  await new Promise((resolve) => setTimeout(resolve, 200));
  dismiss.stop();

  assertEquals(hides, 1);
});
