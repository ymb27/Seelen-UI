import type { SysTrayIcon } from "@seelen-ui/lib/types";

const SYSTEM_CONTROL_GUIDS = [
  "7820ae73-23e3-4229-82c1-e41cb67d5b9c", // volume
  "7820ae74-23e3-4229-82c1-e41cb67d5b9c", // network
  "7820ae75-23e3-4229-82c1-e41cb67d5b9c", // battery
];

export function getTrayViewIcons<T extends Pick<SysTrayIcon, "isVisible" | "isPromoted" | "guid">>(
  icons: readonly T[],
  showPinned: boolean,
): T[] {
  return icons.filter((icon) =>
    icon.isVisible && icon.isPromoted === showPinned && !SYSTEM_CONTROL_GUIDS.includes(icon.guid ?? "")
  );
}
