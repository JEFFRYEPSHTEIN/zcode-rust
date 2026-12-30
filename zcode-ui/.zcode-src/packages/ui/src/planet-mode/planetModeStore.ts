import { useSyncExternalStore } from "react";

export type PlanetEngine = "chrome" | "media";

export interface PlanetTab {
  id: string;
  title: string;
  url: string;
  engine: PlanetEngine;
  cdpTargetId?: string;
  muted?: boolean;
  playingAudio?: boolean;
}

export interface PlanetModeState {
  planetOpen: boolean;
  browserActive: boolean;
  introPlaying: boolean;
  outroPlaying: boolean;
  glassMode: boolean;
  glassExiting: boolean;
  glassOpacity: number; // 0 .. 0.90 (browser visibility behind glass)
  glassFps: number; // 30 .. 120 (live Glass capture target FPS)
  toolbarCollapsed: boolean;
  agentReadyPulse: boolean;
  tabs: PlanetTab[];
  activeTabId: string;
  cookieCount: number;
  profileDir: string;
}

const STORAGE_KEY = "zcode-planet-mode-v1";

function toMediaEmbedUrl(rawUrl: string): string | null {
  try {
    const u = new URL(rawUrl);
    const host = u.hostname.replace(/^www\./, "").toLowerCase();
    if (host === "youtube.com" || host === "m.youtube.com") {
      if (u.pathname === "/watch" && u.searchParams.get("v")) {
        const vid = u.searchParams.get("v");
        return `https://www.youtube.com/embed/${vid}?autoplay=0&rel=0`;
      }
      if (u.pathname.startsWith("/shorts/")) {
        const vid = u.pathname.split("/")[2];
        if (vid) return `https://www.youtube.com/embed/${vid}?autoplay=0&rel=0`;
      }
      if (u.pathname.startsWith("/embed/")) {
        return rawUrl;
      }
    }
    if (host === "youtu.be") {
      const vid = u.pathname.replace(/^\//, "").split("/")[0];
      if (vid) return `https://www.youtube.com/embed/${vid}?autoplay=0&rel=0`;
    }
    if (host === "localhost" || host === "127.0.0.1") {
      return rawUrl;
    }
  } catch {
    return null;
  }
  return null;
}

export function normalizePlanetUrl(raw: string): { url: string; engine: PlanetEngine; title: string } {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "about:blank") {
    return { url: "https://www.google.com", engine: "chrome", title: "Google" };
  }
  let url = trimmed;
  if (!/^https?:\/\//i.test(url)) {
    if (url.includes(".") && !url.includes(" ")) {
      url = `https://${url}`;
    } else {
      url = `https://www.google.com/search?q=${encodeURIComponent(url)}`;
    }
  }
  const isNativeDesktop = typeof window !== "undefined" && Boolean((window as unknown as { __ZCODE_NATIVE_PLANET__?: boolean }).__ZCODE_NATIVE_PLANET__);
  const embed = isNativeDesktop ? null : toMediaEmbedUrl(url);
  const engine: PlanetEngine = embed ? "media" : "chrome";
  let title = url;
  try {
    title = new URL(url).hostname.replace(/^www\./, "");
  } catch {
    // keep raw
  }
  return { url, engine, title };
}

export function resolveEmbedSrc(url: string): string {
  return toMediaEmbedUrl(url) ?? url;
}

function loadInitialTabs(): { tabs: PlanetTab[]; activeTabId: string; glassOpacity: number; glassFps: number; toolbarCollapsed: boolean } {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (raw) {
      const parsed = JSON.parse(raw) as Partial<{
        tabs: PlanetTab[];
        activeTabId: string;
        glassOpacity: number;
        glassFps: number;
        toolbarCollapsed: boolean;
      }>;
      if (Array.isArray(parsed.tabs) && parsed.tabs.length > 0) {
        const active =
          parsed.activeTabId && parsed.tabs.some((t) => t.id === parsed.activeTabId)
            ? parsed.activeTabId
            : parsed.tabs[0].id;
        const cleanedTabs = parsed.tabs.map(({ cdpTargetId: _cid, playingAudio: _pa, ...rest }) => ({
          ...rest,
          engine: "chrome" as PlanetEngine,
        }));
        return {
          tabs: cleanedTabs,
          activeTabId: active,
          glassOpacity:
            typeof parsed.glassOpacity === "number"
              ? Math.min(0.9, Math.max(0, parsed.glassOpacity))
              : 0.75,
          glassFps:
            typeof parsed.glassFps === "number"
              ? Math.min(120, Math.max(30, Math.round(parsed.glassFps)))
              : 30,
          toolbarCollapsed: Boolean(parsed.toolbarCollapsed),
        };
      }
    }
  } catch {
    // ignore storage errors
  }
  const initialTab: PlanetTab = {
    id: "planet-tab-1",
    title: "Google",
    url: "https://www.google.com",
    engine: "chrome",
  };
  return { tabs: [initialTab], activeTabId: initialTab.id, glassOpacity: 0.75, glassFps: 30, toolbarCollapsed: false };
}

const init = loadInitialTabs();

let glassExitTimer: number | null = null;
function clearGlassExitTimer() {
  if (glassExitTimer !== null) {
    window.clearTimeout(glassExitTimer);
    glassExitTimer = null;
  }
}
function prefersReducedMotion(): boolean {
  return typeof window !== "undefined" && Boolean(window.matchMedia?.("(prefers-reduced-motion: reduce)").matches);
}

let state: PlanetModeState = {
  planetOpen: false,
  browserActive: false,
  introPlaying: false,
  outroPlaying: false,
  glassMode: false,
  glassExiting: false,
  glassOpacity: init.glassOpacity,
  glassFps: init.glassFps,
  toolbarCollapsed: init.toolbarCollapsed,
  agentReadyPulse: false,
  tabs: init.tabs,
  activeTabId: init.activeTabId,
  cookieCount: 0,
  profileDir: "",
};

function applyGlassOpacity(value: number) {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  root.style.setProperty("--zcode-glass-bg", String(value));
  root.toggleAttribute("data-glass-low-opacity", value < 0.05);
}

applyGlassOpacity(init.glassOpacity);

const listeners = new Set<() => void>();

function emit() {
  try {
    localStorage.setItem(
      STORAGE_KEY,
      JSON.stringify({
        tabs: state.tabs.map(({ cdpTargetId: _cid, playingAudio: _pa, ...rest }) => rest),
        activeTabId: state.activeTabId,
        glassOpacity: state.glassOpacity,
        glassFps: state.glassFps,
        toolbarCollapsed: state.toolbarCollapsed,
      }),
    );
  } catch {
    // ignore
  }
  for (const l of listeners) l();
}

export const planetModeActions = {
  togglePlanetMode() {
    clearGlassExitTimer();
    if (state.outroPlaying) {
      this.finishOutro();
      return;
    }
    if (state.planetOpen) {
      if (prefersReducedMotion()) {
        state = {
          ...state,
          planetOpen: false,
          introPlaying: false,
          outroPlaying: false,
          glassMode: false,
          glassExiting: false,
          agentReadyPulse: false,
        };
      } else {
        state = {
          ...state,
          planetOpen: true,
          introPlaying: false,
          outroPlaying: true,
          glassMode: false,
          glassExiting: false,
          agentReadyPulse: false,
        };
      }
    } else {
      state = {
        ...state,
        planetOpen: true,
        browserActive: true,
        introPlaying: true,
        outroPlaying: false,
        glassMode: false,
        glassExiting: false,
        agentReadyPulse: false,
      };
    }
    emit();
  },
  shutdownBrowser() {
    clearGlassExitTimer();
    const cleanedTabs = state.tabs.map(({ cdpTargetId: _cid, playingAudio: _pa, ...rest }) => rest);
    state = {
      ...state,
      planetOpen: false,
      browserActive: false,
      introPlaying: false,
      outroPlaying: false,
      glassMode: false,
      glassExiting: false,
      agentReadyPulse: false,
      tabs: cleanedTabs,
    };
    emit();
    if (typeof window !== "undefined") {
      try {
        (window as unknown as { __zcodeNativePlanetShutdown?: () => void }).__zcodeNativePlanetShutdown?.();
      } catch {
        // ignore native bridge errors
      }
      window.dispatchEvent(new CustomEvent("zcode:planet-shutdown"));
    }
  },
  setPlanetOpen(open: boolean) {
    if (!open) {
      clearGlassExitTimer();
      if (state.planetOpen && !state.outroPlaying && !prefersReducedMotion()) {
        state = {
          ...state,
          planetOpen: true,
          introPlaying: false,
          outroPlaying: true,
          glassMode: false,
          glassExiting: false,
          agentReadyPulse: false,
        };
        emit();
        return;
      }
    }
    state = {
      ...state,
      planetOpen: open,
      browserActive: open ? true : state.browserActive,
      introPlaying: open ? !state.planetOpen && !state.glassMode : false,
      outroPlaying: open ? false : state.outroPlaying,
      glassMode: open ? state.glassMode : false,
      glassExiting: open ? state.glassExiting : false,
      agentReadyPulse: false,
    };
    emit();
  },
  setIntroPlaying(playing: boolean) {
    if (state.introPlaying !== playing) {
      state = { ...state, introPlaying: playing };
      emit();
    }
  },
  revealChatDuringOutro() {
    if (state.planetOpen && state.outroPlaying) {
      state = {
        ...state,
        planetOpen: false,
        introPlaying: false,
        glassMode: false,
        glassExiting: false,
        agentReadyPulse: false,
      };
      emit();
    }
  },
  finishOutro() {
    clearGlassExitTimer();
    if (state.planetOpen || state.outroPlaying) {
      state = {
        ...state,
        planetOpen: false,
        introPlaying: false,
        outroPlaying: false,
        glassMode: false,
        glassExiting: false,
        agentReadyPulse: false,
      };
      emit();
    }
  },
  finishGlassExit() {
    clearGlassExitTimer();
    if (state.glassExiting) {
      state = { ...state, glassExiting: false };
      emit();
    }
  },
  toggleGlassMode() {
    if (!state.planetOpen) {
      clearGlassExitTimer();
      state = {
        ...state,
        planetOpen: true,
        browserActive: true,
        introPlaying: false,
        glassMode: true,
        glassExiting: false,
        agentReadyPulse: false,
      };
      emit();
      return;
    }
    this.setGlassMode(!state.glassMode);
  },
  setGlassMode(glass: boolean) {
    if (!state.planetOpen && glass) {
      clearGlassExitTimer();
      state = {
        ...state,
        planetOpen: true,
        introPlaying: false,
        glassMode: true,
        glassExiting: false,
        agentReadyPulse: false,
      };
      emit();
      return;
    }
    if (!glass && state.planetOpen && state.glassMode && !prefersReducedMotion()) {
      clearGlassExitTimer();
      state = {
        ...state,
        introPlaying: false,
        glassMode: false,
        glassExiting: true,
        agentReadyPulse: false,
      };
      glassExitTimer = window.setTimeout(() => {
        planetModeActions.finishGlassExit();
      }, 560);
      emit();
      return;
    }
    clearGlassExitTimer();
    state = {
      ...state,
      introPlaying: false,
      glassMode: glass,
      glassExiting: false,
      agentReadyPulse: false,
    };
    emit();
  },
  setGlassOpacity(opacity: number) {
    const clamped = Math.min(0.9, Math.max(0, opacity));
    state = { ...state, glassOpacity: clamped };
    applyGlassOpacity(clamped);
    try {
      localStorage.setItem("zcode.native.glassBg", String(clamped));
    } catch {}
    emit();
  },
  setGlassFps(fps: number) {
    const clamped = Math.min(120, Math.max(30, Math.round(fps)));
    if (state.glassFps !== clamped) {
      state = { ...state, glassFps: clamped };
      try {
        localStorage.setItem("zcode.planet.glassFps", String(clamped));
      } catch {
        // ignore
      }
      if (typeof document !== "undefined") {
        document.documentElement.dataset.zcodeGlassFps = String(clamped);
      }
      if (typeof document !== "undefined") {
  document.documentElement.dataset.zcodeGlassFps = String(init.glassFps);
}
if (typeof window !== "undefined") {
        window.dispatchEvent(new CustomEvent("zcode-glass-fps", { detail: clamped }));
      }
      emit();
    }
  },
  toggleToolbarCollapsed() {
    state = { ...state, toolbarCollapsed: !state.toolbarCollapsed };
    emit();
  },
  pulseAgentReady() {
    if (state.planetOpen && !state.glassMode) {
      state = { ...state, agentReadyPulse: true };
      emit();
    }
  },
  setActiveTab(tabId: string) {
    if (state.tabs.some((t) => t.id === tabId)) {
      state = { ...state, activeTabId: tabId };
      emit();
    }
  },
  addTab(rawUrl?: string, forcedEngine?: PlanetEngine): PlanetTab {
    const norm = rawUrl
      ? normalizePlanetUrl(rawUrl)
      : { url: "https://www.google.com", engine: "chrome" as PlanetEngine, title: "New tab" };
    const id = `planet-tab-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
    const tab: PlanetTab = {
      id,
      title: norm.title,
      url: norm.url,
      engine: forcedEngine ?? norm.engine,
    };
    state = {
      ...state,
      tabs: [...state.tabs, tab],
      activeTabId: id,
    };
    emit();
    return tab;
  },
  closeTab(tabId: string) {
    const next = state.tabs.filter((t) => t.id !== tabId);
    if (next.length === 0) {
      const fallback: PlanetTab = {
        id: `planet-tab-${Date.now().toString(36)}`,
        title: "Google",
        url: "https://www.google.com",
        engine: "chrome",
      };
      state = { ...state, tabs: [fallback], activeTabId: fallback.id };
    } else {
      const nextActive = state.activeTabId === tabId ? next[next.length - 1].id : state.activeTabId;
      state = { ...state, tabs: next, activeTabId: nextActive };
    }
    emit();
  },
  updateTab(tabId: string, patch: Partial<PlanetTab>) {
    state = {
      ...state,
      tabs: state.tabs.map((t) => (t.id === tabId ? { ...t, ...patch } : t)),
    };
    emit();
  },
  toggleTabMute(tabId: string) {
    const target = state.tabs.find((t) => t.id === tabId);
    if (!target) return;
    const nextMuted = !target.muted;
    state = {
      ...state,
      tabs: state.tabs.map((t) => (t.id === tabId ? { ...t, muted: nextMuted } : t)),
    };
    emit();
    const targetId = target.cdpTargetId || (state.activeTabId === tabId ? "" : "");
    if (typeof fetch === "function") {
      void fetch("/api/planet/tabs/mute", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          target_id: target.cdpTargetId ?? (state.activeTabId === tabId ? "__active__" : ""),
          muted: nextMuted,
        }),
      }).catch(() => {});
    }
    void targetId;
  },
  syncNativeTabMeta(targetId: string, meta: { url?: string; title?: string }) {
    let changed = false;
    const nextTabs = state.tabs.map((t) => {
      const matched =
        (t.cdpTargetId && t.cdpTargetId === targetId) ||
        (!t.cdpTargetId && t.id === state.activeTabId);
      if (!matched) return t;
      const nextUrl = meta.url && meta.url.trim() ? meta.url : t.url;
      const nextTitle = meta.title && meta.title.trim() ? meta.title : t.title;
      if (nextUrl === t.url && nextTitle === t.title) return t;
      changed = true;
      return { ...t, url: nextUrl, title: nextTitle };
    });
    if (changed) {
      state = { ...state, tabs: nextTabs };
      emit();
    }
  },
  setTabAudioState(targetId: string, audio: { playingAudio?: boolean; muted?: boolean }) {
    let changed = false;
    const nextTabs = state.tabs.map((t) => {
      const matched =
        (t.cdpTargetId && t.cdpTargetId === targetId) ||
        (!t.cdpTargetId && t.id === state.activeTabId);
      if (!matched) return t;
      const nextPlaying = audio.playingAudio ?? t.playingAudio;
      const nextMuted = audio.muted ?? t.muted;
      if (nextPlaying === t.playingAudio && nextMuted === t.muted) return t;
      changed = true;
      return { ...t, playingAudio: nextPlaying, muted: nextMuted };
    });
    if (changed) {
      state = { ...state, tabs: nextTabs };
      emit();
    }
  },
  setProfileMeta(cookieCount: number, profileDir: string) {
    state = { ...state, cookieCount, profileDir };
    emit();
  },
};

if (typeof window !== "undefined") {
  const w = window as unknown as {
    __zcodePlanetStoreAudioSync?: (payload: {
      tabId?: string;
      playingAudio?: boolean;
      muted?: boolean;
    }) => void;
    __zcodePlanetStoreMetaSync?: (payload: {
      tabId?: string;
      url?: string | null;
      title?: string | null;
    }) => void;
  };
  w.__zcodePlanetStoreAudioSync = (payload) => {
    if (!payload || !payload.tabId) return;
    planetModeActions.setTabAudioState(payload.tabId, {
      playingAudio: typeof payload.playingAudio === "boolean" ? payload.playingAudio : undefined,
      muted: typeof payload.muted === "boolean" ? payload.muted : undefined,
    });
  };
  w.__zcodePlanetStoreMetaSync = (payload) => {
    if (!payload || !payload.tabId) return;
    planetModeActions.syncNativeTabMeta(payload.tabId, {
      url: typeof payload.url === "string" ? payload.url : undefined,
      title: typeof payload.title === "string" ? payload.title : undefined,
    });
  };
}

export function usePlanetMode(): PlanetModeState {
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => listeners.delete(cb);
    },
    () => state,
    () => state,
  );
}
