(() => {
  if (window.__ZCODE_NATIVE_PLANET__) return;
  window.__ZCODE_NATIVE_PLANET__ = true;

  const SYNC_BRIDGE = "http://127.0.0.1:41740";
  // A dialog can hide a still-open panel, and Glass hides the child host.
  // PlanetModeSurface is mounted for the lifetime of planetOpen.
  const planetIsOpen = () => Boolean(document.querySelector(
    '[data-testid="planet-mode-surface"], [data-testid="planet-mode-toggle"][aria-pressed="true"]'
  ));
  const post = (payload) => {
    if (payload.cmd === "sync") payload.planet_open = planetIsOpen();
    try {
      window.ipc && window.ipc.postMessage(JSON.stringify(payload));
    } catch {}
  };

  if (window === window.top && location.hostname === "127.0.0.1" && window.ipc) {
    let pending = null;
    let serial = 0;
    window.__zcodePickFolders = (multiple) => new Promise((resolve, reject) => {
      if (pending) return resolve([]);
      const id = ++serial;
      pending = { id, resolve, reject };
      try {
        window.ipc.postMessage(JSON.stringify({ cmd: "pickFolders", id, multiple }));
      } catch (error) {
        pending = null;
        reject(error);
      }
    });
    window.__zcodeFoldersPicked = (id, paths) => {
      if (!pending || pending.id !== id) return;
      const request = pending;
      pending = null;
      if (Array.isArray(paths)) request.resolve(paths);
      else request.reject(new Error("Не удалось открыть окно выбора папки Windows"));
    };
  }

  const tabs = new Map();
  let activeTargetId = "wv-1";
  let nextSeq = 2;
  let lastSyncKey = "";
  let bookmarks = [];
  let bookmarksLoaded = false;
  let glassActive = false;
  let glassEntering = false;
  let glassExiting = false;
  let planetOutroActive = false;
  let planetOutroPendingTimer = 0;
  let glassExitTimer = 0;
  let glassPendingTimer = 0;
  let glassPendingSize = { w: 1280, h: 760 };
  let glassCaptureInFlight = false;
  let glassCaptureStartedAt = 0;
  let glassUnchangedStreak = 0;
  let glassNextCaptureAt = 0;
  let lastBrowserVisible = false;
  let glassBgOpacity = (() => {
    try {
      const saved = parseFloat(localStorage.getItem("zcode.native.glassBg") || "");
      if (Number.isFinite(saved) && saved >= 0 && saved <= 0.9) return saved;
    } catch {}
    return 0.75;
  })();

  const syncGlassDimVar = (explicitOpacity) => {
    let op = typeof explicitOpacity === "number" && Number.isFinite(explicitOpacity)
      ? explicitOpacity
      : NaN;
    if (!Number.isFinite(op)) {
      const cssVar = parseFloat(document.documentElement.style.getPropertyValue("--zcode-glass-bg") || "");
      if (Number.isFinite(cssVar) && cssVar >= 0 && cssVar <= 0.95) {
        op = cssVar;
      }
    }
    if (!Number.isFinite(op)) {
      try {
        const raw = localStorage.getItem("zcode-planet-mode-v1");
        if (raw) {
          const parsed = JSON.parse(raw);
          if (typeof parsed.glassOpacity === "number" && Number.isFinite(parsed.glassOpacity)) {
            op = parsed.glassOpacity;
          }
        }
      } catch {}
    }
    if (!Number.isFinite(op)) op = glassBgOpacity;
    op = Math.min(0.92, Math.max(0, op));
    const dim = Math.min(1, Math.max(0.08, 1 - op));
    document.documentElement.style.setProperty("--zcode-glass-dim", dim.toFixed(3));
  };

  const applyGlassBgVar = () => {
    if (!document.documentElement.style.getPropertyValue("--zcode-glass-bg")) {
      document.documentElement.style.setProperty("--zcode-glass-bg", String(glassBgOpacity));
    }
    syncGlassDimVar();
  };

  let savedColorScheme = "";
  let savedMetaColorScheme = null;
  let dwmGlassClassApplied = false;

  const markGlassAncestors = () => {
    document.querySelectorAll('[data-zcode-glass-ancestor="true"]').forEach((el) => {
      el.removeAttribute("data-zcode-glass-ancestor");
    });
    const targets = document.querySelectorAll(
      '[data-planet-glass="true"], [data-testid="planet-mode-surface"], [data-zcode-settings-layer="true"], [data-zcode-settings-glass-stage="true"]'
    );
    targets.forEach((target) => {
      let p = target.parentElement;
      while (p && p !== document.documentElement) {
        p.setAttribute("data-zcode-glass-ancestor", "true");
        p = p.parentElement;
      }
    });
  };

  const setDwmGlassActive = (active) => {
    const root = document.documentElement;
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (active) {
      if (!dwmGlassClassApplied) {
        savedColorScheme = root.style.colorScheme || "";
        savedMetaColorScheme = meta ? meta.getAttribute("content") : null;
        dwmGlassClassApplied = true;
      }
      root.classList.add("zcode-dwm-glass");
      if (root.style.colorScheme !== "normal") {
        root.style.colorScheme = "normal";
      }
      if (meta && meta.getAttribute("content") !== "normal") {
        meta.setAttribute("content", "normal");
      }
      markGlassAncestors();
    } else if (dwmGlassClassApplied) {
      dwmGlassClassApplied = false;
      root.classList.remove("zcode-dwm-glass");
      if (savedColorScheme) {
        root.style.colorScheme = savedColorScheme;
      } else if (root.classList.contains("dark")) {
        root.style.colorScheme = "dark";
      } else {
        root.style.removeProperty("color-scheme");
      }
      if (meta && savedMetaColorScheme !== null) {
        meta.setAttribute("content", savedMetaColorScheme);
      }
      document.querySelectorAll('[data-zcode-glass-ancestor="true"]').forEach((el) => {
        el.removeAttribute("data-zcode-glass-ancestor");
      });
    } else {
      root.classList.remove("zcode-dwm-glass");
    }
  };

  const ensureGlassStyles = () => {
    applyGlassBgVar();
    if (document.getElementById("zcode-native-glass-css")) return;
    const style = document.createElement("style");
    style.id = "zcode-native-glass-css";
    style.textContent = `
      html, body {
        background-color: var(--background, #161616);
      }
      html:not(.dark),
      html:not(.dark) body {
        background-color: var(--background, #f8f8f8);
      }
      html.zcode-dwm-glass,
      html.zcode-dwm-glass[data-zcode-browser-theme-surface] {
        color-scheme: normal !important;
      }
      html.dark.zcode-dwm-glass [data-planet-glass="true"],
      html.dark.zcode-dwm-glass [data-testid="planet-mode-surface"] > :not(:last-child) {
        color-scheme: dark;
      }
      html:not(.dark).zcode-dwm-glass [data-planet-glass="true"],
      html:not(.dark).zcode-dwm-glass [data-testid="planet-mode-surface"] > :not(:last-child) {
        color-scheme: light;
      }
      html.zcode-dwm-glass,
      html.zcode-dwm-glass[data-zcode-browser-theme-surface],
      html.zcode-dwm-glass[data-zcode-browser-theme-surface] body,
      html.zcode-dwm-glass[data-zcode-browser-theme-surface] #root,
      html.zcode-dwm-glass body,
      html.zcode-dwm-glass #root,
      html.zcode-dwm-glass #root > div,
      html.zcode-dwm-glass [data-zcode-glass-ancestor="true"],
      html.zcode-dwm-glass [data-workspace-conversation-frame="true"] {
        background: transparent !important;
        background-color: transparent !important;
        border-radius: 0 !important;
        border: 0 !important;
        box-shadow: none !important;
      }
      html.zcode-dwm-glass #content {
        padding: 0 !important;
      }
      html.zcode-dwm-glass #content > div.\[app-region\:drag\]:first-child {
        display: none !important;
      }
      html.zcode-dwm-glass [data-testid="resizable-handle"] {
        background-color: var(--background, #161616) !important;
      }
      html:not(.dark).zcode-dwm-glass [data-testid="resizable-handle"] {
        background-color: var(--background, #f8f8f8) !important;
      }
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][aria-hidden="true"],
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"] {
        background: transparent !important;
        background-color: transparent !important;
        opacity: 1 !important;
        transform: none !important;
        transition: none !important;
      }
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][aria-hidden="true"] > :last-child,
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][aria-hidden="true"] > :last-child *,
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"] > :last-child,
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"] > :last-child *,
      html.zcode-dwm-glass [data-zcode-settings-layer="true"][data-planet-settings-glass="true"],
      html.zcode-dwm-glass [data-zcode-settings-glass-stage="true"],
      html.zcode-dwm-glass [data-zcode-settings-glass-stage="true"] * {
        background: transparent !important;
        background-color: transparent !important;
      }
      html.zcode-dwm-glass [data-testid="planet-mode-surface"] > :not(:last-child),
      html.zcode-dwm-glass [data-zcode-bookmarks-bar="true"],
      html.zcode-dwm-glass header,
      html.zcode-dwm-glass [data-testid="workspace-header"],
      html.zcode-dwm-glass #sidebar {
        background-color: var(--background, #161616) !important;
      }
      html:not(.dark).zcode-dwm-glass [data-testid="planet-mode-surface"] > :not(:last-child),
      html:not(.dark).zcode-dwm-glass [data-zcode-bookmarks-bar="true"],
      html:not(.dark).zcode-dwm-glass header,
      html:not(.dark).zcode-dwm-glass [data-testid="workspace-header"],
      html:not(.dark).zcode-dwm-glass #sidebar {
        background-color: var(--background, #f8f8f8) !important;
      }
      [data-radix-popper-content-wrapper],
      [data-slot="select-content"],
      [data-slot="popover-content"],
      [data-slot="dropdown-menu-content"] {
        z-index: 99999 !important;
      }
      [data-slot="dialog-overlay"],
      [data-slot="alert-dialog-overlay"] {
        z-index: 99980 !important;
      }
      [data-slot="dialog-content"],
      [data-slot="alert-dialog-content"] {
        z-index: 99990 !important;
      }
      html.zcode-dwm-glass [data-planet-glass="true"] {
        background-color: rgba(14, 14, 16, var(--zcode-glass-dim, 0.35)) !important;
        -webkit-backdrop-filter: none !important;
        backdrop-filter: none !important;
        transform-origin: center center;
      }
      html:not(.dark).zcode-dwm-glass [data-planet-glass="true"] {
        background-color: rgba(246, 247, 250, var(--zcode-glass-dim, 0.45)) !important;
      }
      html.zcode-dwm-glass [data-planet-glass="true"] .bg-background,
      html.zcode-dwm-glass [data-planet-glass="true"] .bg-background-alt,
      html.zcode-dwm-glass [data-planet-glass="true"] main,
      html.zcode-dwm-glass [data-planet-glass="true"] aside {
        background-color: transparent !important;
      }
      [data-planet-glass="true"] .bg-surface,
      [data-planet-glass="true"] .bg-panel,
      [data-planet-glass="true"] .bg-card,
      [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-surface,
      [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-panel,
      [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-card {
        background-color: rgba(20, 20, 22, 0.78) !important;
        -webkit-backdrop-filter: blur(10px) !important;
        backdrop-filter: blur(10px) !important;
      }
      html:not(.dark) [data-planet-glass="true"] .bg-surface,
      html:not(.dark) [data-planet-glass="true"] .bg-panel,
      html:not(.dark) [data-planet-glass="true"] .bg-card,
      html:not(.dark) [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-surface,
      html:not(.dark) [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-panel,
      html:not(.dark) [data-zcode-settings-layer="true"] [data-planet-glass="true"] .bg-card {
        background-color: rgba(255, 255, 255, 0.86) !important;
      }
      [data-zcode-settings-glass-stage="true"] {
        background-color: var(--background, #161616) !important;
        opacity: var(--zcode-glass-bg, 0.75) !important;
        transform: none !important;
        transition: opacity 260ms cubic-bezier(0.16, 1, 0.3, 1) !important;
      }
      [data-zcode-settings-glass-stage="true"].zcode-glass-prep {
        opacity: 1 !important;
        transform: none !important;
        transition: none !important;
      }
      [data-zcode-settings-layer="true"][data-planet-glass-exiting="true"] [data-zcode-settings-glass-stage="true"] {
        transition: opacity 240ms cubic-bezier(0.22, 1, 0.36, 1) !important;
      }
      [data-zcode-settings-layer="true"][data-planet-glass-exiting="true"] [data-zcode-settings-glass-stage="true"].zcode-glass-exit-go {
        opacity: 0 !important;
        transform: none !important;
      }
      /* Disable inner backdrop-filter during active wave/exit transitions for silky 60/120 FPS GPU compositing */
      [data-planet-glass="true"].zcode-glass-wave-prep .bg-surface,
      [data-planet-glass="true"].zcode-glass-wave-prep .bg-panel,
      [data-planet-glass="true"].zcode-glass-wave-prep .bg-card,
      [data-planet-glass="true"].zcode-glass-wave-go .bg-surface,
      [data-planet-glass="true"].zcode-glass-wave-go .bg-panel,
      [data-planet-glass="true"].zcode-glass-wave-go .bg-card,
      [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-surface,
      [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-panel,
      [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-card {
        background-color: rgba(20, 20, 22, 0.84) !important;
        -webkit-backdrop-filter: none !important;
        backdrop-filter: none !important;
      }
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-prep .bg-surface,
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-prep .bg-panel,
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-prep .bg-card,
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-go .bg-surface,
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-go .bg-panel,
      html:not(.dark) [data-planet-glass="true"].zcode-glass-wave-go .bg-card,
      html:not(.dark) [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-surface,
      html:not(.dark) [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-panel,
      html:not(.dark) [data-planet-glass="true"][data-planet-glass-exiting="true"] .bg-card {
        background-color: rgba(255, 255, 255, 0.9) !important;
      }
      [data-testid="planet-mode-surface"][aria-hidden="true"] {
        background-color: transparent !important;
        opacity: 1 !important;
        transform: none !important;
        filter: none !important;
        transition: none !important;
      }
      [data-testid="planet-mode-surface"][aria-hidden="true"].zcode-glass-prep {
        opacity: 1 !important;
        transform: none !important;
        transition: none !important;
      }
      /* 100% GPU compositor-thread Glass entrance (zero clip-path mask rasterization!) */
      [data-planet-glass="true"].zcode-glass-wave-prep {
        contain: layout paint style !important;
        transition: none !important;
        transform: translate3d(0, -6px, 0) scale3d(0.972, 0.972, 1) !important;
        opacity: 0 !important;
        will-change: transform, opacity;
      }
      [data-planet-glass="true"].zcode-glass-wave-go {
        contain: layout paint style !important;
        transition:
          transform 560ms cubic-bezier(0.16, 1, 0.3, 1),
          opacity 440ms cubic-bezier(0.22, 1, 0.36, 1) !important;
        transform: translate3d(0, 0, 0) scale3d(1, 1, 1) !important;
        opacity: 1 !important;
        will-change: transform, opacity;
      }
      [data-planet-glass="true"][data-planet-glass-exiting="true"] {
        contain: layout paint style !important;
        pointer-events: none !important;
        z-index: 62 !important;
        will-change: transform, opacity;
      }
      [data-planet-glass="true"][data-planet-glass-exiting="true"].zcode-glass-exit-prep {
        transition: none !important;
        transform: translate3d(0, 0, 0) scale3d(1, 1, 1) !important;
        opacity: 1 !important;
      }
      [data-planet-glass="true"][data-planet-glass-exiting="true"].zcode-glass-exit-go {
        transition:
          transform 480ms cubic-bezier(0.22, 1, 0.36, 1),
          opacity 420ms cubic-bezier(0.32, 0, 0.2, 1) !important;
        transform: translate3d(0, -6px, 0) scale3d(0.972, 0.972, 1) !important;
        opacity: 0 !important;
      }
      [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"] {
        background-color: #161616 !important;
        opacity: var(--zcode-glass-bg, 0.75) !important;
        transform: scale3d(0.965, 0.965, 1);
        transform-origin: center center;
        filter: none !important;
        pointer-events: none !important;
        user-select: none !important;
        will-change: transform, opacity;
        transition:
          transform 480ms cubic-bezier(0.22, 1, 0.36, 1),
          opacity 460ms cubic-bezier(0.22, 1, 0.36, 1) !important;
      }
      [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"].zcode-glass-exit-go {
        opacity: 1 !important;
        transform: scale3d(1, 1, 1) !important;
      }
      /* Native DWM Transparent Glass cascade overrides (must be last in stylesheet!) */
      html.zcode-dwm-glass,
      html.zcode-dwm-glass body,
      html.zcode-dwm-glass #root,
      html.zcode-dwm-glass *:has([data-planet-glass="true"]),
      html.zcode-dwm-glass [data-testid="planet-mode-surface"],
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][aria-hidden="true"],
      html.zcode-dwm-glass [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"],
      html.zcode-dwm-glass [data-testid="planet-mode-surface"] > :last-child,
      html.zcode-dwm-glass [data-zcode-settings-layer="true"][data-planet-settings-glass="true"],
      html.zcode-dwm-glass [data-zcode-settings-glass-stage="true"] {
        background: transparent !important;
        background-color: transparent !important;
      }
      html.zcode-dwm-glass [data-planet-glass="true"] {
        background-color: rgba(14, 14, 16, var(--zcode-glass-dim, 0.35)) !important;
      }
      html.zcode-dwm-glass [data-testid="planet-mode-surface"] > :not(:last-child),
      html.zcode-dwm-glass [data-zcode-bookmarks-bar="true"],
      html.zcode-dwm-glass header,
      html.zcode-dwm-glass [data-testid="workspace-header"] {
        background-color: #161616 !important;
      }
      /* Ultra-lightweight GPU radial prism pulse from the Glass icon (0% DOM repaint cost) */
      #zcode-glass-prism-pulse {
        position: fixed;
        width: 240px;
        height: 240px;
        margin-left: -120px;
        margin-top: -120px;
        border-radius: 50%;
        pointer-events: none;
        z-index: 64;
        background: radial-gradient(circle, rgba(223, 213, 190, 0.16) 0%, rgba(223, 213, 190, 0.05) 45%, rgba(223, 213, 190, 0) 72%);
        will-change: transform, opacity;
      }
      [data-testid="planet-mode-surface"][aria-hidden="true"] > div:last-child img:not([data-zcode-native-glass-img="true"]),
      [data-testid="planet-mode-surface"][data-planet-glass-exiting="true"] > div:last-child img:not([data-zcode-native-glass-img="true"]),
      [data-testid="planet-mode-surface"][data-planet-outro="true"] > div:last-child img:not([data-zcode-native-glass-img="true"]) {
        display: none !important;
      }
      [data-testid="planet-mode-surface"][data-planet-outro="true"] {
        transform-origin: 50% 48%;
        pointer-events: none !important;
        user-select: none !important;
        will-change: transform, opacity, filter;
        transition:
          transform 860ms cubic-bezier(0.4, 0, 0.2, 1),
          opacity 820ms cubic-bezier(0.4, 0, 0.2, 1),
          filter 820ms cubic-bezier(0.4, 0, 0.2, 1) !important;
      }
      [data-testid="planet-mode-surface"][data-planet-outro="true"].zcode-planet-outro-go {
        transform: scale3d(0.92, 0.92, 1) !important;
        opacity: 0 !important;
        filter: blur(6px) !important;
      }
      [data-planet-side-pane-overlay="true"]:not([data-planet-side-pane-exiting="true"]),
      #sidebar[data-workspace-sidebar-panel="true"] {
        transition-duration: 420ms !important;
        transition-timing-function: cubic-bezier(0.22, 1, 0.36, 1) !important;
      }
      [data-planet-side-pane-overlay="true"][data-planet-side-pane-exiting="true"] {
        contain: layout paint style !important;
        transition-duration: 620ms !important;
        transition-timing-function: cubic-bezier(0.22, 1, 0.36, 1) !important;
      }
      .planet-tab-scroller {
        scrollbar-width: none !important;
        -ms-overflow-style: none !important;
      }
      .planet-tab-scroller::-webkit-scrollbar {
        display: none !important;
        width: 0 !important;
        height: 0 !important;
      }
    `;
    (document.head || document.documentElement).appendChild(style);
  };

  const getGlassWaveOrigin = (glassHost) => {
    const btn = document.querySelector('[data-testid="planet-glass-toggle"]');
    if (btn && glassHost) {
      const br = btn.getBoundingClientRect();
      const hr = glassHost.getBoundingClientRect();
      if (hr.width > 10 && hr.height > 10) {
        const ox = Math.round(br.left + br.width / 2 - hr.left);
        const oy = Math.round(br.top + br.height / 2 - hr.top);
        return `${ox}px ${oy}px`;
      }
    }
    return "91% 0%";
  };

  const spawnGlassPrismPulse = (entering) => {
    const prev = document.getElementById("zcode-glass-prism-pulse");
    if (prev) prev.remove();
    const btn = document.querySelector('[data-testid="planet-glass-toggle"]');
    if (!btn) return;
    const br = btn.getBoundingClientRect();
    const cx = Math.round(br.left + br.width / 2);
    const cy = Math.round(br.top + br.height / 2);
    const el = document.createElement("div");
    el.id = "zcode-glass-prism-pulse";
    el.style.left = `${cx}px`;
    el.style.top = `${cy}px`;
    el.style.transform = entering ? "scale3d(0.15, 0.15, 1)" : "scale3d(5.2, 5.2, 1)";
    el.style.opacity = entering ? "0.9" : "0.35";
    document.body.appendChild(el);
    requestAnimationFrame(() => {
      el.style.transition = entering
        ? "transform 560ms cubic-bezier(0.16, 1, 0.3, 1), opacity 520ms ease-out"
        : "transform 460ms cubic-bezier(0.22, 1, 0.36, 1), opacity 420ms ease-in";
      el.style.transform = entering ? "scale3d(6.5, 6.5, 1)" : "scale3d(0.12, 0.12, 1)";
      el.style.opacity = "0";
    });
    setTimeout(() => { el.remove(); }, 600);
  };

  const getActiveGlassBackdrop = () => {
    const settingsStage = document.querySelector('[data-zcode-settings-glass-stage="true"]');
    if (settingsStage) {
      const settingsLayer = settingsStage.closest('[data-zcode-settings-layer="true"]');
      const host = settingsLayer && settingsLayer.querySelector('[data-planet-glass="true"]');
      return { surface: settingsStage, stage: settingsStage, host, isSettings: true };
    }
    const surface = document.querySelector('[data-testid="planet-mode-surface"]');
    const stage = surface && surface.lastElementChild;
    const host = document.querySelector('[data-planet-glass="true"]');
    return { surface, stage, host, isSettings: false };
  };

  let glassTransitionSeq = 0;
  let glassCleanupTimer = 0;
  let glassPumpTimer = 0;
  let glassFps = 30;
  try {
    const savedFps = Number(localStorage.getItem("zcode.planet.glassFps"));
    if (Number.isFinite(savedFps) && savedFps >= 30 && savedFps <= 120) {
      glassFps = Math.round(savedFps);
    }
  } catch {}

  const getGlassFps = () => {
    const attr = Number(document.documentElement.dataset.zcodeGlassFps);
    if (Number.isFinite(attr) && attr >= 30 && attr <= 120) {
      glassFps = Math.round(attr);
    }
    return Math.min(120, Math.max(30, glassFps || 30));
  };

  const getGlassTargetIntervalMs = () => Math.max(8, Math.round(1000 / getGlassFps()));

  const cancelGlassPump = () => {
    if (glassPumpTimer) {
      clearTimeout(glassPumpTimer);
      glassPumpTimer = 0;
    }
  };

  const requestGlassCaptureNow = () => {
    if (!glassActive || document.hidden) return;
    const now = performance.now();
    if (now < glassNextCaptureAt) {
      scheduleGlassPump(Math.max(8, Math.ceil(glassNextCaptureAt - now)));
      return;
    }
    if (glassCaptureInFlight && now - glassCaptureStartedAt <= 1500) return;
    glassCaptureInFlight = true;
    glassCaptureStartedAt = now;
    post({ cmd: "captureGlassFrame" });
  };

  const scheduleGlassPump = (delayMs) => {
    cancelGlassPump();
    if (!glassActive || document.hidden) return;
    const d = Math.max(0, Math.round(delayMs));
    if (d <= 2) {
      requestAnimationFrame(() => requestGlassCaptureNow());
    } else {
      glassPumpTimer = setTimeout(() => {
        glassPumpTimer = 0;
        requestGlassCaptureNow();
      }, d);
    }
  };

  window.addEventListener("zcode-glass-fps", (e) => {
    const v = Number(e && e.detail);
    if (Number.isFinite(v) && v >= 30 && v <= 120) {
      glassFps = Math.round(v);
      glassUnchangedStreak = 0;
      if (glassActive && !glassEntering && !glassExiting) {
        glassNextCaptureAt = 0;
        scheduleGlassPump(0);
      }
    }
  });

  const cancelPendingGlassCleanup = () => {
    if (glassCleanupTimer) {
      clearTimeout(glassCleanupTimer);
      glassCleanupTimer = 0;
    }
  };

  // Releases decoded RGBA canvas/image textures (~8-16 MB per stage) in WebView2 GPU/renderer
  // and frees Rust GlassFrameCache strictly if no newer Glass transition started.
  const releaseAllGlassBackdrops = (expectedSeq) => {
    if (glassActive || glassExiting || planetOutroActive || expectedSeq !== glassTransitionSeq) {
      return;
    }
    cancelGlassPump();
    document.querySelectorAll('[data-zcode-native-glass-img="true"]').forEach((el) => {
      if (el instanceof HTMLCanvasElement) {
        el.style.display = "none";
        el.width = 1;
        el.height = 1;
        delete el.dataset.hasFrame;
        return;
      }
      if (!(el instanceof HTMLImageElement)) return;
      const curSrc = el.getAttribute("src") || "";
      if (curSrc.startsWith("blob:")) {
        try { URL.revokeObjectURL(curSrc); } catch {}
      }
      el.style.display = "none";
      el.removeAttribute("src");
      el.src = "";
    });
    post({ cmd: "clearGlassCache" });
  };

  const resetLiveGlassExitStyles = () => {
    glassExiting = false;
    if (glassExitTimer) {
      clearTimeout(glassExitTimer);
      glassExitTimer = 0;
    }
    const surface = document.querySelector('[data-testid="planet-mode-surface"]');
    if (surface) {
      surface.classList.remove("zcode-glass-exit-go");
    }
    const settingsStage = document.querySelector('[data-zcode-settings-glass-stage="true"]');
    if (settingsStage) {
      settingsStage.classList.remove("zcode-glass-exit-go");
    }
    document.querySelectorAll('[data-planet-glass="true"]').forEach((glassHost) => {
      glassHost.classList.remove("zcode-glass-exit-prep", "zcode-glass-exit-go");
      glassHost.style.transformOrigin = "";
    });
  };

  const beginLiveRadialPrismExit = (surface, glassHost) => {
    if (glassExiting) return;
    glassTransitionSeq += 1;
    const exitSeq = glassTransitionSeq;
    cancelPendingGlassCleanup();
    glassExiting = true;
    glassActive = false;
    glassEntering = false;
    if (glassPendingTimer) {
      clearTimeout(glassPendingTimer);
      glassPendingTimer = 0;
    }
    glassCaptureInFlight = false;
    ensureGlassStyles();
    setDwmGlassActive(true);

    const stage = surface && (surface.hasAttribute("data-zcode-settings-glass-stage") ? surface : surface.lastElementChild);
    if (stage) {
      const r = stage.getBoundingClientRect();
      const sx = Math.round(r.left);
      const sy = Math.round(r.top);
      const sw = Math.max(80, Math.round(r.width));
      const sh = Math.max(80, Math.round(r.height));
      lastSyncKey = `glass-exit:${activeTargetId}:${sx},${sy},${sw}x${sh}`;
      post({
        cmd: "sync",
        visible: false,
        glass: true,
        x: sx,
        y: sy,
        width: sw,
        height: sh,
        stage_x: sx,
        stage_y: sy,
        stage_width: sw,
        stage_height: sh,
        tab_id: activeTargetId,
      });
    }

    const origin = getGlassWaveOrigin(glassHost);
    if (surface) {
      surface.classList.remove("zcode-glass-prep", "zcode-glass-exit-go");
    }
    if (glassHost) {
      glassHost.classList.remove("zcode-glass-wave-prep", "zcode-glass-wave-go", "zcode-glass-exit-go");
      glassHost.style.transformOrigin = origin;
      glassHost.classList.add("zcode-glass-exit-prep");
    }

    // Pause background JPEG capture completely during exit transition
    cancelGlassPump();
    glassNextCaptureAt = performance.now() + 620;
    spawnGlassPrismPulse(false);

    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        if (!glassExiting) return;
        const { surface: liveSurface, host: liveHost } = getActiveGlassBackdrop();
        if (liveSurface) {
          liveSurface.classList.add("zcode-glass-exit-go");
        }
        if (liveHost) {
          liveHost.classList.remove("zcode-glass-exit-prep");
          liveHost.classList.add("zcode-glass-exit-go");
        }
      });
    });

    if (glassExitTimer) clearTimeout(glassExitTimer);
    glassExitTimer = setTimeout(() => {
      glassExitTimer = 0;
      if (glassExiting && exitSeq === glassTransitionSeq) {
        setDwmGlassActive(false);
        resetLiveGlassExitStyles();
        releaseAllGlassBackdrops(exitSeq);
        computeAndSync(true);
      }
    }, 520);
  };

  const commitRadialPrismEnter = (stageRect) => {
    if (!glassEntering) return;
    glassEntering = false;
    if (glassPendingTimer) {
      clearTimeout(glassPendingTimer);
      glassPendingTimer = 0;
    }
    cancelGlassPump();
    setDwmGlassActive(true);
    syncGlassDimVar();

    const { surface, host: glassHost } = getActiveGlassBackdrop();
    const origin = getGlassWaveOrigin(glassHost);

    if (surface) {
      surface.classList.add("zcode-glass-prep");
    }
    if (glassHost) {
      glassHost.classList.remove("zcode-glass-wave-go");
      glassHost.style.transformOrigin = origin;
      glassHost.classList.add("zcode-glass-wave-prep");
    }

    const sx = stageRect ? stageRect.x : 0;
    const sy = stageRect ? stageRect.y : 40;
    const sw = stageRect ? stageRect.w : glassPendingSize.w;
    const sh = stageRect ? stageRect.h : glassPendingSize.h;
    const cur = ensureDefaultTab();
    post({
      cmd: "sync",
      visible: false,
      glass: true,
      x: sx,
      y: sy,
      width: sw,
      height: sh,
      stage_x: sx,
      stage_y: sy,
      stage_width: sw,
      stage_height: sh,
      tab_id: activeTargetId,
      url: cur.url,
    });

    spawnGlassPrismPulse(true);

    requestAnimationFrame(() => {
      requestAnimationFrame(() => {
        if (!glassActive) return;
        if (surface) {
          surface.classList.remove("zcode-glass-prep");
        }
        if (glassHost) {
          glassHost.classList.remove("zcode-glass-wave-prep");
          glassHost.classList.add("zcode-glass-wave-go");
          setTimeout(() => {
            if (glassHost && !glassExiting) {
              glassHost.classList.remove("zcode-glass-wave-go");
              glassHost.style.transformOrigin = "";
            }
          }, 600);
        }
        syncNativeBrowser(true);
      });
    });
  };

  const patchGlassPopoverSlider = () => {
    const pop = document.querySelector('[data-testid="planet-glass-popover"]');
    if (!pop) return;
    const range = pop.querySelector('input[type="range"]');
    if (!(range instanceof HTMLInputElement) || range.dataset.zcodePatched === "1") return;
    range.dataset.zcodePatched = "1";
    range.min = "0";
    range.max = "75";
    const pct = Math.round(glassBgOpacity * 100);
    range.value = String(pct);
    const valSpan = range.parentElement && range.parentElement.querySelector("span:last-child");
    if (valSpan) valSpan.textContent = `${pct}%`;
    range.addEventListener("input", () => {
      const nextPct = Math.min(75, Math.max(0, Number(range.value)));
      glassBgOpacity = nextPct / 100;
      try { localStorage.setItem("zcode.native.glassBg", String(glassBgOpacity)); } catch {}
      applyGlassBgVar();
      if (valSpan) valSpan.textContent = `${nextPct}%`;
    });
  };

  // Single reusable GPU-backed <canvas> per stage (same attribute for full CSS/selector parity).
  // Drawing via fetch(no-store) -> createImageBitmap -> drawImage -> bitmap.close() prevents
  // Blink MemoryCache accumulation even at 60-120 FPS!
  const ensureGlassImg = (stage) => {
    let el = stage.querySelector('[data-zcode-native-glass-img="true"]');
    if (!el || !(el instanceof HTMLCanvasElement)) {
      if (el) el.remove();
      el = document.createElement("canvas");
      el.setAttribute("data-zcode-native-glass-img", "true");
      el.width = 1;
      el.height = 1;
      el.style.cssText =
        "position:absolute;inset:0;width:100%;height:100%;pointer-events:none;z-index:5;display:none;";
      stage.appendChild(el);
    }
    return el;
  };

  let glassDrawSeq = 0;
  const drawFrameToBackdrop = async (canvas, seq) => {
    const myDraw = ++glassDrawSeq;
    try {
      const res = await fetch(`${SYNC_BRIDGE}/glass-frame?s=${seq || Date.now()}`, {
        cache: "no-store",
      });
      if (!res.ok || res.status === 204) return false;
      const blob = await res.blob();
      const bitmap = await createImageBitmap(blob);
      try {
        // Discard stale frame if a newer draw already completed or Glass exited
        if (myDraw !== glassDrawSeq || (!glassActive && !glassExiting && !planetOutroActive)) {
          return false;
        }
        if (canvas.width !== bitmap.width || canvas.height !== bitmap.height) {
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
        }
        const ctx = canvas.getContext("2d", { alpha: false, desynchronized: true });
        if (ctx) {
          ctx.drawImage(bitmap, 0, 0);
          canvas.dataset.hasFrame = "1";
          return true;
        }
      } finally {
        bitmap.close();
      }
    } catch {}
    return false;
  };

  const commitPlanetOutroImplode = () => {
    if (!planetOutroActive) return;
    if (planetOutroPendingTimer) {
      clearTimeout(planetOutroPendingTimer);
      planetOutroPendingTimer = 0;
    }
    lastBrowserVisible = false;
    lastSyncKey = "hidden-outro";
    post({ cmd: "sync", visible: false, glass: false });
    const surface = document.querySelector('[data-testid="planet-mode-surface"][data-planet-outro="true"]');
    if (surface) {
      requestAnimationFrame(() => {
        if (planetOutroActive) {
          surface.classList.add("zcode-planet-outro-go");
        }
      });
    }
  };

  window.__zcodeNativeGlassReady = (changed = true, seq = 0) => {
    glassCaptureInFlight = false;
    const captureElapsed = Math.max(0, performance.now() - glassCaptureStartedAt);
    if (planetOutroActive) {
      const surface = document.querySelector('[data-testid="planet-mode-surface"]');
      const stage = surface && surface.lastElementChild;
      if (stage) {
        const canvas = ensureGlassImg(stage);
        canvas.style.display = "block";
        void drawFrameToBackdrop(canvas, seq).finally(() => commitPlanetOutroImplode());
      } else {
        commitPlanetOutroImplode();
      }
      return;
    }
    if (!glassActive) return;
    const { stage } = getActiveGlassBackdrop();
    if (!stage) {
      if (glassEntering) commitRadialPrismEnter();
      return;
    }
    const canvas = ensureGlassImg(stage);
    canvas.style.display = "block";
    const targetMs = getGlassTargetIntervalMs();

    if (!changed && canvas.dataset.hasFrame === "1" && !glassEntering) {
      glassUnchangedStreak = Math.min(12, glassUnchangedStreak + 1);
      // Gentle idle backoff (40..160ms) so static pages use minimal CPU while video snaps right back
      const idleDelay = Math.min(160, Math.max(targetMs * 2, 36 + glassUnchangedStreak * 10));
      scheduleGlassPump(idleDelay);
      return;
    }

    glassUnchangedStreak = 0;
    const drawStart = performance.now();
    void drawFrameToBackdrop(canvas, seq).finally(() => {
      if (glassEntering) {
        commitRadialPrismEnter();
        return;
      }
      if (!glassActive) return;
      const totalElapsed = captureElapsed + (performance.now() - drawStart);
      scheduleGlassPump(Math.max(0, targetMs - totalElapsed));
    });
  };

  const normalizeInputUrl = (raw) => {
    const trimmed = String(raw || "").trim();
    if (!trimmed) return "https://www.google.com/";
    if (/^https?:\/\//i.test(trimmed)) return trimmed;
    if (/^[a-z0-9-]+(\.[a-z0-9-]+)+(\/.*)?$/i.test(trimmed)) return "https://" + trimmed;
    return "https://www.google.com/search?q=" + encodeURIComponent(trimmed);
  };

  const ensureDefaultTab = (url) => {
    if (!tabs.has(activeTargetId)) {
      tabs.set(activeTargetId, {
        target_id: activeTargetId,
        url: url || "https://www.google.com/",
        title: "Google",
        active: true,
      });
    }
    return tabs.get(activeTargetId);
  };

  const navigateActiveNative = (rawUrl) => {
    const url = normalizeInputUrl(rawUrl);
    const cur = ensureDefaultTab(url);
    cur.url = url;
    const surface = document.querySelector('[data-testid="planet-mode-surface"]');
    const urlInput = surface && surface.querySelector('form input[type="text"], form input:not([type])');
    if (urlInput) {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      if (setter) setter.call(urlInput, url);
      else urlInput.value = url;
      urlInput.dispatchEvent(new Event("input", { bubbles: true }));
    }
    post({ cmd: "navigate", tab_id: activeTargetId, url });
    scheduleSync(true);
  };

  const persistBookmarks = (nextList) => {
    bookmarks = nextList;
    renderBookmarksBar();
    fetch(`${SYNC_BRIDGE}/sync-bookmarks`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ bookmarks }),
    }).catch(() => {});
  };

  const loadInitialBookmarks = () => {
    if (bookmarksLoaded) return;
    bookmarksLoaded = true;
    fetch(`${SYNC_BRIDGE}/bookmarks`, { cache: "no-store" })
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (d && Array.isArray(d.bookmarks)) {
          bookmarks = d.bookmarks;
          renderBookmarksBar();
        }
      })
      .catch(() => {});
  };

  const renderBookmarksBar = () => {
    const surface = document.querySelector('[data-testid="planet-mode-surface"]');
    if (!surface) return;
    const toolbar = surface.firstElementChild;
    if (!toolbar || toolbar === surface.lastElementChild) return;

    let bar = toolbar.querySelector('[data-zcode-bookmarks-bar="true"]');
    if (!bar) {
      bar = document.createElement("div");
      bar.setAttribute("data-zcode-bookmarks-bar", "true");
      bar.style.cssText = [
        "display:flex",
        "align-items:center",
        "gap:4px",
        "height:30px",
        "padding:0 10px",
        "overflow-x:auto",
        "scrollbar-width:none",
        "border-top:1px solid rgba(212,212,212,0.06)",
        "background:color-mix(in srgb, var(--color-foreground) 8%, var(--color-background))",
        "font-family:inherit",
        "-webkit-font-smoothing:antialiased",
        "user-select:none",
      ].join(";");
      toolbar.appendChild(bar);
    }

    bar.innerHTML = "";

    const makeChip = (bm, idx) => {
      const wrap = document.createElement("div");
      wrap.style.cssText = [
        "display:inline-flex",
        "align-items:center",
        "gap:6px",
        "height:22px",
        "max-width:176px",
        "padding:0 8px",
        "border-radius:6px",
        "cursor:pointer",
        "font-family:inherit",
        "font-size:12px",
        "font-weight:400",
        "letter-spacing:-0.005em",
        "-webkit-font-smoothing:antialiased",
        "color:rgba(212,212,212,0.82)",
        "flex-shrink:0",
        "transition:background 140ms ease,color 140ms ease",
      ].join(";");
      wrap.title = `${bm.title}\n${bm.url}`;
      wrap.onmouseenter = () => {
        wrap.style.background = "rgba(212,212,212,0.09)";
        wrap.style.color = "#ececec";
        del.style.opacity = "0.7";
      };
      wrap.onmouseleave = () => {
        wrap.style.background = "transparent";
        wrap.style.color = "rgba(212,212,212,0.82)";
        del.style.opacity = "0";
      };
      wrap.onclick = () => navigateActiveNative(bm.url);

      let host = "";
      try { host = new URL(bm.url).hostname; } catch {}
      if (host) {
        const img = document.createElement("img");
        img.src = `https://www.google.com/s2/favicons?sz=32&domain=${encodeURIComponent(host)}`;
        img.width = 13;
        img.height = 13;
        img.style.cssText = "border-radius:3px;flex-shrink:0;opacity:0.9;";
        img.onerror = () => { img.style.display = "none"; };
        wrap.appendChild(img);
      }

      const label = document.createElement("span");
      label.textContent = bm.title || host || bm.url;
      label.style.cssText = "overflow:hidden;text-overflow:ellipsis;white-space:nowrap;font-family:inherit;";
      wrap.appendChild(label);

      const del = document.createElement("span");
      del.textContent = "×";
      del.title = "Удалить закладку";
      del.style.cssText = "font-size:13px;line-height:1;opacity:0;padding:0 2px;transition:opacity 140ms ease;";
      del.onclick = (ev) => {
        ev.stopPropagation();
        const next = bookmarks.filter((_, i) => i !== idx);
        persistBookmarks(next);
      };
      wrap.appendChild(del);
      return wrap;
    };

    if (bookmarks.length === 0) {
      const hint = document.createElement("span");
      hint.textContent = "Панель закладок — добавь сайт (☆) или перекинь из Chrome через расширение ZCode Sync";
      hint.style.cssText = "font-family:inherit;font-size:12px;font-weight:400;letter-spacing:-0.005em;color:rgba(212,212,212,0.42);white-space:nowrap;";
      bar.appendChild(hint);
    } else {
      bookmarks.forEach((bm, idx) => bar.appendChild(makeChip(bm, idx)));
    }

    const spacer = document.createElement("div");
    spacer.style.cssText = "flex:1;";
    bar.appendChild(spacer);

    const starBtn = document.createElement("button");
    starBtn.type = "button";
    starBtn.textContent = "☆ В закладки";
    starBtn.title = "Добавить текущую страницу на панель закладок";
    starBtn.style.cssText = [
      "flex-shrink:0",
      "height:22px",
      "padding:0 9px",
      "border-radius:999px",
      "border:1px solid rgba(212,212,212,0.10)",
      "background:rgba(212,212,212,0.04)",
      "color:rgba(212,212,212,0.78)",
      "font-family:inherit",
      "font-size:12px",
      "font-weight:400",
      "letter-spacing:-0.005em",
      "-webkit-font-smoothing:antialiased",
      "cursor:pointer",
      "transition:background 140ms ease,color 140ms ease",
    ].join(";");
    starBtn.onmouseenter = () => { starBtn.style.background = "rgba(212,212,212,0.12)"; starBtn.style.color = "#f0f0f0"; };
    starBtn.onmouseleave = () => { starBtn.style.background = "rgba(212,212,212,0.04)"; starBtn.style.color = "rgba(212,212,212,0.78)"; };
    starBtn.onclick = () => {
      const cur = ensureDefaultTab();
      const url = cur.url || "https://www.google.com/";
      let title = (cur.title || "").trim();
      if (!title || title === url) {
        try { title = new URL(url).hostname.replace(/^www\./, ""); } catch { title = url; }
      }
      if (!bookmarks.some((b) => b.url === url)) {
        persistBookmarks([...bookmarks, { title, url }]);
      }
    };
    bar.appendChild(starBtn);

    scheduleSync(true);
  };

  window.__zcodeNativePlanetOnBookmarks = (list) => {
    if (Array.isArray(list)) {
      bookmarks = list;
      renderBookmarksBar();
    }
  };

  window.__zcodeNativePlanetOnMeta = (meta) => {
    if (!meta || !meta.tabId) return;
    const t = tabs.get(meta.tabId);
    if (t) {
      if (meta.url) t.url = meta.url;
      if (meta.title) t.title = meta.title;
    }
    if (typeof window.__zcodePlanetStoreMetaSync === "function") {
      window.__zcodePlanetStoreMetaSync(meta);
    }
    if (meta.tabId === activeTargetId && meta.url) {
      const surface = document.querySelector('[data-testid="planet-mode-surface"]');
      const urlInput = surface && surface.querySelector('form input[type="text"], form input:not([type])');
      if (urlInput && document.activeElement !== urlInput && urlInput.value !== meta.url) {
        const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        if (setter) setter.call(urlInput, meta.url);
        else urlInput.value = meta.url;
        urlInput.dispatchEvent(new Event("input", { bubbles: true }));
      }
    }
  };

  window.__zcodeNativePlanetOnAudio = (info) => {
    if (!info || !info.tabId) return;
    const t = tabs.get(info.tabId);
    if (t) {
      if (typeof info.playingAudio === "boolean") t.playingAudio = info.playingAudio;
      if (typeof info.muted === "boolean") t.muted = info.muted;
    }
    if (typeof window.__zcodePlanetStoreAudioSync === "function") {
      window.__zcodePlanetStoreAudioSync(info);
    }
  };

  document.addEventListener(
    "click",
    (e) => {
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (target.closest('[data-testid="planet-mode-toggle"]')) {
        resetLiveGlassExitStyles();
        return;
      }
      if (target.closest('[data-testid="window-control-minimize"]')) {
        e.preventDefault();
        e.stopImmediatePropagation();
        post({ cmd: "windowMinimize" });
        return;
      }
      if (target.closest('[data-testid="window-control-maximize"]')) {
        e.preventDefault();
        e.stopImmediatePropagation();
        post({ cmd: "windowMaximize" });
        return;
      }
      if (target.closest('[data-testid="window-control-close"]')) {
        e.preventDefault();
        e.stopImmediatePropagation();
        post({ cmd: "windowClose" });
      }
    },
    true,
  );

  const isNoDragTarget = (target, clientX) => {
    if (
      target.closest(
        'button, a, input, textarea, select, label, [role="tab"], [role="button"], [role="slider"], [contenteditable="true"], [data-no-window-drag="true"], [data-testid="desktop-window-controls"], [data-testid="planet-glass-inline-slider-wrap"], [data-testid="planet-glass-inline-slider"], [data-testid="planet-glass-fps-ram-warning"], [data-testid="planet-glass-popover"]'
      )
    ) {
      return true;
    }
    // Generous horizontal + full-header vertical guard around the Glass sliders pill so
    // grabbing near the slider thumb/edges never accidentally drags the whole window.
    const sliderPill = document.querySelector('[data-testid="planet-glass-inline-slider"]');
    if (sliderPill instanceof HTMLElement) {
      const r = sliderPill.getBoundingClientRect();
      if (r.width > 8 && r.height > 8 && clientX >= r.left - 12 && clientX <= r.right + 12) {
        return true;
      }
    }
    let cur = target;
    while (cur && cur !== document.documentElement) {
      if (cur.className && typeof cur.className === "string" && cur.className.includes("app-region:no-drag")) {
        return true;
      }
      try {
        const cs = window.getComputedStyle(cur);
        const ar = (
          cs.getPropertyValue("app-region") ||
          cs.getPropertyValue("-webkit-app-region") ||
          ""
        ).trim();
        if (ar === "no-drag") return true;
      } catch {}
      cur = cur.parentElement;
    }
    return false;
  };

  document.addEventListener(
    "mousedown",
    (e) => {
      if (e.button !== 0 || e.clientY > 48) return;
      const target = e.target instanceof Element ? e.target : null;
      if (!target) return;
      if (isNoDragTarget(target, e.clientX)) {
        return;
      }
      e.preventDefault();
      if (e.detail === 2) {
        post({ cmd: "windowMaximize" });
      } else {
        post({ cmd: "windowDrag" });
      }
    },
    true,
  );

  document.addEventListener(
    "submit",
    (e) => {
      const form = e.target;
      if (!(form instanceof HTMLFormElement)) return;
      const surface = document.querySelector('[data-testid="planet-mode-surface"]');
      if (!surface || !surface.contains(form)) return;
      const input = form.querySelector('input[type="text"], input:not([type])');
      if (!(input instanceof HTMLInputElement)) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      input.blur();
      navigateActiveNative(input.value);
    },
    true,
  );

  const origFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {
    const reqUrl = typeof input === "string" ? input : (input && input.url) || "";
    if (!reqUrl.includes("/api/planet/")) {
      return origFetch(input, init);
    }

    const jsonResp = (obj, status = 200) =>
      new Response(JSON.stringify(obj), {
        status,
        headers: { "Content-Type": "application/json" },
      });

    let body = {};
    if (init && typeof init.body === "string") {
      try { body = JSON.parse(init.body); } catch {}
    }

    if (reqUrl.includes("/api/planet/frame")) {
      if (glassActive) {
        return origFetch(`${SYNC_BRIDGE}/glass-frame?t=${Date.now()}`, { cache: "no-store" });
      }
      return new Response(null, { status: 503 });
    }

    if (reqUrl.includes("/api/planet/state")) {
      const cur = ensureDefaultTab();
      return jsonResp({
        ok: true,
        cookieCount: window.__zcodeNativeCookieCount || 0,
        profileDir: ".state/planet-webview2",
        status: {
          available: true,
          binary_path: "WebView2 (Native 60 FPS)",
          current_url: cur.url,
          running: true,
          title: cur.title,
        },
        tabs: Array.from(tabs.values()),
      });
    }

    if (reqUrl.includes("/api/planet/tabs/new")) {
      while (tabs.has("wv-" + nextSeq)) nextSeq++;
      const target_id = "wv-" + nextSeq++;
      const url = normalizeInputUrl(body.url || "https://www.google.com/");
      const muted = Boolean(body.muted);
      for (const item of tabs.values()) item.active = false;
      const tab = { target_id, url, title: url, active: true, muted };
      tabs.set(target_id, tab);
      activeTargetId = target_id;
      if (muted) {
        post({ cmd: "setTabMute", tab_id: target_id, muted: true });
      }
      post({ cmd: "newTab", tab_id: target_id, url });
      scheduleSync(true);
      return jsonResp({ ok: true, tab, tabs: Array.from(tabs.values()) });
    }

    if (reqUrl.includes("/api/planet/tabs/activate")) {
      const target_id = body.target_id || activeTargetId;
      for (const item of tabs.values()) item.active = item.target_id === target_id;
      activeTargetId = target_id;
      const tab = ensureDefaultTab();
      const numMatch = /^wv-(\d+)$/.exec(target_id);
      if (numMatch) {
        const n = Number(numMatch[1]);
        if (Number.isFinite(n) && n >= nextSeq) nextSeq = n + 1;
      }
      post({ cmd: "activateTab", tab_id: target_id, url: tab.url });
      scheduleSync(true);
      return jsonResp({ ok: true, tab, tabs: Array.from(tabs.values()) });
    }

    if (reqUrl.includes("/api/planet/tabs/close")) {
      const target_id = body.target_id;
      if (target_id) {
        tabs.delete(target_id);
        post({ cmd: "closeTab", tab_id: target_id });
        if (activeTargetId === target_id) {
          const fallback = Array.from(tabs.values())[0];
          if (fallback) {
            fallback.active = true;
            activeTargetId = fallback.target_id;
            post({ cmd: "activateTab", tab_id: fallback.target_id, url: fallback.url });
          }
        }
      }
      scheduleSync(true);
      return jsonResp({ ok: true, tabs: Array.from(tabs.values()) });
    }

    if (reqUrl.includes("/api/planet/tabs/mute")) {
      const rawId = body.target_id;
      const target_id = (!rawId || rawId === "__active__") ? activeTargetId : String(rawId);
      const muted = Boolean(body.muted);
      const tab = tabs.get(target_id);
      if (tab) tab.muted = muted;
      post({ cmd: "setTabMute", tab_id: target_id, muted });
      return jsonResp({ ok: true, target_id, muted });
    }

    if (reqUrl.includes("/api/planet/navigate")) {
      const url = normalizeInputUrl(body.url || "https://www.google.com/");
      const cur = ensureDefaultTab(url);
      cur.url = url;
      post({ cmd: "navigate", tab_id: activeTargetId, url });
      scheduleSync(true);
      return jsonResp({
        ok: true,
        snapshot: { url, title: cur.title || url },
        tabs: Array.from(tabs.values()),
      });
    }

    if (reqUrl.includes("/api/planet/nav")) {
      const action = body.action || "reload";
      post({ cmd: "nav", tab_id: activeTargetId, action });
      const cur = ensureDefaultTab();
      return jsonResp({ ok: true, snapshot: { url: cur.url, title: cur.title } });
    }

    if (reqUrl.includes("/api/planet/cookies/import")) {
      const raw = String(body.raw || "").trim();
      const parsed = [];
      if (raw.startsWith("[") || raw.startsWith("{")) {
        try {
          const data = JSON.parse(raw);
          const list = Array.isArray(data) ? data : (Array.isArray(data.cookies) ? data.cookies : [data]);
          for (const c of list) {
            if (c && c.name && c.domain) {
              parsed.push({
                name: String(c.name),
                value: String(c.value ?? ""),
                domain: String(c.domain),
                path: String(c.path || "/"),
                secure: Boolean(c.secure),
                httpOnly: Boolean(c.httpOnly ?? c.http_only),
                expirationDate: typeof c.expirationDate === "number" ? c.expirationDate : (typeof c.expires === "number" ? c.expires : null),
              });
            }
          }
        } catch (err) {
          return jsonResp({ ok: false, error: "Invalid JSON cookies: " + String(err) }, 400);
        }
      } else {
        for (const line of raw.split(/\r?\n/)) {
          const trimmed = line.trim();
          if (!trimmed || (trimmed.startsWith("#") && !trimmed.startsWith("#HttpOnly_"))) continue;
          const httpOnly = trimmed.startsWith("#HttpOnly_");
          const clean = httpOnly ? trimmed.slice("#HttpOnly_".length) : trimmed;
          const parts = clean.split("\t");
          if (parts.length >= 7) {
            const exp = Number(parts[4]);
            parsed.push({
              domain: parts[0],
              path: parts[2] || "/",
              secure: parts[3].toUpperCase() === "TRUE",
              expirationDate: Number.isFinite(exp) && exp > 0 ? exp : null,
              name: parts[5],
              value: parts[6],
              httpOnly,
            });
          }
        }
      }
      if (parsed.length === 0) {
        return jsonResp({ ok: false, error: "No valid cookies found" }, 400);
      }
      window.__zcodeNativeCookieCount = (window.__zcodeNativeCookieCount || 0) + parsed.length;
      post({ cmd: "importCookies", cookies: parsed });
      return jsonResp({ ok: true, imported: parsed.length, cookieCount: window.__zcodeNativeCookieCount });
    }

    if (reqUrl.includes("/api/planet/input")) {
      return jsonResp({ ok: true });
    }

    return origFetch(input, init);
  };

  const computeAndSync = (force = false) => {
    const surface = document.querySelector('[data-testid="planet-mode-surface"]');
    const intro = document.querySelector('[data-testid="planet-mode-intro"]');
    const settingsLayer = document.querySelector('[data-zcode-settings-layer="true"]');
    const isSettingsGlass = Boolean(
      settingsLayer && settingsLayer.getAttribute("data-planet-settings-glass") === "true"
    );
    const isSettingsGlassExiting = Boolean(
      isSettingsGlass && settingsLayer.getAttribute("data-planet-glass-exiting") === "true"
    );
    const blockingFullscreen = document.querySelector(
      '[data-zcode-overlay-view="true"]'
    ) || (settingsLayer && !isSettingsGlass ? settingsLayer : null);
    const blockingDialog = blockingFullscreen || document.querySelector(
      '[role="dialog"], [data-slot="popover-content"], [data-testid="planet-glass-popover"]'
    );
    const surfaceRect = surface ? surface.getBoundingClientRect() : null;
    const surfaceHidden = Boolean(!surface || !surfaceRect || surfaceRect.width < 80 || surfaceRect.height < 80);
    const isPlanetOutro = Boolean(
      surface && surface.getAttribute("data-planet-outro") === "true"
    );
    const isGlassExiting = Boolean(
      isSettingsGlassExiting ||
      (surface && surface.getAttribute("data-planet-glass-exiting") === "true" && !intro && !isPlanetOutro)
    );
    const isGlass = Boolean(
      (isSettingsGlass && !isSettingsGlassExiting) ||
      (surface && !surfaceHidden && !blockingFullscreen && surface.getAttribute("aria-hidden") === "true" && !intro && !isGlassExiting && !isPlanetOutro)
    );

    if (isPlanetOutro) {
      if (!planetOutroActive) {
        planetOutroActive = true;
        glassActive = false;
        glassEntering = false;
        setDwmGlassActive(false);
        resetLiveGlassExitStyles();
        ensureGlassStyles();
        const stage = surface.lastElementChild;
        if (stage) {
          const img = ensureGlassImg(stage);
          img.style.display = "block";
        }
        if (lastBrowserVisible) {
          glassCaptureInFlight = true;
          glassCaptureStartedAt = performance.now();
          post({ cmd: "captureGlassFrame" });
          planetOutroPendingTimer = setTimeout(() => {
            commitPlanetOutroImplode();
          }, 140);
        } else {
          commitPlanetOutroImplode();
        }
      }
      return;
    }

    if (planetOutroActive) {
      planetOutroActive = false;
      if (planetOutroPendingTimer) {
        clearTimeout(planetOutroPendingTimer);
        planetOutroPendingTimer = 0;
      }
      if (surface) surface.classList.remove("zcode-planet-outro-go");
    }

    if (isGlass) {
      if (glassExiting) resetLiveGlassExitStyles();
      ensureGlassStyles();
      patchGlassPopoverSlider();
      syncGlassDimVar();
      setDwmGlassActive(true);
      const { surface: glassSurface, stage, host: preHost } = getActiveGlassBackdrop();
      if (stage) {
        // Hide canvas snapshot and clear opaque inline background in Native DWM Glass
        stage.style.backgroundColor = "transparent";
        const oldCanvas = stage.querySelector('[data-zcode-native-glass-img="true"]');
        if (oldCanvas instanceof HTMLElement) oldCanvas.style.display = "none";
        const r = stage.getBoundingClientRect();
        const sx = Math.round(r.left);
        const sy = Math.round(r.top);
        const w = Math.max(80, Math.round(r.width));
        const h = Math.max(80, Math.round(r.height));
        const key = `glass:${isSettingsGlass ? "settings" : "main"}:${activeTargetId}:${sx},${sy},${w}x${h}`;
        const cur = ensureDefaultTab();
        if (!glassActive) {
          glassTransitionSeq += 1;
          cancelPendingGlassCleanup();
          cancelGlassPump();
          lastSyncKey = key;
          glassActive = true;
          glassPendingSize = { w, h };
          if (preHost) preHost.classList.add("zcode-glass-wave-prep");
          if (glassSurface) glassSurface.classList.add("zcode-glass-prep");
          glassEntering = true;
          commitRadialPrismEnter({ x: sx, y: sy, w, h });
        } else if (!glassEntering && (force || lastSyncKey !== key)) {
          lastSyncKey = key;
          post({
            cmd: "sync",
            visible: false,
            glass: true,
            x: sx,
            y: sy,
            width: w,
            height: h,
            stage_x: sx,
            stage_y: sy,
            stage_width: w,
            stage_height: h,
            tab_id: activeTargetId,
            url: cur.url,
          });
        }
      }
      return;
    }

    if (isGlassExiting) {
      if (!glassExiting) {
        const { surface: exitSurface, host: glassHost } = getActiveGlassBackdrop();
        beginLiveRadialPrismExit(exitSurface, glassHost);
      }
      return;
    }

    if (glassActive || glassExiting) {
      glassTransitionSeq += 1;
      const cleanupSeq = glassTransitionSeq;
      cancelPendingGlassCleanup();
      cancelGlassPump();
      setDwmGlassActive(false);
      glassActive = false;
      glassEntering = false;
      resetLiveGlassExitStyles();
      if (glassPendingTimer) {
        clearTimeout(glassPendingTimer);
        glassPendingTimer = 0;
      }
      glassCaptureInFlight = false;
      if (surface) surface.classList.remove("zcode-glass-prep");
      // Defer release by 1 frame so rapid re-entry (Alt+G) cancels cleanup cleanly via glassTransitionSeq
      glassCleanupTimer = setTimeout(() => {
        glassCleanupTimer = 0;
        releaseAllGlassBackdrops(cleanupSeq);
      }, 60);
    } else {
      setDwmGlassActive(false);
    }

    if (
      !surface ||
      surfaceHidden ||
      intro ||
      blockingDialog
    ) {
      if (!surface || intro) resetLiveGlassExitStyles();
      lastBrowserVisible = false;
      const key = planetIsOpen() ? "covered" : "hidden";
      if (force || lastSyncKey !== key) {
        lastSyncKey = key;
        post({ cmd: "sync", visible: false, glass: false });
      }
      return;
    }

    loadInitialBookmarks();
    if (!surface.querySelector('[data-zcode-bookmarks-bar="true"]')) {
      renderBookmarksBar();
    }

    const stage = surface.lastElementChild;
    if (!stage) return;

    if (!stage.dataset.nativeWvClean) {
      stage.dataset.nativeWvClean = "1";
    }
    stage.style.backgroundColor = "#161616";

    const r = stage.getBoundingClientRect();
    const stageX = Math.round(r.left);
    const stageY = Math.round(r.top);
    const stageW = Math.max(80, Math.round(r.width));
    const stageH = Math.max(80, Math.round(r.height));

    let visLeft = r.left;
    let visRight = r.right;
    let visTop = r.top;
    let visBottom = r.bottom;

    const sidebar = document.getElementById("sidebar");
    if (sidebar) {
      const sr = sidebar.getBoundingClientRect();
      const sStyle = window.getComputedStyle(sidebar);
      if (parseFloat(sStyle.opacity) > 0.02 && sr.right > visLeft + 1) {
        visLeft = Math.max(visLeft, sr.right);
      }
    }

    const sidePane = document.querySelector('[data-planet-side-pane-overlay="true"]');
    if (sidePane) {
      const pr = sidePane.getBoundingClientRect();
      const pStyle = window.getComputedStyle(sidePane);
      if (parseFloat(pStyle.opacity) > 0.02 && pr.left < visRight - 1) {
        visRight = Math.min(visRight, pr.left);
      }
    }

    // Punch exact rounded-rect holes in ClipHost for every floating tooltip/popover/menu
    // so all header & page tooltips sit crisply ON TOP of WebView2 with zero horizontal strip.
    const cutouts = [];
    const seenCutouts = new Set();
    const floatingEls = document.querySelectorAll(
      '[data-slot="tooltip-content"], [data-slot="popover-content"], [data-slot="dropdown-menu-content"], [data-radix-popper-content-wrapper] > *, [role="tooltip"], [role="menu"], [role="listbox"]'
    );
    for (const tip of floatingEls) {
      if (!(tip instanceof Element)) continue;
      if (tip.closest('[data-testid="planet-mode-surface"]')) continue;
      const tr = tip.getBoundingClientRect();
      if (tr.width < 16 || tr.height < 14) continue;
      // Skip oversized containers (not floating tooltips/popovers)
      if (tr.width > (visRight - visLeft) * 0.85 && tr.height > (visBottom - visTop) * 0.85) continue;
      const ts = window.getComputedStyle(tip);
      if (ts.display === "none" || ts.visibility === "hidden" || parseFloat(ts.opacity) < 0.05) continue;
      const ix1 = Math.max(tr.left, visLeft);
      const iy1 = Math.max(tr.top, visTop);
      const ix2 = Math.min(tr.right, visRight);
      const iy2 = Math.min(tr.bottom, visBottom);
      if (ix2 - ix1 < 4 || iy2 - iy1 < 4) continue;
      const cx = Math.floor(tr.left);
      const cy = Math.floor(tr.top);
      const cw = Math.ceil(tr.width);
      const ch = Math.ceil(tr.height);
      const cKey = `${cx},${cy},${cw},${ch}`;
      if (seenCutouts.has(cKey)) continue;
      seenCutouts.add(cKey);
      const rad = parseFloat(ts.borderTopLeftRadius) || 6;
      cutouts.push({ x: cx, y: cy, width: cw, height: ch, radius: Math.round(rad) });
    }

    const width = Math.max(0, Math.round(visRight - visLeft));
    const height = Math.max(0, Math.round(visBottom - visTop));
    const visible = width >= 24 && height >= 40;
    lastBrowserVisible = visible;
    const x = Math.round(visLeft);
    const y = Math.round(visTop);
    const cur = ensureDefaultTab();
    const cutoutKey = cutouts.length
      ? cutouts.map((c) => `${c.x},${c.y},${c.width},${c.height},${c.radius}`).join(";")
      : "";
    const key = visible
      ? `v:${activeTargetId}:${x},${y},${width},${height}|${stageX},${stageY},${stageW},${stageH}|c:${cutoutKey}`
      : "hidden-small";

    if (force || lastSyncKey !== key) {
      lastSyncKey = key;
      post({
        cmd: "sync",
        visible,
        glass: false,
        x,
        y,
        width,
        height,
        stage_x: stageX,
        stage_y: stageY,
        stage_width: stageW,
        stage_height: stageH,
        tab_id: activeTargetId,
        url: cur.url,
        cutouts,
      });
    }
  };

  let rafPending = false;
  let animUntil = 0;
  let animLoopActive = false;
  const runAnimLoop = () => {
    computeAndSync(false);
    if (performance.now() < animUntil) {
      requestAnimationFrame(runAnimLoop);
    } else {
      animLoopActive = false;
    }
  };
  const boostAnimationFrames = (ms = 260) => {
    animUntil = Math.max(animUntil, performance.now() + ms);
    if (!animLoopActive) {
      animLoopActive = true;
      requestAnimationFrame(runAnimLoop);
    }
  };

  const scheduleSync = (force = false) => {
    if (force) {
      computeAndSync(true);
      return;
    }
    if (rafPending) return;
    rafPending = true;
    requestAnimationFrame(() => {
      rafPending = false;
      computeAndSync(false);
    });
  };

  const startObservers = () => {
    const mo = new MutationObserver((mutations) => {
      let sideChanged = false;
      let sideExiting = false;
      let glassExitAttrChanged = false;
      let tooltipChanged = false;
      let relevant = false;
      for (const m of mutations) {
        const el = m.target instanceof Element ? m.target : null;
        if (!el) continue;
        if (m.attributeName === "data-planet-glass-exiting" || m.attributeName === "data-planet-outro") {
          glassExitAttrChanged = true;
          relevant = true;
          continue;
        }
        if (
          el.id === "sidebar" ||
          el.hasAttribute("data-planet-side-pane-overlay") ||
          el.hasAttribute("data-workspace-sidebar-resizing")
        ) {
          sideChanged = true;
          if (el.hasAttribute("data-planet-side-pane-exiting") || m.attributeName === "data-planet-side-pane-exiting") {
            sideExiting = true;
          }
          relevant = true;
          break;
        }
        if (
          el.hasAttribute("data-radix-popper-content-wrapper") ||
          el.getAttribute("data-slot") === "tooltip-content" ||
          el.getAttribute("data-slot") === "popover-content" ||
          el.getAttribute("data-slot") === "dropdown-menu-content" ||
          el.getAttribute("role") === "tooltip" ||
          el.getAttribute("role") === "menu"
        ) {
          tooltipChanged = true;
          relevant = true;
        }
        if (m.type === "childList" && (m.addedNodes.length > 0 || m.removedNodes.length > 0)) {
          for (const n of m.addedNodes) {
            if (
              n instanceof Element &&
              (n.hasAttribute("data-radix-popper-content-wrapper") ||
                n.querySelector?.('[data-slot="tooltip-content"], [data-slot="popover-content"], [data-slot="dropdown-menu-content"], [role="tooltip"]'))
            ) {
              tooltipChanged = true;
              break;
            }
          }
          if (!tooltipChanged) {
            for (const n of m.removedNodes) {
              if (
                n instanceof Element &&
                (n.hasAttribute("data-radix-popper-content-wrapper") ||
                  n.querySelector?.('[data-slot="tooltip-content"], [data-slot="popover-content"], [data-slot="dropdown-menu-content"], [role="tooltip"]'))
              ) {
                tooltipChanged = true;
                break;
              }
            }
          }
          relevant = true;
        }
        if (
          el.getAttribute("data-testid") === "planet-mode-surface" ||
          el.getAttribute("data-testid") === "planet-mode-intro" ||
          el.getAttribute("data-testid") === "planet-mode-toggle" ||
          el.getAttribute("data-testid") === "planet-glass-popover" ||
          el.getAttribute("role") === "dialog" ||
          el.hasAttribute("data-zcode-settings-layer") ||
          el.hasAttribute("data-zcode-overlay-view") ||
          el.hasAttribute("data-planet-glass")
        ) {
          relevant = true;
        }
      }
      if (glassExitAttrChanged) {
        computeAndSync(true);
      } else if (sideChanged) {
        boostAnimationFrames(sideExiting ? 680 : 480);
      } else if (tooltipChanged) {
        boostAnimationFrames(220);
      } else if (relevant || glassActive || glassExiting || lastBrowserVisible) {
        scheduleSync(false);
      }
    });
    mo.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: [
        "class",
        "style",
        "aria-hidden",
        "aria-pressed",
        "data-state",
        "data-planet-glass-exiting",
        "data-planet-side-pane-exiting",
        "data-planet-outro",
        "data-zcode-settings-layer",
        "data-planet-settings-glass",
        "data-zcode-overlay-view",
      ],
    });
    window.addEventListener("resize", () => scheduleSync(false));
    window.addEventListener("pointermove", (e) => {
      if (e.buttons === 1 && (lastBrowserVisible || glassActive)) scheduleSync(false);
    }, true);
    window.addEventListener("transitionstart", () => {
      if (lastBrowserVisible || glassActive) boostAnimationFrames(480);
    }, true);
    window.addEventListener("transitionend", () => {
      if (lastBrowserVisible || glassActive) scheduleSync(false);
    }, true);
    ensureGlassStyles();

    // Native WebView2 UI Zoom: Ctrl + / Ctrl - / Ctrl 0 / Ctrl + Wheel
    const ZOOM_STORAGE_KEY = "zcode.ui.zoomFactor";
    const ZOOM_MIN = 0.65;
    const ZOOM_MAX = 1.75;
    const ZOOM_STEP = 0.1;
    let currentZoom = 1.0;
    let zoomHudEl = null;
    let zoomHudTimer = 0;

    const showZoomHud = (factor) => {
      if (!zoomHudEl || !zoomHudEl.isConnected) {
        zoomHudEl = document.createElement("div");
        zoomHudEl.setAttribute("data-zcode-zoom-hud", "true");
        zoomHudEl.style.cssText =
          "position:fixed;top:48px;right:18px;z-index:99999;pointer-events:none;" +
          "padding:5px 11px;border-radius:8px;font-size:12px;font-weight:600;" +
          "font-family:inherit;letter-spacing:0.02em;backdrop-filter:blur(10px);" +
          "background:rgba(24,24,24,0.88);color:#f3f4f6;border:1px solid rgba(255,255,255,0.16);" +
          "box-shadow:0 6px 20px rgba(0,0,0,0.35);transition:opacity 180ms ease;";
        document.body.appendChild(zoomHudEl);
      }
      zoomHudEl.textContent = `${Math.round(factor * 100)}%`;
      zoomHudEl.style.opacity = "1";
      if (zoomHudTimer) clearTimeout(zoomHudTimer);
      zoomHudTimer = setTimeout(() => {
        if (zoomHudEl) zoomHudEl.style.opacity = "0";
      }, 1100);
    };

    const applyUiZoom = (nextFactor, showHud) => {
      const clamped = Math.round(Math.min(ZOOM_MAX, Math.max(ZOOM_MIN, nextFactor)) * 100) / 100;
      currentZoom = clamped;
      try {
        localStorage.setItem(ZOOM_STORAGE_KEY, String(clamped));
      } catch {}
      post({ cmd: "setZoom", factor: clamped });
      if (showHud) showZoomHud(clamped);
      scheduleSync(true);
    };

    try {
      const savedZoom = parseFloat(localStorage.getItem(ZOOM_STORAGE_KEY) || "1");
      if (Number.isFinite(savedZoom) && savedZoom >= ZOOM_MIN && savedZoom <= ZOOM_MAX && Math.abs(savedZoom - 1) > 0.001) {
        applyUiZoom(savedZoom, false);
      }
    } catch {}

    // Auto-recover once if dist/ chunks changed while the desktop app stayed open
    const tryStaleChunkReload = () => {
      try {
        const last = Number(sessionStorage.getItem("zcode.chunkReloadAt") || "0");
        if (Date.now() - last < 15000) return;
        sessionStorage.setItem("zcode.chunkReloadAt", String(Date.now()));
        window.location.reload();
      } catch {}
    };
    window.addEventListener("vite:preloadError", (e) => {
      e.preventDefault();
      tryStaleChunkReload();
    });
    window.addEventListener("unhandledrejection", (e) => {
      const msg = String(e.reason?.message || e.reason || "");
      if (msg.includes("Failed to fetch dynamically imported module") || msg.includes("Importing a module script failed")) {
        tryStaleChunkReload();
      }
    });

    window.addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && !e.altKey) {
        if (e.code === "Equal" || e.code === "NumpadAdd" || e.key === "+" || e.key === "=") {
          e.preventDefault();
          applyUiZoom(currentZoom + ZOOM_STEP, true);
          return;
        }
        if (e.code === "Minus" || e.code === "NumpadSubtract" || e.key === "-" || e.key === "_") {
          e.preventDefault();
          applyUiZoom(currentZoom - ZOOM_STEP, true);
          return;
        }
        if (e.code === "Digit0" || e.code === "Numpad0" || e.key === "0") {
          e.preventDefault();
          applyUiZoom(1.0, true);
          return;
        }
      }
      if (e.altKey && !e.ctrlKey && !e.metaKey && e.code === "KeyG" && e.key.toLowerCase() !== "g") {
        e.preventDefault();
        const btn = document.querySelector('[data-testid="planet-glass-toggle"]');
        if (btn instanceof HTMLElement) btn.click();
      }
    }, true);

    window.addEventListener("wheel", (e) => {
      if ((e.ctrlKey || e.metaKey) && !e.altKey && e.deltaY !== 0) {
        e.preventDefault();
        applyUiZoom(currentZoom + (e.deltaY < 0 ? ZOOM_STEP : -ZOOM_STEP), true);
      }
    }, { passive: false, capture: true });
    // Keep --zcode-glass-dim live-synced whenever the inline Glass opacity slider moves
    document.addEventListener("input", (e) => {
      const target = e.target;
      if (!(target instanceof HTMLInputElement) || target.type !== "range") return;
      const wrap = target.closest('[data-testid="planet-glass-inline-slider"]');
      if (!wrap) return;
      if (target.getAttribute("data-testid") === "planet-glass-fps-slider") return;
      const pct = Number(target.value);
      if (Number.isFinite(pct) && pct >= 0 && pct <= 90) {
        syncGlassDimVar(pct / 100);
      }
    }, true);
    // Low-overhead fallback sync (1200ms) instead of constant polling
    setInterval(() => {
      if (!document.hidden) computeAndSync(false);
    }, 1200);
    computeAndSync(true);
  };

  window.__zcodeNativePlanetShutdown = () => {
    glassTransitionSeq += 1;
    cancelPendingGlassCleanup();
    cancelGlassPump();
    if (glassExitTimer) {
      clearTimeout(glassExitTimer);
      glassExitTimer = 0;
    }
    if (glassPendingTimer) {
      clearTimeout(glassPendingTimer);
      glassPendingTimer = 0;
    }
    if (planetOutroPendingTimer) {
      clearTimeout(planetOutroPendingTimer);
      planetOutroPendingTimer = 0;
    }
    glassActive = false;
    glassEntering = false;
    glassExiting = false;
    planetOutroActive = false;
    glassCaptureInFlight = false;
    lastBrowserVisible = false;
    setDwmGlassActive(false);
    resetLiveGlassExitStyles();
    releaseAllGlassBackdrops(glassTransitionSeq);
    tabs.clear();
    activeTargetId = "wv-1";
    nextSeq = 2;
    lastSyncKey = "";
    post({ cmd: "shutdownPlanet" });
  };

  if (document.body) startObservers();
  else window.addEventListener("DOMContentLoaded", startObservers, { once: true });
})();
