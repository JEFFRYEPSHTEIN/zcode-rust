const PENDING_KEY = "__zcodePendingSettingsSection";

type PendingHost = Window & {
  [PENDING_KEY]?: string | null;
};

/**
 * Reliably opens Settings on a specific section even when `SettingsPage` is
 * lazy-loaded and not yet mounted (avoids losing synchronous CustomEvents).
 */
export function navigateToSettingsSection(openSettingsTab: () => void, section: string): void {
  if (typeof window !== "undefined") {
    (window as PendingHost)[PENDING_KEY] = section;
  }
  openSettingsTab();
  if (typeof window !== "undefined") {
    window.dispatchEvent(
      new CustomEvent("zcode:open-settings-section", {
        detail: { section },
      }),
    );
  }
}

export function consumePendingZCodeSettingsSection(): string | null {
  if (typeof window === "undefined") return null;
  const host = window as PendingHost;
  const next = host[PENDING_KEY];
  if (typeof next === "string" && next.trim().length > 0) {
    host[PENDING_KEY] = null;
    return next.trim();
  }
  return null;
}
