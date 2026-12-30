import { useEffect, useSyncExternalStore } from "react";
import type { ModelConnectivityResult } from "@zcode/shared";

export type BoltState =
  | "unchecked"
  | "checking"
  | "fast"
  | "normal"
  | "cooldown"
  | "dead";

export interface KeySlotProbeResult {
  slotId: string;
  label: string;
  keyMask: string;
  bolt: BoltState;
  ttftMs?: number | null;
  statusCode: number;
  retryAfterSecs?: number | null;
  error?: string | null;
  errorCode?: string | null;
}

export interface ModelHealthEntry {
  providerId: string;
  modelId: string;
  bolt: BoltState;
  ttftMs?: number | null;
  statusCode?: number;
  retryAfterSecs?: number | null;
  activeKeysCount?: number;
  totalKeysCount?: number;
  keyResults?: KeySlotProbeResult[];
  error?: string | null;
  checkedAt?: number;
}

export type ExtendedConnectivityResult = ModelConnectivityResult & {
  latencyMs?: number;
  ttftMs?: number | null;
  statusCode?: number;
  bolt?: BoltState;
  retryAfterSecs?: number | null;
  activeKeysCount?: number;
  totalKeysCount?: number;
  keyResults?: KeySlotProbeResult[];
  checkedAt?: number;
};

const UNCHECKED_FALLBACK: ModelHealthEntry = {
  providerId: "",
  modelId: "",
  bolt: "unchecked",
};

const listeners = new Set<() => void>();
let healthMap = new Map<string, ModelHealthEntry>();
let hydratedFromHost = false;

function emit() {
  for (const listener of listeners) {
    listener();
  }
}

export function modelHealthKey(providerId: string, modelId: string): string {
  return `${providerId.trim()}::${modelId.trim()}`;
}

export function parseModelSelectionValue(
  rawValue: string,
  fallbackModelName?: string,
): { providerId: string; modelId: string } | null {
  const trimmed = rawValue.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("{")) {
    try {
      const parsed = JSON.parse(trimmed) as { providerId?: string; modelName?: string; modelId?: string };
      if (parsed.providerId && (parsed.modelName || parsed.modelId)) {
        return {
          providerId: parsed.providerId,
          modelId: parsed.modelName || parsed.modelId || "",
        };
      }
    } catch {
      // fall through
    }
  }
  const doubleColon = trimmed.indexOf("::");
  if (doubleColon > 0) {
    return {
      providerId: trimmed.slice(0, doubleColon),
      modelId: trimmed.slice(doubleColon + 2),
    };
  }
  const slash = trimmed.indexOf("/");
  if (slash > 0) {
    return {
      providerId: trimmed.slice(0, slash),
      modelId: trimmed.slice(slash + 1),
    };
  }
  if (fallbackModelName && trimmed !== fallbackModelName) {
    return { providerId: trimmed, modelId: fallbackModelName };
  }
  return null;
}

function inferBoltFromResult(res: ExtendedConnectivityResult): BoltState {
  if (res.bolt) return res.bolt;
  if (res.success) {
    const ms = res.ttftMs ?? res.latencyMs ?? 0;
    if (ms < 400) return "fast";
    if (ms <= 1000) return "normal";
    return "cooldown";
  }
  if (res.statusCode === 429 || res.error?.code === "rate-limited") {
    return "cooldown";
  }
  return "dead";
}

export const modelHealthActions = {
  setChecking(providerId: string, modelId: string) {
    const key = modelHealthKey(providerId, modelId);
    const prev = healthMap.get(key);
    const next = new Map(healthMap);
    next.set(key, {
      ...prev,
      providerId,
      modelId,
      bolt: "checking",
      error: null,
    });
    healthMap = next;
    emit();
  },

  recordFromConnectivityResult(
    providerId: string,
    modelId: string,
    raw: ModelConnectivityResult,
  ) {
    const res = raw as ExtendedConnectivityResult;
    const key = modelHealthKey(providerId, modelId);
    const bolt = inferBoltFromResult(res);
    const ttftMs = res.success ? (res.ttftMs ?? res.latencyMs ?? null) : null;
    const error = res.success ? null : (res.error?.message ?? "Connection failed");
    const next = new Map(healthMap);
    next.set(key, {
      providerId,
      modelId,
      bolt,
      ttftMs,
      statusCode: res.statusCode,
      retryAfterSecs: res.retryAfterSecs ?? null,
      activeKeysCount: res.activeKeysCount,
      totalKeysCount: res.totalKeysCount,
      keyResults: res.keyResults,
      error,
      checkedAt: res.checkedAt ?? Date.now(),
    });
    healthMap = next;
    emit();
  },

  recordError(providerId: string, modelId: string, errorMessage: string) {
    const key = modelHealthKey(providerId, modelId);
    const next = new Map(healthMap);
    next.set(key, {
      providerId,
      modelId,
      bolt: "dead",
      ttftMs: null,
      error: errorMessage,
      checkedAt: Date.now(),
    });
    healthMap = next;
    emit();
  },

  hydrateSnapshot(snapshot: Record<string, ModelHealthEntry> | null | undefined) {
    if (!snapshot || typeof snapshot !== "object") return;
    const next = new Map(healthMap);
    let changed = false;
    for (const [k, entry] of Object.entries(snapshot)) {
      if (entry && typeof entry === "object" && entry.bolt) {
        next.set(k, entry);
        changed = true;
      }
    }
    if (changed) {
      healthMap = next;
      emit();
    }
  },

  async probeModel(
    providerSettingsService: {
      testModelConnectivity: (params: {
        workspacePath: string;
        providerId: string;
        modelId: string;
      }) => Promise<ModelConnectivityResult>;
    },
    providerId: string,
    modelId: string,
  ): Promise<ModelConnectivityResult | null> {
    if (!providerId.trim() || !modelId.trim()) return null;
    this.setChecking(providerId, modelId);
    try {
      const res = await providerSettingsService.testModelConnectivity({
        workspacePath: ".",
        providerId,
        modelId,
      });
      this.recordFromConnectivityResult(providerId, modelId, res);
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.recordError(providerId, modelId, msg);
      return null;
    }
  },

  async probeProviderKeys(
    providerSettingsService: {
      testModelConnectivity: (params: {
        workspacePath: string;
        providerId: string;
        modelId: string;
        baseUrl?: string;
        apiKey?: string;
        apiType?: string;
      }) => Promise<ModelConnectivityResult>;
    },
    params: {
      providerId: string;
      baseUrl?: string;
      apiKey?: string;
      apiType?: string;
    },
  ): Promise<ModelConnectivityResult | null> {
    const providerId = params.providerId.trim();
    if (!providerId) return null;
    this.setChecking(providerId, "");
    try {
      const res = await providerSettingsService.testModelConnectivity({
        workspacePath: ".",
        providerId,
        modelId: "",
        baseUrl: params.baseUrl,
        apiKey: params.apiKey,
        apiType: params.apiType,
      });
      this.recordFromConnectivityResult(providerId, "", res);
      return res;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.recordError(providerId, "", msg);
      return null;
    }
  },
};

export function useProviderKeysHealth(
  providerId: string | undefined,
): ModelHealthEntry {
  const key = providerId?.trim() ? modelHealthKey(providerId, "") : "";
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => {
        listeners.delete(cb);
      };
    },
    () => (key ? (healthMap.get(key) ?? UNCHECKED_FALLBACK) : UNCHECKED_FALLBACK),
    () => UNCHECKED_FALLBACK,
  );
}

export function useModelHealth(
  providerId: string | undefined,
  modelId: string | undefined,
): ModelHealthEntry {
  const key = providerId && modelId ? modelHealthKey(providerId, modelId) : "";
  return useSyncExternalStore(
    (cb) => {
      listeners.add(cb);
      return () => {
        listeners.delete(cb);
      };
    },
    () => (key ? (healthMap.get(key) ?? UNCHECKED_FALLBACK) : UNCHECKED_FALLBACK),
    () => UNCHECKED_FALLBACK,
  );
}

export function useModelHealthHydration(providerSettingsService: unknown) {
  useEffect(() => {
    if (hydratedFromHost || !providerSettingsService) return;
    const svc = providerSettingsService as {
      getModelHealthSnapshot?: () => Promise<Record<string, ModelHealthEntry>>;
    };
    if (typeof svc.getModelHealthSnapshot !== "function") return;
    hydratedFromHost = true;
    void svc
      .getModelHealthSnapshot()
      .then((snap) => modelHealthActions.hydrateSnapshot(snap))
      .catch(() => {
        hydratedFromHost = false;
      });
  }, [providerSettingsService]);
}
