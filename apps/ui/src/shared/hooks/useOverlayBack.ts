import { useBlocker } from "@tanstack/react-router";
import { dismissTopLayer } from "@lettuceai/crisp";

/** With `onlyWhileOpen` a closed overlay that stays mounted leaves the back press to the page. */
export function useOverlayBack(open: boolean, close: () => void, onlyWhileOpen = false) {
  useBlocker({
    disabled: onlyWhileOpen && !open,
    shouldBlockFn: ({ action }) => {
      if (action !== "BACK") return false;
      if (dismissTopLayer()) return true;
      if (!open) return false;
      close();
      return true;
    },
    enableBeforeUnload: false,
  });
}
