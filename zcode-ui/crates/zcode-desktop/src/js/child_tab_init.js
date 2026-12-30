(() => {
  const origOpen = window.open;
  window.open = function(url, target, features) {
    if (url && typeof url === "string" && !url.startsWith("javascript:")) {
      window.location.href = url;
      return window;
    }
    return origOpen ? origOpen.apply(this, arguments) : null;
  };
  document.addEventListener("click", (e) => {
    const a = e.target && e.target.closest ? e.target.closest("a[href]") : null;
    if (a && a.target === "_blank") {
      a.target = "_self";
    }
  }, true);
  window.addEventListener("keydown", (e) => {
    if (e.altKey && !e.ctrlKey && !e.metaKey && (e.code === "KeyG" || e.key.toLowerCase() === "g")) {
      e.preventDefault();
      try { window.ipc && window.ipc.postMessage("toggleGlass"); } catch {}
    }
  }, true);
  // Option 2: Edge-to-edge cover video fill in fullscreen / theater mode (eliminates side pillarbox bars)
  const injectCoverVideoCss = () => {
    if (document.getElementById("zcode-planet-video-cover")) return;
    const st = document.createElement("style");
    st.id = "zcode-planet-video-cover";
    st.textContent = `
      .html5-video-player.ytp-fullscreen video.html5-main-video,
      ytd-watch-flexy[fullscreen] video.html5-main-video,
      ytd-watch-flexy[theater] #player-full-bleed-container video.html5-main-video,
      ytd-watch-flexy[theater] #full-bleed-container video.html5-main-video,
      :fullscreen video {
        width: 100% !important;
        height: 100% !important;
        left: 0 !important;
        top: 0 !important;
        object-fit: cover !important;
      }
      .html5-video-player.ytp-fullscreen .html5-video-container,
      ytd-watch-flexy[fullscreen] .html5-video-container,
      ytd-watch-flexy[theater] #player-full-bleed-container .html5-video-container,
      ytd-watch-flexy[theater] #full-bleed-container .html5-video-container {
        width: 100% !important;
        height: 100% !important;
        left: 0 !important;
        top: 0 !important;
      }
    `;
    (document.head || document.documentElement).appendChild(st);
  };
  if (document.head || document.documentElement) injectCoverVideoCss();
  document.addEventListener("DOMContentLoaded", injectCoverVideoCss, { once: true });
})();
