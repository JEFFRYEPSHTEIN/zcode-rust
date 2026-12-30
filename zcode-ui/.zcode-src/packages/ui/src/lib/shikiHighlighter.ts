import type { BundledLanguage, BundledTheme, HighlighterGeneric, ThemedToken } from "shiki";
import { logger } from "@/logger.js";
import { uiMemoryDiagnosticsRegistry } from "@/lib/memoryDiagnostics.js";

export interface TokenizedCode {
  tokens: ThemedToken[][];
  fg: string;
  bg: string;
}

const FALLBACK_CODE_LANGUAGE: BundledLanguage = "log";
const PLAIN_TEXT_CODE_LANGUAGES = new Set([
  "",
  "text",
  "txt",
  "plain",
  "plaintext",
  "log",
  "output",
]);

let shikiModPromise: Promise<typeof import("shiki")> | null = null;
let bundledLanguageIds: Set<string> | null = null;
let bundledLanguageAliases: Map<string, string> | null = null;

async function loadShiki() {
  if (!shikiModPromise) {
    shikiModPromise = import("shiki").then((mod) => {
      bundledLanguageIds = new Set(Object.keys(mod.bundledLanguages));
      bundledLanguageAliases = new Map(
        mod.bundledLanguagesInfo.flatMap((info) =>
          (info.aliases ?? []).map((alias) => [alias, info.id] as const),
        ),
      );
      return mod;
    });
  }
  return shikiModPromise;
}

export function shouldUseSyntaxHighlighting(language: string): boolean {
  const candidate = language.trim().toLowerCase();
  if (PLAIN_TEXT_CODE_LANGUAGES.has(candidate)) {
    return false;
  }
  if (bundledLanguageIds && bundledLanguageAliases) {
    return bundledLanguageIds.has(candidate) || bundledLanguageAliases.has(candidate);
  }
  return candidate.length > 0 && /^[a-z0-9_+#.-]+$/.test(candidate);
}

function resolveLoadedCodeLanguage(language: string): BundledLanguage {
  const candidate = language.trim().toLowerCase();
  if (!candidate || !bundledLanguageIds || !bundledLanguageAliases) {
    return FALLBACK_CODE_LANGUAGE;
  }
  const alias = bundledLanguageAliases.get(candidate);
  if (alias && bundledLanguageIds.has(alias)) {
    return alias as BundledLanguage;
  }
  if (bundledLanguageIds.has(candidate)) {
    return candidate as BundledLanguage;
  }
  return FALLBACK_CODE_LANGUAGE;
}

const highlighterCache = new Map<
  string,
  Promise<HighlighterGeneric<BundledLanguage, BundledTheme>>
>();
const tokensCache = new Map<string, TokenizedCode>();
const subscribers = new Map<string, Set<(result: TokenizedCode) => void>>();

uiMemoryDiagnosticsRegistry.register("shiki", () => ({
  tokensCache: tokensCache.size,
  highlighters: highlighterCache.size,
}));

const getResolvedCodeTheme = (theme?: BundledTheme): BundledTheme => {
  if (theme) {
    return theme;
  }
  if (typeof document !== "undefined" && document.documentElement.classList.contains("dark")) {
    return "github-dark";
  }
  return "github-light";
};

const getCodeTokensCacheKey = (
  code: string,
  language: string,
  theme: BundledTheme,
) => {
  const start = code.slice(0, 100);
  const end = code.length > 100 ? code.slice(-100) : "";
  return `${theme}:${language}:${code.length}:${start}:${end}`;
};

const getHighlighter = async (
  rawLanguage: string,
  theme: BundledTheme,
): Promise<{ highlighter: HighlighterGeneric<BundledLanguage, BundledTheme>; language: BundledLanguage }> => {
  const shiki = await loadShiki();
  const language = resolveLoadedCodeLanguage(rawLanguage);
  const cacheKey = `${theme}:${language}`;
  let cached = highlighterCache.get(cacheKey);
  if (!cached) {
    cached = shiki.createHighlighter({
      langs: [language],
      themes: [theme],
    });
    highlighterCache.set(cacheKey, cached);
  }
  const highlighter = await cached;
  return { highlighter, language };
};

export const createRawCodeTokens = (code: string): TokenizedCode => ({
  bg: "transparent",
  fg: "inherit",
  tokens: code.split("\n").map((line) =>
    line === ""
      ? []
      : [
          {
            color: "inherit",
            content: line,
          } as ThemedToken,
        ],
  ),
});

export const highlightCode = (
  code: string,
  language: string,
  theme?: BundledTheme,
  callback?: (result: TokenizedCode) => void,
): TokenizedCode | null => {
  if (!shouldUseSyntaxHighlighting(language)) {
    return createRawCodeTokens(code);
  }

  const resolvedTheme = getResolvedCodeTheme(theme);
  const normalizedKeyLang = language.trim().toLowerCase() || FALLBACK_CODE_LANGUAGE;
  const tokensCacheKey = getCodeTokensCacheKey(code, normalizedKeyLang, resolvedTheme);

  const cached = tokensCache.get(tokensCacheKey);
  if (cached) {
    if (callback) {
      queueMicrotask(() => callback(cached));
    }
    return cached;
  }

  if (callback) {
    if (!subscribers.has(tokensCacheKey)) {
      subscribers.set(tokensCacheKey, new Set());
    }
    subscribers.get(tokensCacheKey)?.add(callback);
  }

  getHighlighter(normalizedKeyLang, resolvedTheme)
    .then(({ highlighter, language: resolvedLanguage }) => {
      const availableLangs = highlighter.getLoadedLanguages();
      const langToUse = availableLangs.includes(resolvedLanguage)
        ? resolvedLanguage
        : FALLBACK_CODE_LANGUAGE;

      const result = highlighter.codeToTokens(code, {
        lang: langToUse,
        theme: resolvedTheme,
      });

      const tokenized: TokenizedCode = {
        bg: "transparent",
        fg: result.fg ?? "inherit",
        tokens: result.tokens,
      };

      tokensCache.set(tokensCacheKey, tokenized);

      const subs = subscribers.get(tokensCacheKey);
      if (subs) {
        for (const sub of subs) {
          sub(tokenized);
        }
      }
      subscribers.delete(tokensCacheKey);
    })
    .catch((error) => {
      logger.error(
        `[ShikiHighlighter] 代码高亮失败: language=${normalizedKeyLang}, theme=${resolvedTheme}`,
        error,
      );
      subscribers.delete(tokensCacheKey);
    });

  return null;
};
