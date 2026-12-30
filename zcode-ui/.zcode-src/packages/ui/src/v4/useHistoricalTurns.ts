import { useLayoutEffect, useRef, useState, type RefObject } from "react";
import type { TimelineRowHeightCache } from "./timelineRowHeightCache.js";

// Virtualization unmounts old turns. Retain the reader's decisions, never the message content.
const choices = new Map<string, boolean>();
function remember(key: string, value: boolean) {
  choices.delete(key);
  choices.set(key, value);
  if (choices.size > 4000) choices.delete(choices.keys().next().value!);
}
export function useHistoryChoice(key: string | undefined, defaultOpen: boolean, autoFold = false) {
  const ref = useRef<HTMLDivElement>(null);
  const [choice, setChoice] = useState<{ key: string | undefined; value: boolean } | null>(null);
  const open =
    (choice?.key === key ? choice?.value : undefined) ??
    (key ? choices.get(key) : undefined) ??
    defaultOpen;
  useLayoutEffect(() => {
    if (!autoFold || !key || choices.has(key)) return;
    const turn = ref.current?.closest("[data-v4-cold-candidate]");
    if (!turn) return;
    const fold = () => {
      if (choices.has(key)) return;
      remember(key, false);
      setChoice({ key, value: false });
    };
    if (turn.hasAttribute("data-v4-above")) fold();
    turn.addEventListener("zcode:history-above", fold);
    return () => turn.removeEventListener("zcode:history-above", fold);
  }, [key, autoFold]);
  return {
    ref,
    open,
    setOpen(value: boolean) {
      if (key) remember(key, value);
      setChoice({ key, value });
    },
  };
}

// 仅处理虚拟列表上方的缓冲行。滚动锚点和外层高度始终由原 virtualizer 持有。
export function useHistoricalTurns(
  scroll: RefObject<HTMLDivElement | null>,
  history: RefObject<HTMLDivElement | null>,
  cache: RefObject<TimelineRowHeightCache | null>,
  scope: string,
  disabled: boolean,
) {
  useLayoutEffect(() => {
    const root = scroll.current,
      list = history.current;
    if (
      disabled ||
      !list ||
      !root ||
      typeof IntersectionObserver === "undefined" ||
      typeof ResizeObserver === "undefined"
    )
      return;
    const above = new Set<HTMLElement>();
    const tracked = new Set<HTMLElement>();
    const heights = new WeakMap<HTMLElement, number>();
    const reveal = (row: HTMLElement) => {
      row.removeAttribute("data-v4-above");
      row.style.removeProperty("content-visibility");
      row.style.removeProperty("contain-intrinsic-block-size");
    };
    const sync = (row: HTMLElement) => {
      const selection = document.getSelection();
      const height = heights.get(row);
      if (
        !height ||
        !above.has(row) ||
        row.contains(document.activeElement) ||
        (selection && !selection.isCollapsed && selection.containsNode(row, true))
      ) {
        reveal(row);
        return;
      }
      row.style.setProperty("contain-intrinsic-block-size", "auto " + height + "px");
      row.style.setProperty("content-visibility", "auto");
      if (!row.hasAttribute("data-v4-above")) {
        row.setAttribute("data-v4-above", "");
        row.dispatchEvent(new Event("zcode:history-above"));
      }
    };
    const observer = new IntersectionObserver(
      (entries) => {
        for (const entry of entries) {
          const row = entry.target as HTMLElement;
          if (!tracked.has(row)) continue;
          if (
            !entry.isIntersecting &&
            entry.rootBounds &&
            entry.boundingClientRect.bottom <= entry.rootBounds.top
          ) {
            above.add(row);
            heights.set(row, entry.boundingClientRect.height);
          } else above.delete(row);
          sync(row);
        }
      },
      { root },
    );
    const resize = new ResizeObserver((entries) => {
      for (const entry of entries) {
        const row = entry.target as HTMLElement;
        if (!tracked.has(row)) continue;
        heights.set(row, entry.borderBoxSize[0]?.blockSize ?? entry.contentRect.height);
        if (above.has(row)) sync(row);
      }
    });
    const refresh = () => {
      for (const row of tracked)
        if (!list.contains(row) || !row.hasAttribute("data-v4-cold-candidate")) {
          tracked.delete(row);
          above.delete(row);
          observer.unobserve(row);
          resize.unobserve(row);
          reveal(row);
        }
      for (const row of list.querySelectorAll<HTMLElement>(
        ":scope > [data-v4-turn-unit] > [data-v4-cold-candidate]",
      )) {
        // 跳转时同一行可能直接从下方变到上方，两个位置都没有交叉事件。
        if (tracked.has(row)) {
          observer.unobserve(row);
          observer.observe(row);
          continue;
        }
        tracked.add(row);
        observer.observe(row);
        resize.observe(row);
      }
    };
    const invalidate = () => {
      cache.current?.clear();
      for (const row of tracked) {
        reveal(row);
        above.delete(row);
        observer.unobserve(row);
        observer.observe(row);
      }
    };
    const mutations = new MutationObserver(refresh);
    mutations.observe(list, { childList: true });
    const fonts = new MutationObserver(invalidate);
    fonts.observe(document.documentElement, { attributes: true, attributeFilter: ["style"] });
    document.fonts?.addEventListener("loadingdone", invalidate);
    let width = list.clientWidth;
    const widths = new ResizeObserver(() => {
      if (width !== list.clientWidth) {
        width = list.clientWidth;
        invalidate();
      }
    });
    widths.observe(list);
    const protect = () => above.forEach(sync);
    document.addEventListener("selectionchange", protect);
    list.addEventListener("focusin", protect);
    list.addEventListener("focusout", protect);
    refresh();
    return () => {
      mutations.disconnect();
      fonts.disconnect();
      widths.disconnect();
      observer.disconnect();
      resize.disconnect();
      document.fonts?.removeEventListener("loadingdone", invalidate);
      document.removeEventListener("selectionchange", protect);
      list.removeEventListener("focusin", protect);
      list.removeEventListener("focusout", protect);
      tracked.forEach(reveal);
      tracked.clear();
      above.clear();
    };
  }, [scroll, history, cache, scope, disabled]);
}
