import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
  type MouseEvent,
  type WheelEvent,
} from "react";
import {
  ArrowLeft,
  ArrowRight,
  ChevronUp,
  Cookie,
  Globe,
  Play,
  Plus,
  RotateCw,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import { cn } from "@/components/lib/utils.js";
import {
  normalizePlanetUrl,
  planetModeActions,
  resolveEmbedSrc,
  usePlanetMode,
  type PlanetEngine,
  type PlanetTab,
} from "./planetModeStore.js";

const QUICK_BOOKMARKS = [
  { label: "YouTube", url: "https://www.youtube.com/watch?v=jfKfPfyJRdk", engine: "chrome" as PlanetEngine },
  { label: "Google", url: "https://www.google.com", engine: "chrome" as PlanetEngine },
  { label: "GitHub", url: "https://github.com", engine: "chrome" as PlanetEngine },
  { label: "localhost:3000", url: "http://127.0.0.1:3000", engine: "chrome" as PlanetEngine },
];

const DEFAULT_CHROME_VIEWPORT_W = 1280;
const DEFAULT_CHROME_VIEWPORT_H = 800;

export function PlanetModeSurface({ showTabs = true }: { showTabs?: boolean }) {
  const {
    planetOpen,
    glassMode,
    glassExiting,
    glassOpacity,
    toolbarCollapsed,
    introPlaying,
    outroPlaying,
    tabs,
    activeTabId,
    cookieCount,
    profileDir,
  } = usePlanetMode();

  const activeTab: PlanetTab | undefined =
    tabs.find((t) => t.id === activeTabId) ?? tabs[0];

  const [urlInput, setUrlInput] = useState(activeTab?.url ?? "https://www.google.com");
  const [loading, setLoading] = useState(false);
  const [chromeError, setChromeError] = useState<string | null>(null);
  const [frameSrc, setFrameSrc] = useState<string>("");
  const [cookiesModalOpen, setCookiesModalOpen] = useState(false);
  const [cookiesDraft, setCookiesDraft] = useState("");
  const [cookiesMsg, setCookiesMsg] = useState<string | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const canvasFocusRef = useRef<HTMLDivElement | null>(null);
  const lastNavigatedChromeRef = useRef<string>("");
  const activeTabIdRef = useRef<string>(activeTab?.id ?? "");
  const frameCacheRef = useRef<Map<string, string>>(new Map());
  const cdpTabsRef = useRef<Map<string, string>>(new Map());
  const creatingTabRef = useRef<Set<string>>(new Set());
  const frameInFlightRef = useRef(false);
  useEffect(() => {
    const onShutdown = () => {
      cdpTabsRef.current.clear();
      creatingTabRef.current.clear();
      frameCacheRef.current.clear();
      lastNavigatedChromeRef.current = "";
      frameInFlightRef.current = false;
      setFrameSrc("");
      setLoading(false);
    };
    window.addEventListener("zcode:planet-shutdown", onShutdown);
    return () => window.removeEventListener("zcode:planet-shutdown", onShutdown);
  }, []);

  const viewportRef = useRef<{ width: number; height: number }>({
    width: DEFAULT_CHROME_VIEWPORT_W,
    height: DEFAULT_CHROME_VIEWPORT_H,
  });
  const lastSentViewportRef = useRef<{ width: number; height: number }>({
    width: 0,
    height: 0,
  });

  useEffect(() => {
    const alive = new Set(tabs.map((t) => t.id));
    for (const tid of cdpTabsRef.current.keys()) {
      if (!alive.has(tid)) cdpTabsRef.current.delete(tid);
    }
  }, [tabs]);

  useEffect(() => {
    activeTabIdRef.current = activeTab?.id ?? "";
    if (activeTab) {
      setUrlInput(activeTab.url);
      if (activeTab.cdpTargetId) {
        cdpTabsRef.current.set(activeTab.id, activeTab.cdpTargetId);
      }
      const cached = frameCacheRef.current.get(activeTab.id);
      if (cached) {
        setFrameSrc(cached);
      }
    }
  }, [activeTab?.id, activeTab?.url, activeTab?.cdpTargetId]);

  const fetchPlanetState = useCallback(async () => {
    try {
      const res = await fetch("/api/planet/state");
      if (!res.ok) return;
      const data = (await res.json()) as {
        cookieCount?: number;
        profileDir?: string;
      };
      planetModeActions.setProfileMeta(data.cookieCount ?? 0, data.profileDir ?? "");
    } catch {
      // ignore offline
    }
  }, []);

  const refreshChromeFrame = useCallback(async (tabIdOverride?: string) => {
    if (frameInFlightRef.current) return;
    frameInFlightRef.current = true;
    const targetTabId = tabIdOverride ?? activeTabIdRef.current;
    try {
      const res = await fetch(`/api/planet/frame?t=${Date.now()}`, { cache: "no-store" });
      if (!res.ok) return;
      const blob = await res.blob();
      const nextUrl = URL.createObjectURL(blob);
      if (targetTabId) {
        const prevCached = frameCacheRef.current.get(targetTabId);
        frameCacheRef.current.set(targetTabId, nextUrl);
        if (prevCached && prevCached !== nextUrl && prevCached.startsWith("blob:")) {
          URL.revokeObjectURL(prevCached);
        }
      }
      if (!targetTabId || targetTabId === activeTabIdRef.current) {
        setFrameSrc(nextUrl);
      }
    } catch {
      // ignore transient frame fetch error
    } finally {
      frameInFlightRef.current = false;
    }
  }, []);

  const activateOrCreateCdpTab = useCallback(
    async (tabId: string, url: string): Promise<boolean> => {
      const existingTarget = cdpTabsRef.current.get(tabId);
      if (existingTarget) {
        try {
          const res = await fetch("/api/planet/tabs/activate", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ target_id: existingTarget }),
          });
          if (res.ok) {
            const data = (await res.json()) as {
              ok?: boolean;
              tab?: { target_id?: string; title?: string; url?: string };
            };
            if (data.ok) {
              return true;
            }
          }
        } catch {
          // fall through to recreate
        }
        cdpTabsRef.current.delete(tabId);
      }
      // First Chrome tab uses the default Chrome tab; subsequent Chrome tabs open a dedicated CDP target
      if (cdpTabsRef.current.size > 0) {
        if (creatingTabRef.current.has(tabId)) {
          return true;
        }
        creatingTabRef.current.add(tabId);
        try {
          const targetTabObj = tabs.find((t) => t.id === tabId);
          const res = await fetch("/api/planet/tabs/new", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ url, muted: Boolean(targetTabObj?.muted) }),
          });
          if (res.ok) {
            const data = (await res.json()) as {
              ok?: boolean;
              tab?: { target_id?: string; title?: string; url?: string };
            };
            if (data.ok && data.tab?.target_id) {
              cdpTabsRef.current.set(tabId, data.tab.target_id);
              planetModeActions.updateTab(tabId, {
                cdpTargetId: data.tab.target_id,
                title: data.tab.title || undefined,
              });
              lastNavigatedChromeRef.current = `${tabId}::${url}`;
              return true;
            }
          }
        } catch {
          // fallback to single-tab navigate
        } finally {
          creatingTabRef.current.delete(tabId);
        }
      }
      return false;
    },
    [],
  );

  const navigateChrome = useCallback(
    async (tabId: string, url: string) => {
      setLoading(true);
      setChromeError(null);
      try {
        const targetId = cdpTabsRef.current.get(tabId);
        if (targetId) {
          await fetch("/api/planet/tabs/activate", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ target_id: targetId }),
          }).catch(() => {});
        }
        const res = await fetch("/api/planet/navigate", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ url }),
        });
        const data = (await res.json()) as {
          ok?: boolean;
          error?: string;
          snapshot?: { url?: string; title?: string };
        };
        if (!res.ok || !data.ok) {
          setChromeError(data.error ?? "Failed to load page in Chrome");
        } else {
          lastNavigatedChromeRef.current = `${tabId}::${url}`;
          if (!cdpTabsRef.current.has(tabId)) {
            // Capture the active CDP target_id for instant future tab switching
            try {
              const st = await fetch("/api/planet/state");
              if (st.ok) {
                const sd = (await st.json()) as {
                  tabs?: Array<{ target_id: string; active?: boolean }>;
                };
                const activeTarget = sd.tabs?.find((t) => t.active) ?? sd.tabs?.[0];
                if (activeTarget?.target_id) {
                  cdpTabsRef.current.set(tabId, activeTarget.target_id);
                  planetModeActions.updateTab(tabId, { cdpTargetId: activeTarget.target_id });
                }
              }
            } catch {
              // optional
            }
          }
          if (data.snapshot?.title) {
            planetModeActions.updateTab(tabId, {
              title: data.snapshot.title,
              url: data.snapshot.url || url,
            });
          }
          await refreshChromeFrame(tabId);
          await fetchPlanetState();
        }
      } catch (err) {
        setChromeError(err instanceof Error ? err.message : "Chrome connection failed");
      } finally {
        setLoading(false);
      }
    },
    [fetchPlanetState, refreshChromeFrame],
  );

  const syncChromeViewport = useCallback(
    async (force = false) => {
      const el = stageRef.current;
      if (!el) return;
      const rect = el.getBoundingClientRect();
      if (rect.width < 120 || rect.height < 120) return;
      const width = Math.max(320, Math.min(2560, Math.round(rect.width)));
      const height = Math.max(240, Math.min(1600, Math.round(rect.height)));
      viewportRef.current = { width, height };
      const prev = lastSentViewportRef.current;
      if (!force && Math.abs(prev.width - width) < 4 && Math.abs(prev.height - height) < 4) {
        return;
      }
      lastSentViewportRef.current = { width, height };
      try {
        await fetch("/api/planet/input", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ kind: "viewport", width, height }),
        });
        await refreshChromeFrame();
      } catch {
        // ignore transient resize errors
      }
    },
    [refreshChromeFrame],
  );

  // Sync Chrome viewport dynamically to full stage width & height (zero black margins)
  useEffect(() => {
    if (!planetOpen || activeTab?.engine !== "chrome") return;
    let debounceTimer: number | undefined;
    const scheduleSync = (force = false) => {
      if (debounceTimer !== undefined) window.clearTimeout(debounceTimer);
      debounceTimer = window.setTimeout(() => {
        void syncChromeViewport(force);
      }, force ? 20 : 160);
    };
    scheduleSync(true);
    const el = stageRef.current;
    if (!el || typeof ResizeObserver === "undefined") {
      return () => {
        if (debounceTimer !== undefined) window.clearTimeout(debounceTimer);
      };
    }
    const observer = new ResizeObserver(() => scheduleSync(false));
    observer.observe(el);
    return () => {
      observer.disconnect();
      if (debounceTimer !== undefined) window.clearTimeout(debounceTimer);
    };
  }, [planetOpen, glassMode, activeTab?.id, activeTab?.engine, syncChromeViewport]);

  // Sync Chrome engine when switching tabs in Planet Mode (always active in native WebView2 desktop!)
  useEffect(() => {
    const isNative = typeof window !== "undefined" && Boolean((window as unknown as { __ZCODE_NATIVE_PLANET__?: boolean }).__ZCODE_NATIVE_PLANET__);
    if (!planetOpen || !activeTab) return;
    if (!isNative && activeTab.engine !== "chrome") return;
    if (isNative && activeTab.engine !== "chrome") {
      planetModeActions.updateTab(activeTab.id, { engine: "chrome" });
    }
    const key = `${activeTab.id}::${activeTab.url}`;
    void (async () => {
      const switched = await activateOrCreateCdpTab(activeTab.id, activeTab.url);
      if (switched) {
        await syncChromeViewport(true);
        await refreshChromeFrame(activeTab.id);
        return;
      }
      if (lastNavigatedChromeRef.current !== key) {
        await syncChromeViewport(true);
        await navigateChrome(activeTab.id, activeTab.url);
      } else {
        await syncChromeViewport(false);
        await refreshChromeFrame(activeTab.id);
      }
    })();
  }, [
    planetOpen,
    activeTab?.id,
    activeTab?.url,
    activeTab?.engine,
    activateOrCreateCdpTab,
    navigateChrome,
    refreshChromeFrame,
    syncChromeViewport,
  ]);

  // Live frame polling while active tab uses Rust Chrome engine (pauses during intro & when hidden)
  useEffect(() => {
    if (!planetOpen || introPlaying || !activeTab || activeTab.engine !== "chrome") return;
    const intervalMs = glassMode ? 2500 : 520;
    const timer = window.setInterval(() => {
      if (document.hidden) return;
      void refreshChromeFrame(activeTab.id);
    }, intervalMs);
    return () => window.clearInterval(timer);
  }, [planetOpen, introPlaying, glassMode, activeTab?.id, activeTab?.engine, refreshChromeFrame]);

  // Initial profile metadata fetch when Planet Mode opens
  useEffect(() => {
    if (planetOpen) {
      void fetchPlanetState();
    }
  }, [planetOpen, fetchPlanetState]);

  if (!planetOpen) {
    return null;
  }

  const handleSubmitUrl = (e: FormEvent) => {
    e.preventDefault();
    if (!activeTab) return;
    const norm = normalizePlanetUrl(urlInput);
    planetModeActions.updateTab(activeTab.id, {
      url: norm.url,
      title: norm.title,
      engine: norm.engine,
    });
    if (norm.engine === "chrome") {
      void navigateChrome(activeTab.id, norm.url);
    }
  };

  const handleChromeNavAction = async (action: "back" | "forward" | "reload") => {
    if (!activeTab) return;
    const isNative = typeof window !== "undefined" && Boolean((window as unknown as { __ZCODE_NATIVE_PLANET__?: boolean }).__ZCODE_NATIVE_PLANET__);
    if (!isNative && activeTab.engine === "media") {
      if (action === "reload") {
        const cur = activeTab.url;
        planetModeActions.updateTab(activeTab.id, { url: "about:blank" });
        window.setTimeout(() => planetModeActions.updateTab(activeTab.id, { url: cur }), 30);
      }
      return;
    }
    setLoading(true);
    try {
      const res = await fetch("/api/planet/nav", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ action }),
      });
      const data = (await res.json()) as { ok?: boolean; snapshot?: { url?: string; title?: string } };
      if (data.ok && data.snapshot) {
        planetModeActions.updateTab(activeTab.id, {
          url: data.snapshot.url || activeTab.url,
          title: data.snapshot.title || activeTab.title,
        });
      }
      await refreshChromeFrame();
    } finally {
      setLoading(false);
    }
  };

  const sendChromeInput = async (payload: Record<string, unknown>) => {
    if (glassMode) return;
    try {
      await fetch("/api/planet/input", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      });
      window.setTimeout(() => void refreshChromeFrame(), 120);
    } catch {
      // ignore
    }
  };

  const mapPointerCoords = (e: MouseEvent<HTMLImageElement>) => {
    const img = imgRef.current;
    if (!img) return { x: 0, y: 0 };
    const rect = img.getBoundingClientRect();
    const { width, height } = viewportRef.current;
    const x = ((e.clientX - rect.left) / Math.max(rect.width, 1)) * width;
    const y = ((e.clientY - rect.top) / Math.max(rect.height, 1)) * height;
    return { x: Math.round(x), y: Math.round(y) };
  };

  const handleChromeClick = (e: MouseEvent<HTMLImageElement>) => {
    if (glassMode) return;
    canvasFocusRef.current?.focus();
    const { x, y } = mapPointerCoords(e);
    void sendChromeInput({ kind: "click", x, y, button: e.button === 2 ? "right" : "left" });
  };

  const handleChromeWheel = (e: WheelEvent<HTMLImageElement>) => {
    if (glassMode) return;
    const { x, y } = mapPointerCoords(e);
    void sendChromeInput({
      kind: "wheel",
      x,
      y,
      delta_x: e.deltaX,
      delta_y: e.deltaY,
    });
  };

  const handleChromeKeyDown = (e: KeyboardEvent<HTMLDivElement>) => {
    if (glassMode) return;
    if (e.altKey && e.key.toLowerCase() === "g") return;
    e.preventDefault();
    if (e.key.length === 1 && !e.ctrlKey && !e.metaKey) {
      void sendChromeInput({ kind: "text", text: e.key });
    } else {
      void sendChromeInput({ kind: "key", key: e.key });
    }
  };

  const handleImportCookies = async () => {
    setCookiesMsg(null);
    try {
      const res = await fetch("/api/planet/cookies/import", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ raw: cookiesDraft }),
      });
      const data = (await res.json()) as {
        ok?: boolean;
        imported?: number;
        cookieCount?: number;
        error?: string;
      };
      if (!res.ok || !data.ok) {
        setCookiesMsg(data.error ?? "Cookie import failed");
        return;
      }
      planetModeActions.setProfileMeta(data.cookieCount ?? data.imported ?? 0, profileDir);
      setCookiesMsg(`Imported ${data.imported ?? 0} cookies into Chrome profile.`);
      setCookiesDraft("");
      if (activeTab?.engine === "chrome") {
        void handleChromeNavAction("reload");
      }
    } catch (err) {
      setCookiesMsg(err instanceof Error ? err.message : "Import failed");
    }
  };

  const toggleTabEngine = () => {
    if (!activeTab) return;
    const isNative = typeof window !== "undefined" && Boolean((window as unknown as { __ZCODE_NATIVE_PLANET__?: boolean }).__ZCODE_NATIVE_PLANET__);
    if (isNative) {
      planetModeActions.updateTab(activeTab.id, { engine: "chrome" });
      void navigateChrome(activeTab.id, activeTab.url);
      return;
    }
    const nextEngine: PlanetEngine = activeTab.engine === "chrome" ? "media" : "chrome";
    planetModeActions.updateTab(activeTab.id, { engine: nextEngine });
    if (nextEngine === "chrome") {
      void navigateChrome(activeTab.id, activeTab.url);
    }
  };

  return (
    <div
      data-testid="planet-mode-surface"
      aria-hidden={glassMode || undefined}
      data-planet-glass-exiting={glassExiting ? "true" : undefined}
      data-planet-outro={outroPlaying ? "true" : undefined}
      // In Glass mode: outer shell creates NO low z-index stacking context so toolbar stays crisp z-30 above chat,
      // while the stage below dims to glassOpacity at z-0 behind the translucent chat!
      className={cn(
        "absolute inset-0 flex flex-col",
        glassMode
          ? "pointer-events-none bg-transparent"
          : outroPlaying
            ? "planet-surface-in pointer-events-none select-none z-30 bg-background"
            : "planet-surface-in pointer-events-auto opacity-100 z-30 bg-background",
      )}
    >
      {/* Browser Tab Strip + Address Bar (stays crisp & interactive in Glass mode; hidden only via user toggle button) */}
      {!toolbarCollapsed ? (
        <div
          className="relative z-30 flex shrink-0 flex-col border-b border-border pointer-events-auto"
          style={{
            backgroundColor: showTabs
              ? "var(--color-background)"
              : "color-mix(in srgb, var(--color-foreground) 8%, var(--color-background))",
          }}
        >
          {/* Row 1: Browser Tabs (only shown when WorkspaceHeader doesn't already host PlanetTabStrip) */}
          {showTabs ? (
            <div className="flex h-9 items-center gap-1 overflow-x-auto px-2 pt-1">
              {tabs.map((tab) => {
                const isActive = tab.id === activeTab?.id;
                return (
                  <div
                    key={tab.id}
                    onClick={() => planetModeActions.setActiveTab(tab.id)}
                    className={cn(
                      "group flex h-7 max-w-[200px] min-w-[110px] cursor-pointer items-center gap-1.5 rounded-t-lg border border-b-0 px-2.5 text-ui-sm transition-colors",
                      isActive
                        ? "border-border bg-surface text-foreground"
                        : "border-transparent bg-transparent text-foreground-subtle hover:bg-hover hover:text-foreground",
                    )}
                  >
                    {tab.engine === "media" ? (
                      <Play className="size-3 shrink-0 text-foreground-subtle" />
                    ) : (
                      <Globe className="size-3 shrink-0 text-foreground-subtle" />
                    )}
                    <span className="min-w-0 flex-1 truncate font-medium">{tab.title || tab.url}</span>
                    <button
                      type="button"
                      aria-label={tab.muted ? "Unmute tab" : "Mute tab"}
                      title={tab.muted ? "Включить звук вкладки" : "Заглушить вкладку"}
                      onClick={(e) => {
                        e.stopPropagation();
                        planetModeActions.toggleTabMute(tab.id);
                      }}
                      className={cn(
                        "rounded p-0.5 hover:bg-surface-hover transition-opacity",
                        tab.muted
                          ? "text-rose-400 opacity-100"
                          : tab.playingAudio
                            ? "text-foreground opacity-90"
                            : "opacity-0 group-hover:opacity-65 hover:!opacity-100",
                      )}
                    >
                      {tab.muted ? <VolumeX className="size-3" /> : <Volume2 className="size-3" />}
                    </button>
                    <button
                      type="button"
                      aria-label="Close tab"
                      onClick={(e) => {
                        e.stopPropagation();
                        planetModeActions.closeTab(tab.id);
                      }}
                      className="ml-auto rounded p-0.5 opacity-60 hover:bg-surface-hover hover:opacity-100"
                    >
                      <X className="size-3" />
                    </button>
                  </div>
                );
              })}
              <button
                type="button"
                title="New tab"
                onClick={() => planetModeActions.addTab()}
                className="inline-flex size-7 shrink-0 items-center justify-center rounded-lg text-foreground-subtle hover:bg-surface-hover hover:text-foreground"
              >
                <Plus className="size-3.5" />
              </button>

              {/* Quick bookmarks on the right of the tab strip */}
              <div className="ml-auto flex items-center gap-1 pl-2">
                {QUICK_BOOKMARKS.map((bm) => (
                  <button
                    key={bm.label}
                    type="button"
                    onClick={() => {
                      if (!activeTab) return;
                      planetModeActions.updateTab(activeTab.id, {
                        url: bm.url,
                        title: bm.label,
                        engine: bm.engine,
                      });
                      if (bm.engine === "chrome") {
                        void navigateChrome(activeTab.id, bm.url);
                      }
                    }}
                    className="rounded-md px-2 py-0.5 text-ui-xs text-foreground-subtle hover:bg-surface-hover hover:text-foreground transition-colors"
                  >
                    {bm.label}
                  </button>
                ))}
              </div>
            </div>
          ) : null}

          {/* Row 2: Chrome Navigation & Omnibox + Cookies */}
          <div
            className="flex h-10 items-center gap-1.5 px-2.5"
            style={{
              backgroundColor:
                "color-mix(in srgb, var(--color-foreground) 8%, var(--color-background))",
            }}
          >
            <button
              type="button"
              title="Back"
              onClick={() => void handleChromeNavAction("back")}
              className="inline-flex size-7 items-center justify-center rounded-full text-foreground/75 hover:bg-foreground/[0.08] hover:text-foreground transition-colors"
            >
              <ArrowLeft className="size-3.5" strokeWidth={1.75} />
            </button>
            <button
              type="button"
              title="Forward"
              onClick={() => void handleChromeNavAction("forward")}
              className="inline-flex size-7 items-center justify-center rounded-full text-foreground/75 hover:bg-foreground/[0.08] hover:text-foreground transition-colors"
            >
              <ArrowRight className="size-3.5" strokeWidth={1.75} />
            </button>
            <button
              type="button"
              title="Reload"
              onClick={() => void handleChromeNavAction("reload")}
              className="inline-flex size-7 items-center justify-center rounded-full text-foreground/75 hover:bg-foreground/[0.08] hover:text-foreground transition-colors"
            >
              <RotateCw className={cn("size-3.5", loading && "animate-spin")} strokeWidth={1.75} />
            </button>

            <form onSubmit={handleSubmitUrl} className="flex flex-1 items-center">
              <input
                type="text"
                value={urlInput}
                onChange={(e) => setUrlInput(e.target.value)}
                placeholder="Enter URL (e.g. youtube.com/watch?v=... or github.com) or search..."
                className="h-7 w-full rounded-full border border-transparent bg-background/80 px-3.5 font-sans text-[13px] font-normal tracking-[-0.005em] antialiased text-foreground placeholder:text-muted-foreground hover:bg-background focus:border-foreground/20 focus:bg-background focus:outline-none transition-colors"
              />
            </form>

            <button
              type="button"
              title="Switch between Chrome Engine (persistent cookies) and Audio/Video Media Embed"
              onClick={toggleTabEngine}
              className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full border border-foreground/[0.08] bg-background/60 px-2.5 font-sans text-[12px] font-normal tracking-[-0.005em] antialiased text-foreground/80 hover:bg-background hover:text-foreground transition-colors"
            >
              {activeTab?.engine === "media" ? (
                <>
                  <Play className="size-3" />
                  <span>Media Audio</span>
                </>
              ) : (
                <>
                  <Globe className="size-3" />
                  <span>Chrome</span>
                </>
              )}
            </button>

            <button
              type="button"
              title="Import cookies from your real Chrome browser into persistent Planet profile"
              onClick={() => setCookiesModalOpen((v) => !v)}
              className={cn(
                "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full border px-2.5 font-sans text-[12px] font-normal tracking-[-0.005em] antialiased transition-colors",
                cookiesModalOpen
                  ? "border-foreground/20 bg-background text-foreground"
                  : "border-foreground/[0.08] bg-background/60 text-foreground/80 hover:bg-background hover:text-foreground",
              )}
            >
              <Cookie className="size-3" />
              <span>Cookies{cookieCount > 0 ? ` (${cookieCount})` : ""}</span>
            </button>

            <button
              type="button"
              title="Скрыть строку поиска и закладки"
              aria-label="Скрыть строку поиска"
              onClick={() => planetModeActions.toggleToolbarCollapsed()}
              className="inline-flex size-7 shrink-0 items-center justify-center rounded-full text-foreground/65 hover:bg-foreground/[0.08] hover:text-foreground transition-colors"
            >
              <ChevronUp className="size-3.5" strokeWidth={1.75} />
            </button>
          </div>

          {/* Cookie Import Drawer */}
          {cookiesModalOpen ? (
            <div className="planet-drawer-in border-t border-border bg-background px-3 py-2.5">
              <div className="mb-1.5 flex items-center justify-between text-ui-sm">
                <span className="font-medium text-foreground">
                  Import Chrome Cookies (JSON or Netscape cookies.txt)
                </span>
                <span className="font-mono text-ui-xs text-muted-foreground">
                  Profile: {profileDir || ".state/planet-profile"}
                </span>
              </div>
              <textarea
                rows={3}
                value={cookiesDraft}
                onChange={(e) => setCookiesDraft(e.target.value)}
                placeholder='Paste Cookie-Editor JSON array [{"name":"...","value":"...","domain":".youtube.com"}] or Netscape cookies.txt...'
                className="w-full rounded-lg border border-border bg-surface p-2 font-mono text-ui-xs text-foreground placeholder:text-muted-foreground focus:outline-none"
              />
              <div className="mt-2 flex items-center justify-between gap-2">
                <span className="text-ui-xs text-foreground-subtle">
                  {cookiesMsg ?? "Cookies persist automatically in Chrome user-data-dir."}
                </span>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    onClick={() => setCookiesModalOpen(false)}
                    className="rounded-lg border border-border px-2.5 py-1 text-ui-xs text-foreground-subtle hover:bg-surface-hover"
                  >
                    Close
                  </button>
                  <button
                    type="button"
                    onClick={() => void handleImportCookies()}
                    className="rounded-lg border border-border-hover bg-surface-hover px-3 py-1 text-ui-xs font-medium text-foreground hover:bg-selected transition-colors"
                  >
                    Import into Chrome
                  </button>
                </div>
              </div>
            </div>
          ) : null}

          {/* Ultra-thin top shimmer progress bar while Chrome navigates */}
          {loading ? (
            <div
              aria-hidden="true"
              className="planet-loading-bar pointer-events-none absolute right-0 bottom-0 left-0 h-[2px]"
            />
          ) : null}
        </div>
      ) : null}

      {/* Browser Viewport Stage — ALL media tabs stay mounted so video & sound NEVER reset! */}
      <div
        ref={stageRef}
        className={cn(
          "relative z-0 min-h-0 flex-1 overflow-hidden bg-background transition-opacity duration-200 ease-out",
          glassMode && "pointer-events-none select-none",
        )}
        style={glassMode ? { opacity: glassOpacity } : undefined}
      >
        {tabs.map((tab) => {
          const isCurrent = tab.id === activeTab?.id;
          if (tab.engine === "media") {
            return (
              <iframe
                key={tab.id}
                src={resolveEmbedSrc(tab.url)}
                title={tab.title || "Planet media tab"}
                allow="autoplay; encrypted-media; picture-in-picture; fullscreen; clipboard-read; clipboard-write"
                allowFullScreen
                className={cn(
                  "absolute inset-0 h-full w-full border-0 bg-background",
                  isCurrent ? "visible" : "invisible pointer-events-none",
                  glassMode && "pointer-events-none",
                )}
              />
            );
          }

          if (!isCurrent) return null;
          return (
            <div
              key={tab.id}
              ref={canvasFocusRef}
              tabIndex={glassMode ? -1 : 0}
              onKeyDown={handleChromeKeyDown}
              className="relative flex h-full w-full items-center justify-center overflow-hidden bg-background focus:outline-none"
            >
              {chromeError ? (
                <div className="max-w-md rounded-xl border border-border bg-card p-4 text-ui-sm text-foreground">
                  <div className="mb-1 font-medium">Chrome page load error</div>
                  <div className="font-mono text-ui-xs text-foreground-subtle">{chromeError}</div>
                </div>
              ) : frameSrc ? (
                <img
                  ref={imgRef}
                  src={frameSrc}
                  alt={tab.title || "Chrome viewport"}
                  draggable={false}
                  onClick={handleChromeClick}
                  onWheel={handleChromeWheel}
                  className={cn(
                    "block h-full w-full object-fill",
                    glassMode ? "pointer-events-none" : "cursor-pointer",
                  )}
                />
              ) : (
                <div className="flex flex-col items-center gap-2 text-ui-caption text-foreground-subtle">
                  <Globe className="size-6 opacity-60" />
                  <span>Loading Chrome ({tab.url})...</span>
                </div>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}

/** Glass controls now live directly inside the header Glass mode icon popover. */
export function PlanetGlassFloatingBar() {
  return null;
}
