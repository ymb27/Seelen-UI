import { invoke, SeelenCommand, SeelenEvent, subscribe, Widget } from "@seelen-ui/lib";

let _isThisWebviewFocused = $state(false);
let _hasFocusEvent = false;
let _selfWindowId = "";

function updateFocusedState(id: string | undefined, ownerId: string | undefined) {
  const winId = Widget.self.windowId || _selfWindowId;
  _isThisWebviewFocused = Boolean(winId) && (winId === id || winId === ownerId);
}

subscribe(SeelenEvent.GlobalFocusChanged, ({ payload: { id, ownerId } }) => {
  _hasFocusEvent = true;
  updateFocusedState(id, ownerId);
});

void Promise.all([
  invoke(SeelenCommand.GetSelfWindowId).catch(() => ""),
  invoke(SeelenCommand.GetFocusedApp).catch(() => null),
]).then(([selfId, currentFocused]) => {
  if (selfId) {
    _selfWindowId = selfId;
  }
  if (!_hasFocusEvent && currentFocused) {
    updateFocusedState(currentFocused.id, currentFocused.ownerId);
  }
});

export const isThisWebviewFocused = {
  get value() {
    return _isThisWebviewFocused;
  },
};

const _pointerQuery = window.matchMedia("(hover: hover) and (pointer: fine)");
let _isTouchPrimary = $state(!_pointerQuery.matches);
_pointerQuery.addEventListener("change", (e) => {
  _isTouchPrimary = !e.matches;
});

export const isTouchPrimary = {
  get value() {
    return _isTouchPrimary;
  },
};
