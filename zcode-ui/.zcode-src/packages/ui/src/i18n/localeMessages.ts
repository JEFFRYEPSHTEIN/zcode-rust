import type { Locale } from "@zcode/shared";
import enUS from "./locales/en-US.js";

/**
 * Lazy-loaded locale tables: only `en-US` is bundled synchronously on startup
 * (~550KB instead of 6.2MB for all 10 languages). Other locales load on demand
 * into the shared `LOCALE_MESSAGES` cache and trigger an instant Intl re-render.
 */
export const LOCALE_MESSAGES: Record<Locale, Record<string, string>> = {
  "zh-CN": enUS,
  "en-US": enUS,
  "ja-JP": enUS,
  "ko-KR": enUS,
  "es-ES": enUS,
  "pt-BR": enUS,
  "ru-RU": enUS,
  "id-ID": enUS,
  "hi-IN": enUS,
  "tr-TR": enUS,
};

const loadedLocales = new Set<Locale>(["en-US"]);
const inflightLoads = new Map<Locale, Promise<boolean>>();

const LOCALE_LOADERS: Partial<Record<Locale, () => Promise<{ default: Record<string, string> }>>> = {
  "zh-CN": () => import("./locales/zh-CN.js"),
  "ja-JP": () => import("./locales/ja-JP.js"),
  "ko-KR": () => import("./locales/ko-KR.js"),
  "es-ES": () => import("./locales/es-ES.js"),
  "pt-BR": () => import("./locales/pt-BR.js"),
  "ru-RU": () => import("./locales/ru-RU.js"),
  "id-ID": () => import("./locales/id-ID.js"),
  "hi-IN": () => import("./locales/hi-IN.js"),
  "tr-TR": () => import("./locales/tr-TR.js"),
};

export function isLocaleLoaded(locale: Locale): boolean {
  return loadedLocales.has(locale);
}

export function ensureLocaleMessages(locale: Locale): Promise<boolean> {
  if (loadedLocales.has(locale)) {
    return Promise.resolve(false);
  }
  const existing = inflightLoads.get(locale);
  if (existing) {
    return existing;
  }
  const loader = LOCALE_LOADERS[locale];
  if (!loader) {
    loadedLocales.add(locale);
    return Promise.resolve(false);
  }
  const promise = loader()
    .then((mod) => {
      const table = mod.default;
      LOCALE_MESSAGES[locale] = locale === "zh-CN" ? table : { ...enUS, ...table };
      loadedLocales.add(locale);
      return true;
    })
    .catch(() => false)
    .finally(() => {
      inflightLoads.delete(locale);
    });
  inflightLoads.set(locale, promise);
  return promise;
}
