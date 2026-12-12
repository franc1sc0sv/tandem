// Whether the keyboard and mouse are shared now (T-381): the active scene's choice if it makes
// one, the desk's switch (T-380) otherwise. Same rule as `Desk::sharing_input` in the core.

import type { PrefsView } from "./store/types";

export function sharedNow(p: PrefsView): boolean {
  if (p.sceneShare === "share") return true;
  if (p.sceneShare === "stop") return false;
  return p.shareInput;
}

/** Sharing is off because of the active scene, not because of the desk's switch. */
export function stoppedByScene(p: PrefsView): boolean {
  return p.sceneShare === "stop";
}
