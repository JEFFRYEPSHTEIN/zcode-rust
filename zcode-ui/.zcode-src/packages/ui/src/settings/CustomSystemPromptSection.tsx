import { useCallback, useEffect, useMemo, useState } from "react";
import { PlusIcon, Trash2Icon, SparklesIcon } from "lucide-react";
import { Button } from "@/components/ui/button.js";
import { Input } from "@/components/ui/input.js";
import { toast } from "@/components/ui/toast.js";
import { useZCodeIntl } from "@/i18n/IntlProvider.js";
import { SettingsFormActions } from "@/settings/SettingsFormActions.js";
import { SettingsFormTextarea } from "@/settings/SettingsFormTextarea.js";
import {
  estimatePromptTokens,
  getActiveCustomPrompt,
  useAgentPromptStore,
  type AgentPromptApplyMode,
  type AgentPromptSettingService,
} from "@/store/agentPromptStore.js";
import { cn } from "@/components/lib/utils.js";

export function CustomSystemPromptSection({
  settingService,
}: {
  settingService: AgentPromptSettingService;
}) {
  const { intl } = useZCodeIntl();
  const hydrated = useAgentPromptStore((state) => state.hydrated);
  const saving = useAgentPromptStore((state) => state.saving);
  const preset = useAgentPromptStore((state) => state.preset);
  const applyMode = useAgentPromptStore((state) => state.applyMode);
  const activeCustomId = useAgentPromptStore((state) => state.activeCustomId);
  const customPrompts = useAgentPromptStore((state) => state.customPrompts);
  const hydrate = useAgentPromptStore((state) => state.hydrate);
  const setApplyMode = useAgentPromptStore((state) => state.setApplyMode);
  const saveCustomPrompt = useAgentPromptStore((state) => state.saveCustomPrompt);
  const selectCustomPrompt = useAgentPromptStore((state) => state.selectCustomPrompt);
  const deleteCustomPrompt = useAgentPromptStore((state) => state.deleteCustomPrompt);

  const [editingId, setEditingId] = useState<string | null>(null);
  const [nameDraft, setNameDraft] = useState("");
  const [contentDraft, setContentDraft] = useState("");
  const [initializedFromStore, setInitializedFromStore] = useState(false);

  useEffect(() => {
    if (!hydrated) {
      void hydrate(settingService);
    }
  }, [hydrated, hydrate, settingService]);

  useEffect(() => {
    if (!hydrated || initializedFromStore) return;
    const active = getActiveCustomPrompt({ customPrompts, activeCustomId });
    if (active) {
      setEditingId(active.id);
      setNameDraft(active.name);
      setContentDraft(active.content);
    }
    setInitializedFromStore(true);
  }, [activeCustomId, customPrompts, hydrated, initializedFromStore]);

  const handleNewPrompt = useCallback(() => {
    setEditingId(null);
    setNameDraft("");
    setContentDraft("");
  }, []);

  const handleSelectSaved = useCallback(
    (id: string) => {
      const target = customPrompts.find((item) => item.id === id);
      if (!target) return;
      setEditingId(target.id);
      setNameDraft(target.name);
      setContentDraft(target.content);
      void selectCustomPrompt(settingService, target.id, preset === "custom");
    },
    [customPrompts, preset, selectCustomPrompt, settingService],
  );

  const handleDeleteSaved = useCallback(
    async (id: string) => {
      try {
        await deleteCustomPrompt(settingService, id);
        if (editingId === id) {
          const remaining = useAgentPromptStore.getState().customPrompts;
          const next = remaining[0] ?? null;
          setEditingId(next?.id ?? null);
          setNameDraft(next?.name ?? "");
          setContentDraft(next?.content ?? "");
        }
      } catch {
        toast(intl.formatMessage({ id: "settings.customPrompt.saveFailed" }));
      }
    },
    [deleteCustomPrompt, editingId, intl, settingService],
  );

  const handleSave = useCallback(
    async (activate: boolean) => {
      if (!contentDraft.trim() || saving) return;
      try {
        const saved = await saveCustomPrompt(settingService, {
          id: editingId,
          name: nameDraft,
          content: contentDraft,
          activate,
        });
        setEditingId(saved.id);
        setNameDraft(saved.name);
        setContentDraft(saved.content);
        toast(intl.formatMessage({ id: "settings.customPrompt.savedToast" }));
      } catch {
        toast(intl.formatMessage({ id: "settings.customPrompt.saveFailed" }));
      }
    },
    [contentDraft, editingId, intl, nameDraft, saveCustomPrompt, saving, settingService],
  );

  const handleModeChange = useCallback(
    (mode: AgentPromptApplyMode) => {
      void setApplyMode(settingService, mode);
    },
    [setApplyMode, settingService],
  );

  const stats = useMemo(
    () => ({
      chars: contentDraft.length,
      tokens: estimatePromptTokens(contentDraft),
    }),
    [contentDraft],
  );

  const canSave = contentDraft.trim().length > 0 && !saving;

  return (
    <div className="space-y-4 rounded-xl border border-border bg-surface/60 p-4">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="space-y-1">
          <div className="flex items-center gap-2">
            <SparklesIcon className="size-4 text-emerald-600 dark:text-emerald-400" />
            <h3 className="text-ui-lg font-medium text-foreground">
              {intl.formatMessage({ id: "settings.customPrompt.title" })}
            </h3>
            {preset === "custom" ? (
              <span className="rounded-full bg-cyan-500/15 px-2 py-0.5 text-ui-xs font-medium text-cyan-700 dark:text-cyan-300">
                {intl.formatMessage({ id: "settings.customPrompt.activeBadge" })}
              </span>
            ) : null}
          </div>
          <p className="text-ui-base text-foreground-subtle">
            {intl.formatMessage({ id: "settings.customPrompt.description" })}
          </p>
        </div>

        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={handleNewPrompt}
          className="gap-1.5"
        >
          <PlusIcon className="size-3.5" />
          {intl.formatMessage({ id: "settings.customPrompt.newPrompt" })}
        </Button>
      </div>

      {/* Mode toggle: Replace vs Append */}
      <div className="space-y-1.5">
        <span className="block text-ui-sm font-medium text-foreground-subtle">
          {intl.formatMessage({ id: "settings.customPrompt.modeLabel" })}
        </span>
        <div className="inline-flex flex-wrap gap-1.5 rounded-lg border border-border bg-background/60 p-1">
          <button
            type="button"
            onClick={() => handleModeChange("replace")}
            className={cn(
              "rounded-md px-3 py-1.5 text-ui-sm font-medium transition-colors",
              applyMode === "replace"
                ? "bg-foreground text-background"
                : "text-foreground-subtle hover:text-foreground",
            )}
          >
            {intl.formatMessage({ id: "settings.customPrompt.modeReplace" })}
          </button>
          <button
            type="button"
            onClick={() => handleModeChange("append")}
            className={cn(
              "rounded-md px-3 py-1.5 text-ui-sm font-medium transition-colors",
              applyMode === "append"
                ? "bg-foreground text-background"
                : "text-foreground-subtle hover:text-foreground",
            )}
          >
            {intl.formatMessage({ id: "settings.customPrompt.modeAppend" })}
          </button>
        </div>
      </div>

      {/* Saved custom prompts list */}
      {customPrompts.length > 0 ? (
        <div className="space-y-1.5">
          <span className="block text-ui-sm font-medium text-foreground-subtle">
            {intl.formatMessage({ id: "settings.customPrompt.savedListLabel" })}
          </span>
          <div className="flex flex-wrap gap-2">
            {customPrompts.map((item) => {
              const selected = editingId === item.id;
              const isActive = activeCustomId === item.id;
              return (
                <div
                  key={item.id}
                  className={cn(
                    "inline-flex items-center gap-1 rounded-lg border px-2.5 py-1 text-ui-sm transition-colors",
                    selected
                      ? "border-cyan-500/50 dark:border-cyan-400/60 bg-cyan-500/10 text-foreground"
                      : "border-border bg-background/50 text-foreground-subtle hover:text-foreground",
                  )}
                >
                  <button
                    type="button"
                    onClick={() => handleSelectSaved(item.id)}
                    className="flex items-center gap-1.5 font-medium"
                  >
                    {isActive && preset === "custom" ? (
                      <span className="size-1.5 rounded-full bg-cyan-600 dark:bg-cyan-400" />
                    ) : null}
                    <span>{item.name}</span>
                  </button>
                  <button
                    type="button"
                    aria-label={intl.formatMessage({ id: "settings.customPrompt.delete" })}
                    onClick={() => void handleDeleteSaved(item.id)}
                    className="ml-1 rounded p-0.5 text-foreground-subtlest transition-colors hover:bg-destructive/15 hover:text-destructive"
                  >
                    <Trash2Icon className="size-3.5" />
                  </button>
                </div>
              );
            })}
          </div>
        </div>
      ) : null}

      {/* Name + Content fields */}
      <div className="space-y-3">
        <div className="space-y-1.5">
          <label className="block text-ui-sm font-medium text-foreground-subtle">
            {intl.formatMessage({ id: "settings.customPrompt.nameLabel" })}
          </label>
          <Input
            value={nameDraft}
            onChange={(event) => setNameDraft(event.target.value)}
            placeholder={intl.formatMessage({ id: "settings.customPrompt.namePlaceholder" })}
            disabled={saving}
            className="h-9 text-ui-base"
          />
        </div>

        <div className="space-y-1.5">
          <div className="flex items-center justify-between gap-2">
            <label className="block text-ui-sm font-medium text-foreground-subtle">
              {intl.formatMessage({ id: "settings.customPrompt.contentLabel" })}
            </label>
            <span className="text-ui-xs tabular-nums text-foreground-subtlest">
              {intl.formatMessage({ id: "settings.customPrompt.charCount" }, stats)}
            </span>
          </div>
          <SettingsFormTextarea
            value={contentDraft}
            onChange={(event) => setContentDraft(event.target.value)}
            onKeyDown={(event) => {
              if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "s") {
                event.preventDefault();
                if (canSave) void handleSave(true);
              }
            }}
            spellCheck={false}
            disabled={saving}
            className="min-h-40 w-full text-ui-base"
            placeholder={intl.formatMessage({ id: "settings.customPrompt.contentPlaceholder" })}
          />
        </div>
      </div>

      <SettingsFormActions>
        <Button size="lg" disabled={!canSave} onClick={() => void handleSave(true)}>
          {intl.formatMessage({ id: "settings.customPrompt.saveAndUse" })}
        </Button>
        <Button
          variant="outline"
          size="lg"
          disabled={!canSave}
          onClick={() => void handleSave(false)}
        >
          {intl.formatMessage({ id: "common.save" })}
        </Button>
      </SettingsFormActions>
    </div>
  );
}
