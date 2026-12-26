import { useLayoutEffect, useRef } from "react";

/** A ref for the element around a tab list that scrolls sideways: the selected tab is always in sight. */
export function useSelectedTabInView(value: string) {
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const selected = ref.current?.querySelector<HTMLElement>(`[role="tab"][aria-selected="true"]`);
    const list = selected?.closest<HTMLElement>(`[role="tablist"]`);
    if (!selected || !list) return;
    const tab = selected.getBoundingClientRect();
    const frame = list.getBoundingClientRect();
    list.scrollLeft += tab.left + tab.width / 2 - (frame.left + frame.width / 2);
  }, [value]);
  return ref;
}
