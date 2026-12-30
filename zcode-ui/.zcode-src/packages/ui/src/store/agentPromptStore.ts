import { create } from "zustand";
import type { ISettingService } from "@zcode/services";

export type AgentPromptPresetKind = "default" | "custom";
export type AgentPromptApplyMode = "replace" | "append";

export interface CustomSystemPromptEntry {
  id: string;
  name: string;
  content: string;
}

export type AgentPromptSettingService = Pick<ISettingService, "get" | "update">;

interface AgentPromptState {
  hydrated: boolean;
  loading: boolean;
  saving: boolean;
  preset: AgentPromptPresetKind;
  applyMode: AgentPromptApplyMode;
  activeCustomId: string | null;
  customPrompts: CustomSystemPromptEntry[];
  hydrate: (settingService: AgentPromptSettingService | null | undefined) => Promise<void>;
  applyFromRaw: (raw: Record<string, unknown> | null | undefined) => void;
  setPreset: (
    settingService: AgentPromptSettingService | null | undefined,
    preset: AgentPromptPresetKind,
  ) => Promise<void>;
  setApplyMode: (
    settingService: AgentPromptSettingService | null | undefined,
    mode: AgentPromptApplyMode,
  ) => Promise<void>;
  saveCustomPrompt: (
    settingService: AgentPromptSettingService | null | undefined,
    entry: { id?: string | null; name: string; content: string; activate?: boolean },
  ) => Promise<CustomSystemPromptEntry>;
  selectCustomPrompt: (
    settingService: AgentPromptSettingService | null | undefined,
    id: string,
    activate?: boolean,
  ) => Promise<void>;
  deleteCustomPrompt: (
    settingService: AgentPromptSettingService | null | undefined,
    id: string,
  ) => Promise<void>;
}

function parseCustomPrompts(raw: unknown): CustomSystemPromptEntry[] {
  if (!Array.isArray(raw)) return [];
  const out: CustomSystemPromptEntry[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object") continue;
    const rec = item as Record<string, unknown>;
    const id = typeof rec.id === "string" && rec.id.trim() ? rec.id.trim() : "";
    const name = typeof rec.name === "string" ? rec.name.trim() : "";
    const content = typeof rec.content === "string" ? rec.content : "";
    if (!id || !content.trim()) continue;
    out.push({ id, name: name || "Custom", content });
  }
  return out;
}

async function persistSettings(
  settingService: AgentPromptSettingService | null | undefined,
  patch: Record<string, unknown>,
): Promise<void> {
  if (!settingService || typeof settingService.update !== "function") return;
  await settingService.update(patch as Parameters<ISettingService["update"]>[0]);
}

export function getActiveCustomPrompt(state: {
  customPrompts: CustomSystemPromptEntry[];
  activeCustomId: string | null;
}): CustomSystemPromptEntry | null {
  if (state.customPrompts.length === 0) return null;
  if (state.activeCustomId) {
    const found = state.customPrompts.find((p) => p.id === state.activeCustomId);
    if (found) return found;
  }
  return state.customPrompts[0] ?? null;
}

export function estimatePromptTokens(text: string): number {
  let ascii = 0;
  let nonAscii = 0;
  for (const ch of text) {
    const code = ch.codePointAt(0) ?? 0;
    if (code < 128) ascii += 1;
    else nonAscii += 1;
  }
  return Math.ceil(ascii / 4) + nonAscii;
}

export const useAgentPromptStore = create<AgentPromptState>((set, get) => ({
  hydrated: false,
  loading: false,
  saving: false,
  preset: "default",
  applyMode: "replace",
  activeCustomId: null,
  customPrompts: [],

  applyFromRaw: (raw) => {
    if (!raw || typeof raw !== "object") {
      set({ hydrated: true, loading: false });
      return;
    }
    const preset: AgentPromptPresetKind =
      raw.agentSystemPromptPreset === "custom" ? "custom" : "default";
    const applyMode: AgentPromptApplyMode =
      raw.agentSystemPromptMode === "append" ? "append" : "replace";
    const customPrompts = parseCustomPrompts(raw.agentCustomSystemPrompts);
    const rawActiveId =
      typeof raw.agentActiveCustomPromptId === "string" && raw.agentActiveCustomPromptId.trim()
        ? raw.agentActiveCustomPromptId.trim()
        : null;
    const activeCustomId =
      rawActiveId && customPrompts.some((p) => p.id === rawActiveId)
        ? rawActiveId
        : (customPrompts[0]?.id ?? null);
    set({
      hydrated: true,
      loading: false,
      preset,
      applyMode,
      activeCustomId,
      customPrompts,
    });
  },

  hydrate: async (settingService) => {
    if (get().loading) return;
    if (!settingService || typeof settingService.get !== "function") {
      set({ hydrated: true });
      return;
    }
    set({ loading: true });
    try {
      const settings = await settingService.get();
      get().applyFromRaw(settings as unknown as Record<string, unknown>);
    } catch {
      set({ loading: false, hydrated: true });
    }
  },

  setPreset: async (settingService, preset) => {
    const prev = get().preset;
    const applyMode = get().applyMode;
    set({ preset });
    try {
      await persistSettings(settingService, {
        agentSystemPromptPreset: preset,
        agentSystemPromptMode: applyMode,
      });
    } catch {
      set({ preset: prev });
    }
  },

  setApplyMode: async (settingService, mode) => {
    const prev = get().applyMode;
    set({ applyMode: mode });
    try {
      await persistSettings(settingService, {
        agentSystemPromptMode: mode,
      });
    } catch {
      set({ applyMode: prev });
    }
  },

  saveCustomPrompt: async (settingService, { id, name, content, activate }) => {
    const trimmedContent = content.trim();
    const trimmedName = name.trim() || "Custom";
    const current = get().customPrompts;
    const existingIndex = id ? current.findIndex((item) => item.id === id) : -1;
    const entry: CustomSystemPromptEntry =
      existingIndex >= 0
        ? { id: current[existingIndex]!.id, name: trimmedName, content: trimmedContent }
        : {
            id: `custom-${Date.now().toString(36)}`,
            name: trimmedName,
            content: trimmedContent,
          };

    const nextList =
      existingIndex >= 0
        ? current.map((item, idx) => (idx === existingIndex ? entry : item))
        : [...current, entry];
    const nextPreset: AgentPromptPresetKind = activate ? "custom" : get().preset;
    const nextMode = get().applyMode;

    set({
      saving: true,
      customPrompts: nextList,
      activeCustomId: entry.id,
      preset: nextPreset,
    });
    try {
      await persistSettings(settingService, {
        agentCustomSystemPrompts: nextList,
        agentActiveCustomPromptId: entry.id,
        agentSystemPromptPreset: nextPreset,
        agentSystemPromptMode: nextMode,
      });
      set({ saving: false });
      return entry;
    } catch (error) {
      set({ saving: false });
      throw error;
    }
  },

  selectCustomPrompt: async (settingService, id, activate = false) => {
    const exists = get().customPrompts.some((p) => p.id === id);
    if (!exists) return;
    const nextPreset: AgentPromptPresetKind = activate ? "custom" : get().preset;
    set({ activeCustomId: id, preset: nextPreset });
    await persistSettings(settingService, {
      agentActiveCustomPromptId: id,
      agentSystemPromptPreset: nextPreset,
    });
  },

  deleteCustomPrompt: async (settingService, id) => {
    const nextList = get().customPrompts.filter((p) => p.id !== id);
    const nextActiveId =
      get().activeCustomId === id ? (nextList[0]?.id ?? null) : get().activeCustomId;
    const nextPreset: AgentPromptPresetKind =
      nextList.length === 0 && get().preset === "custom" ? "default" : get().preset;
    set({
      customPrompts: nextList,
      activeCustomId: nextActiveId,
      preset: nextPreset,
    });
    await persistSettings(settingService, {
      agentCustomSystemPrompts: nextList,
      agentActiveCustomPromptId: nextActiveId,
      agentSystemPromptPreset: nextPreset,
    });
  },
}));
