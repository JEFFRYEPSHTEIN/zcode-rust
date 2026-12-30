import { useCallback, useEffect, useRef, useState } from "react";
import { ChevronDown, Globe, Play, Plus, Volume2, VolumeX, X } from "lucide-react";
import { cn } from "@/components/lib/utils.js";
import { planetModeActions, usePlanetMode } from "./planetModeStore.js";

const ACTIVE_TAB_SURFACE =
  "color-mix(in srgb, var(--color-foreground) 8%, var(--color-background))";

interface HoverPillState {
  left: number;
  width: number;
  visible: boolean;
  instant: boolean;
}

/** Chrome-style browser tabs embedded directly in the ZCode h-12 header.
 * All tab icons/labels, dividers, and '+' sit on the exact 50% centerline (24px) of Z ← → + and ? >_ [|. */
export function PlanetTabStrip() {
  const { tabs, activeTabId, toolbarCollapsed } = usePlanetMode();
  const activeIdx = Math.max(
    0,
    tabs.findIndex((t) => t.id === activeTabId),
  );
  const currentId = tabs[activeIdx]?.id;

  const [hoveredIdx, setHoveredIdx] = useState<number | null>(null);
  const [hoverPill, setHoverPill] = useState<HoverPillState>({
    left: 0,
    width: 0,
    visible: false,
    instant: true,
  });
  const scrollerRef = useRef<HTMLDivElement | null>(null);
  const tabItemRefs = useRef<Map<string, HTMLDivElement>>(new Map());

  const handleTabEnter = useCallback(
    (tabId: string, idx: number, isActive: boolean) => {
      setHoveredIdx(idx);
      if (isActive) {
        setHoverPill((prev) => (prev.visible ? { ...prev, visible: false } : prev));
        return;
      }
      const el = tabItemRefs.current.get(tabId);
      const scroller = scrollerRef.current;
      if (!el || !scroller) return;
      const elRect = el.getBoundingClientRect();
      const scrollerRect = scroller.getBoundingClientRect();
      const left = elRect.left - scrollerRect.left + scroller.scrollLeft;
      const width = elRect.width;
      setHoverPill((prev) => ({
        left,
        width,
        visible: true,
        // Snap silently on first entry, then glide smoothly between sibling tabs
        instant: !prev.visible,
      }));
    },
    [],
  );

  useEffect(() => {
    setHoveredIdx(null);
    setHoverPill({ left: 0, width: 0, visible: false, instant: true });
  }, [tabs.length]);

  const handleStripLeave = useCallback(() => {
    setHoveredIdx(null);
    setHoverPill({ left: 0, width: 0, visible: false, instant: true });
  }, []);

  const handleCloseTab = (tabId: string, cdpTargetId?: string) => {
    setHoveredIdx(null);
    setHoverPill({ left: 0, width: 0, visible: false, instant: true });
    planetModeActions.closeTab(tabId);
    if (cdpTargetId) {
      void fetch("/api/planet/tabs/close", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ target_id: cdpTargetId }),
      }).catch(() => {});
    }
  };

  return (
    <div className="-ml-6 flex h-full min-w-0 flex-1 items-center">
      <div
        ref={scrollerRef}
        onMouseLeave={handleStripLeave}
        onWheel={(e) => {
          if (Math.abs(e.deltaY) > Math.abs(e.deltaX) && scrollerRef.current) {
            scrollerRef.current.scrollLeft += e.deltaY;
          }
        }}
        className="planet-tab-scroller relative flex h-full min-w-0 items-center overflow-x-auto overflow-y-hidden px-3 [app-region:no-drag] [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      >
        {/* Smoothly gliding Chrome/Arc hover highlight behind inactive tabs */}
        <div
          aria-hidden="true"
          className="pointer-events-none absolute top-1/2 left-0 z-0 h-[30px] rounded-[8px] bg-foreground/[0.075] will-change-transform"
          style={{
            width: hoverPill.visible ? `${hoverPill.width}px` : "0px",
            transform: hoverPill.visible
              ? `translate3d(${hoverPill.left}px, -50%, 0) scale(1)`
              : "translate3d(0px, -50%, 0) scale(0.96)",
            opacity: hoverPill.visible ? 1 : 0,
            transition: hoverPill.instant
              ? "opacity 240ms cubic-bezier(0.22, 1, 0.36, 1), transform 240ms cubic-bezier(0.22, 1, 0.36, 1)"
              : "transform 280ms cubic-bezier(0.22, 1, 0.36, 1), width 280ms cubic-bezier(0.22, 1, 0.36, 1), opacity 240ms cubic-bezier(0.22, 1, 0.36, 1)",
          }}
        />

        {tabs.map((tab, idx) => {
          const isActive = tab.id === currentId;
          const nextIsActive = idx + 1 === activeIdx;
          const dividerHidden =
            isActive || nextIsActive || hoveredIdx === idx || hoveredIdx === idx + 1;
          const Icon = tab.engine === "media" ? Play : Globe;

          return (
            <div key={tab.id} className="planet-tab-in flex h-full shrink-0 items-center">
              <div
                ref={(node) => {
                  if (node) {
                    tabItemRefs.current.set(tab.id, node);
                  } else {
                    tabItemRefs.current.delete(tab.id);
                  }
                }}
                role="tab"
                aria-selected={isActive}
                onMouseEnter={() => handleTabEnter(tab.id, idx, isActive)}
                onClick={() => {
                  setHoverPill((prev) => (prev.visible ? { ...prev, visible: false } : prev));
                  planetModeActions.setActiveTab(tab.id);
                }}
                style={isActive ? { backgroundColor: ACTIVE_TAB_SURFACE } : undefined}
                className={cn(
                  "group relative z-10 flex cursor-pointer items-center gap-1.5 text-[12.5px] select-none transition-[background-color,color,opacity] duration-[260ms] ease-[cubic-bezier(0.22,1,0.36,1)]",
                  isActive
                    ? // Compact Chrome-proportioned active tab flush to bottom of h-12 (48px)
                      "self-end h-[38px] pb-[4px] min-w-[112px] max-w-[168px] rounded-t-[9px] px-2.5 text-foreground"
                    : "self-center mx-0.5 h-[30px] min-w-[104px] max-w-[158px] rounded-[8px] px-2.5 text-foreground-subtle hover:text-foreground",
                )}
              >
                {/* Chrome concave bottom flares that join the active tab seamlessly into the toolbar below */}
                {isActive ? (
                  <>
                    <svg
                      aria-hidden="true"
                      viewBox="0 0 10 10"
                      className="pointer-events-none absolute bottom-0 -left-[10px] size-[10px]"
                      style={{ color: ACTIVE_TAB_SURFACE }}
                    >
                      <path d="M 10 0 A 10 10 0 0 1 0 10 L 10 10 Z" fill="currentColor" />
                    </svg>
                    <svg
                      aria-hidden="true"
                      viewBox="0 0 10 10"
                      className="pointer-events-none absolute right-[-10px] bottom-0 size-[10px]"
                      style={{ color: ACTIVE_TAB_SURFACE }}
                    >
                      <path d="M 0 0 A 10 10 0 0 0 10 10 L 0 10 Z" fill="currentColor" />
                    </svg>
                  </>
                ) : null}

                <Icon
                  className={cn(
                    "size-3.5 shrink-0 transition-[opacity,transform] duration-[260ms] ease-[cubic-bezier(0.22,1,0.36,1)]",
                    isActive
                      ? "opacity-90"
                      : "opacity-60 group-hover:scale-[1.06] group-hover:opacity-95",
                  )}
                />
                <span className="min-w-0 flex-1 truncate py-0.5 font-normal leading-normal transition-colors duration-[260ms] ease-[cubic-bezier(0.22,1,0.36,1)]">
                  {tab.title || tab.url}
                </span>
                <div className="ml-auto flex shrink-0 items-center gap-0.5">
                  <button
                    type="button"
                    aria-label={tab.muted ? "Unmute tab" : "Mute tab"}
                    title={tab.muted ? "Включить звук вкладки" : "Заглушить вкладку"}
                    onClick={(e) => {
                      e.stopPropagation();
                      planetModeActions.toggleTabMute(tab.id);
                    }}
                    className={cn(
                      "inline-flex shrink-0 items-center justify-center rounded-full transition-[width,background-color,color,opacity,transform] duration-[220ms] ease-[cubic-bezier(0.22,1,0.36,1)] hover:scale-105 hover:bg-foreground/[0.14] active:scale-90",
                      tab.muted
                        ? "size-4 text-rose-400/95 opacity-100 hover:text-rose-300"
                        : tab.playingAudio
                          ? "size-4 text-foreground/95 opacity-100 hover:text-foreground"
                          : isActive
                            ? "size-4 text-foreground/65 opacity-75 hover:text-foreground hover:opacity-100"
                            : "h-4 w-0 overflow-hidden opacity-0 group-hover:w-4 group-hover:opacity-65 hover:!opacity-100",
                    )}
                  >
                    {tab.muted ? (
                      <VolumeX className="size-3" strokeWidth={1.9} />
                    ) : (
                      <Volume2 className="size-3" strokeWidth={1.8} />
                    )}
                  </button>
                  <button
                    type="button"
                    aria-label="Close tab"
                    onClick={(e) => {
                      e.stopPropagation();
                      handleCloseTab(tab.id, tab.cdpTargetId);
                    }}
                    className={cn(
                      "inline-flex size-4 shrink-0 items-center justify-center rounded-full transition-[background-color,opacity,transform] duration-[220ms] ease-[cubic-bezier(0.22,1,0.36,1)] hover:scale-105 hover:bg-foreground/[0.14] active:scale-90",
                      isActive
                        ? "opacity-70 hover:opacity-100"
                        : "opacity-45 group-hover:opacity-90 hover:!opacity-100",
                    )}
                  >
                    <X className="size-3" strokeWidth={1.75} />
                  </button>
                </div>
              </div>

              <span
                aria-hidden="true"
                className={cn(
                  "self-center mx-0.5 h-4 w-px shrink-0 bg-foreground/[0.14] transition-opacity duration-[240ms] ease-[cubic-bezier(0.22,1,0.36,1)]",
                  dividerHidden ? "opacity-0" : "opacity-100",
                )}
              />
            </div>
          );
        })}
      </div>

      <button
        type="button"
        title="New tab"
        aria-label="New tab"
        onClick={() => planetModeActions.addTab()}
        className="self-center ml-0.5 inline-flex size-7 shrink-0 items-center justify-center rounded-full text-foreground-subtle [app-region:no-drag] hover:scale-105 hover:bg-foreground/[0.08] hover:text-foreground active:scale-90 transition-[background-color,color,transform] duration-[240ms] ease-[cubic-bezier(0.22,1,0.36,1)]"
      >
        <Plus className="size-3.5" strokeWidth={1.75} />
      </button>
      {toolbarCollapsed ? (
        <button
          type="button"
          title="Показать строку поиска и закладки"
          aria-label="Показать строку поиска"
          onClick={() => planetModeActions.toggleToolbarCollapsed()}
          className="self-center ml-0.5 inline-flex size-7 shrink-0 items-center justify-center rounded-full text-foreground-subtle [app-region:no-drag] hover:scale-105 hover:bg-foreground/[0.08] hover:text-foreground active:scale-90 transition-[background-color,color,transform] duration-[240ms] ease-[cubic-bezier(0.22,1,0.36,1)]"
        >
          <ChevronDown className="size-3.5" strokeWidth={1.75} />
        </button>
      ) : null}
    </div>
  );
}

