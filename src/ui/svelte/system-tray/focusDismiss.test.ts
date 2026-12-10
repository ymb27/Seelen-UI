import assert from "node:assert/strict";
import { test } from "node:test";
import { type FocusedWindowInfo, type HideScheduler, TrayFocusDismiss } from "./focusDismiss.ts";

function createFakeScheduler() {
  let pending: (() => void) | null = null;
  const scheduler: HideScheduler = {
    schedule(cb) {
      pending = cb;
      return () => {
        if (pending === cb) pending = null;
      };
    },
  };
  return {
    scheduler,
    hasPending: () => pending !== null,
    flush() {
      const cb = pending;
      pending = null;
      cb?.();
    },
  };
}

function focused(overrides: Partial<FocusedWindowInfo> & { id: string }): FocusedWindowInfo {
  return {
    ownerId: "0_0_0",
    class: "",
    exe: null,
    title: "",
    isMaximized: false,
    isFullscreened: false,
    ...overrides,
  };
}

const SELF_ID = "100_10_1";

test("hides normally when focus leaves the popup without a right-click context menu", () => {
  const fake = createFakeScheduler();
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
  });

  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onFocusChanged(focused({ id: "200_20_2", title: "Browser", exe: "C:\\chrome.exe" }));
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);
});

test("keeps popup visible for callback window, untitled menus, fresh Electron menus, and #32768", () => {
  const fake = createFakeScheduler();
  let now = 1000;
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
    now: () => now,
  });

  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));

  // Win32 TrackPopupMenu: callback window itself becomes foreground
  dismiss.onRightClick({ windowHandle: "20bf6_2b98_99", executablePath: "C:\\Snipaste\\Snipaste.exe" });
  dismiss.onFocusChanged(focused({ id: "20bf6_2b98_99", exe: "C:\\Snipaste\\Snipaste.exe" }));
  assert.equal(fake.hasPending(), false);

  // Qt untitled popup window in same process becomes foreground
  dismiss.onFocusChanged(focused({ id: "c0666_2b98_99", exe: "C:\\Snipaste\\Snipaste.exe", title: "" }));
  assert.equal(fake.hasPending(), false);

  // Standalone untitled Electron menu briefly listed in interactive windows stays alive
  dismiss.onRightClick({ windowHandle: "406c0_47bc_77", executablePath: "C:\\WorkBuddy.exe" });
  dismiss.setInteractiveWindowIds(["55555_47bc_77"]);
  dismiss.onFocusChanged(
    focused({
      id: "55555_47bc_77",
      class: "Chrome_WidgetWin_1",
      exe: "C:\\WorkBuddy.exe",
      title: "",
    }),
  );
  assert.equal(fake.hasPending(), false);

  // Cross-process unowned #32768 native menu within 1500ms grace window stays alive,
  // and unrelated interactive-window churn after 1500ms does not dismiss it
  now = 2000;
  dismiss.onRightClick({ windowHandle: "502ea_6ac0_11", executablePath: "C:\\LGHUB.exe" });
  now = 2500;
  dismiss.onFocusChanged(focused({ id: "77777_9999_22", class: "#32768", exe: "C:\\Other.exe" }));
  assert.equal(fake.hasPending(), false);
  now = 4500;
  dismiss.setInteractiveWindowIds(["12345_1111_1"]);
  assert.equal(fake.hasPending(), false);

  // After 1500ms grace window expires, a newly focused unrelated #32768 does not keep popup alive
  now = 4600;
  dismiss.onFocusChanged(focused({ id: "88888_9999_22", class: "#32768", exe: "C:\\Other.exe" }));
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);
});

test("hides when a menu opens main window, titled owned dialog, or already-open Electron window", () => {
  const fake = createFakeScheduler();
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
  });

  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));

  // Case 1: callback window IS the app's main window (becomes interactive after menu click)
  dismiss.onRightClick({ windowHandle: "306bc_500_42", executablePath: "C:\\Everything\\Everything.exe" });
  dismiss.onFocusChanged(focused({ id: "306bc_500_42", exe: "C:\\Everything\\Everything.exe", title: "Everything" }));
  assert.equal(fake.hasPending(), false);

  dismiss.setInteractiveWindowIds(["306bc_500_42"]);
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);

  // Case 2: titled dialog owned directly by the tray callback window (not in UserAppWindows)
  dismiss.setVisible(false);
  dismiss.setInteractiveWindowIds([]);
  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onRightClick({ windowHandle: "20bf6_2b98_99", executablePath: "C:\\Snipaste\\Snipaste.exe" });
  dismiss.onFocusChanged(
    focused({
      id: "b05b6_2b98_99",
      ownerId: "20bf6_2b98_99",
      exe: "C:\\Snipaste\\Snipaste.exe",
      title: "Preferences",
    }),
  );
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 2);

  // Case 3: pre-existing interactive untitled Chrome_WidgetWin_1 window is NOT treated as a fresh menu
  dismiss.setVisible(false);
  dismiss.setInteractiveWindowIds(["50018_47bc_77"]);
  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onRightClick({ windowHandle: "406c0_47bc_77", executablePath: "C:\\WorkBuddy.exe" });
  dismiss.onFocusChanged(
    focused({
      id: "50018_47bc_77",
      class: "Chrome_WidgetWin_1",
      exe: "C:\\WorkBuddy.exe",
      title: "",
    }),
  );
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 3);
});

test("self focus updates before menu opens do not clear context target, while returning after menu clears it", () => {
  const fake = createFakeScheduler();
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
  });

  dismiss.setVisible(true);
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onRightClick({ windowHandle: "20bf6_2b98_99", executablePath: "C:\\Snipaste\\Snipaste.exe" });

  // Self RectChanged/TitleChanged emits GlobalFocusChanged(self) before external menu appears
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onFocusChanged(focused({ id: "20bf6_2b98_99", exe: "C:\\Snipaste\\Snipaste.exe" }));
  assert.equal(fake.hasPending(), false);

  // Returning focus to the tray popup clears the old context target
  dismiss.onFocusChanged(focused({ id: SELF_ID }));
  dismiss.onFocusChanged(focused({ id: "20bf6_2b98_99", exe: "C:\\Snipaste\\Snipaste.exe" }));
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);
});

test("right-clicking before initial self focus event still hides when focus later moves to an unrelated app", () => {
  const fake = createFakeScheduler();
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
  });

  dismiss.setVisible(true);
  // Consecutive right-clicks before GlobalFocusChanged(self) arrives
  dismiss.onRightClick({ windowHandle: "111_1_1", executablePath: "C:\\AppA.exe" });
  dismiss.onRightClick({ windowHandle: "222_2_2", executablePath: "C:\\AppB.exe" });
  dismiss.onFocusChanged(focused({ id: "222_2_2", exe: "C:\\AppB.exe" }));
  assert.equal(fake.hasPending(), false);

  // Switching to an unrelated browser window must still hide the popup
  dismiss.onFocusChanged(focused({ id: "999_9_9", exe: "C:\\chrome.exe", title: "Browser" }));
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);
});

test("primary actions clear keep-alive so focus loss hides immediately", () => {
  const fake = createFakeScheduler();
  let hides = 0;
  const dismiss = new TrayFocusDismiss({
    selfWindowId: SELF_ID,
    onHide: () => hides++,
    scheduler: fake.scheduler,
  });

  dismiss.setVisible(true);
  dismiss.onRightClick({ windowHandle: "222_2_2", executablePath: "C:\\AppB.exe" });
  dismiss.onPrimaryAction();
  dismiss.onFocusChanged(focused({ id: "222_2_2", exe: "C:\\AppB.exe" }));
  assert.equal(fake.hasPending(), true);
  fake.flush();
  assert.equal(hides, 1);
});
