import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { compileFunction } from "node:vm";
import type { SysTrayIcon } from "@seelen-ui/lib/types";

const renderTray = compileFunction(
  readFileSync(new URL("../../../static/widgets/system-tray/toolbar-plugin.js", import.meta.url), "utf8"),
  ["trayIcons", "self", "Button", "Image", "AppIcon", "Icon"],
);

const qq = {
  sessionId: "30528_3",
  isVisible: true,
  isPromoted: true,
  tooltip: "QQ",
  executablePath: "C:\\Program Files\\Tencent\\QQNT\\QQ.exe",
  iconPath: null,
  iconImageHash: null,
  isGlyph: false,
};

function renderIcon(icon: Pick<SysTrayIcon, keyof typeof qq>) {
  return renderTray(
    [icon],
    { placement: "right" },
    (props: unknown) => props,
    (props: unknown) => ({ kind: "Image", props }),
    (props: unknown) => ({ kind: "AppIcon", props }),
    (props: unknown) => ({ kind: "Icon", props }),
  )[0];
}

test("a promoted tray entry without an image uses its application icon and stays clickable", () => {
  const button = renderIcon(qq);
  assert.deepEqual(button.content, { kind: "AppIcon", props: { path: qq.executablePath } });
  assert.equal(button.tooltip, "QQ");
  assert.match(button.onClick, /30528_3/);
});

test("a promoted tray entry with a native image uses that image and its version", () => {
  const icon = { ...qq, iconPath: "C:\\Temp\\30528_3.png", iconImageHash: "new-version", isGlyph: true };
  assert.deepEqual(renderIcon(icon).content, {
    kind: "Image",
    props: { path: icon.iconPath, version: icon.iconImageHash, isMask: true },
  });
});

test("right click sends one context-menu action when both right-button events fire", () => {
  const button = renderIcon(qq);
  const calls: unknown[] = [];
  const commands = { SendSystemTrayIconAction: "send_system_tray_icon_action" };
  const invoke = (command: string, args: unknown) => calls.push({ command, args });
  const auxclick = compileFunction(button.onAuxClick, ["SeelenCommand", "invoke", "mouseButton"]);
  const contextmenu = compileFunction(button.onContextMenu, ["SeelenCommand", "invoke"]);

  auxclick(commands, invoke, 2);
  contextmenu(commands, invoke);
  assert.deepEqual(calls, [{
    command: commands.SendSystemTrayIconAction,
    args: { id: qq.sessionId, action: "RightClick" },
  }]);

  calls.length = 0;
  auxclick(commands, invoke, 1);
  assert.deepEqual(calls, [{
    command: commands.SendSystemTrayIconAction,
    args: { id: qq.sessionId, action: "MiddleClick" },
  }]);
});
