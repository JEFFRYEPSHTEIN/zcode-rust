import { memo, useCallback, useEffect } from "react";
import { Lock } from "lucide-react";
import { useServices } from "@/hooks/useServices.js";
import { useZCodeIntl } from "@/i18n/IntlProvider.js";
import { ControlHintTooltip } from "@/ControlHintTooltip.js";
import { toast } from "@/components/ui/toast.js";
import { useTabStore } from "@/store/TabStoreProvider.js";
import { navigateToSettingsSection } from "@/lib/settingsDeepLink.js";
import {
  getActiveCustomPrompt,
  useAgentPromptStore,
} from "@/store/agentPromptStore.js";

export interface AgentPromptSwitcherProps {
  /** True once a conversation has started; locks switching until a new chat is opened. */
  locked?: boolean;
}

function AgentPromptSwitcherImpl({ locked = false }: AgentPromptSwitcherProps) {
  const { intl } = useZCodeIntl();
  const services = useServices();
  const settingService = services.settingService;
  const openSettingsTab = useTabStore((state) => state.openSettingsTab);

  const hydrated = useAgentPromptStore((state) => state.hydrated);
  const preset = useAgentPromptStore((state) => state.preset);
  const activeCustomId = useAgentPromptStore((state) => state.activeCustomId);
  const customPrompts = useAgentPromptStore((state) => state.customPrompts);
  const hydrate = useAgentPromptStore((state) => state.hydrate);
  const setPreset = useAgentPromptStore((state) => state.setPreset);

  useEffect(() => {
    if (!hydrated) {
      void hydrate(settingService);
    }
  }, [hydrated, hydrate, settingService]);

  const activeCustom = getActiveCustomPrompt({ customPrompts, activeCustomId });
  const isCustom = preset === "custom";

  const openPersonalizationSettings = useCallback(() => {
    navigateToSettingsSection(openSettingsTab, "agentBehavior");
  }, [openSettingsTab]);

  const handleSelectSystem = useCallback(() => {
    if (locked) return;
    void setPreset(settingService, "default");
  }, [locked, setPreset, settingService]);

  const handleSelectCustom = useCallback(() => {
    if (locked) return;
    void setPreset(settingService, "custom");
    if (!activeCustom) {
      toast(intl.formatMessage({ id: "chat.promptSwitch.noCustomPromptToast" }));
    }
  }, [activeCustom, intl, locked, setPreset, settingService]);

  const systemLabel = intl.formatMessage({ id: "chat.promptSwitch.system" });
  const customLabel = intl.formatMessage({ id: "chat.promptSwitch.custom" });
  const systemHint = intl.formatMessage({ id: "chat.promptSwitch.systemHint" });
  const customHint = activeCustom
    ? intl.formatMessage({ id: "chat.promptSwitch.customHint" }, { name: activeCustom.name })
    : intl.formatMessage({ id: "chat.promptSwitch.configureInSettings" });
  const lockedTitle = intl.formatMessage({ id: "chat.promptSwitch.lockedTitle" });
  const lockedDescription = intl.formatMessage({ id: "chat.promptSwitch.lockedDescription" });

  const pillNode = (
    <div
      className="zcode-prompt-sw"
      data-mode={isCustom ? "cus" : "sys"}
      data-locked={locked ? "true" : "false"}
      role="group"
      aria-disabled={locked || undefined}
      aria-label={intl.formatMessage({ id: "chat.promptSwitch.groupLabel" })}
    >
      {locked ? (
        <>
          <button
            type="button"
            disabled
            className="zcode-prompt-sw-btn zcode-prompt-sw-sys"
            aria-pressed={!isCustom}
          >
            <span className="zcode-prompt-sw-lbl">{systemLabel}</span>
          </button>
          <button
            type="button"
            disabled
            className="zcode-prompt-sw-btn zcode-prompt-sw-cus"
            aria-pressed={isCustom}
          >
            <span className="zcode-prompt-sw-lbl">{customLabel}</span>
          </button>
        </>
      ) : (
        <>
          <ControlHintTooltip title={systemHint}>
            <button
              type="button"
              className="zcode-prompt-sw-btn zcode-prompt-sw-sys"
              aria-pressed={!isCustom}
              onClick={handleSelectSystem}
            >
              <span className="zcode-prompt-sw-lbl">{systemLabel}</span>
            </button>
          </ControlHintTooltip>

          <ControlHintTooltip title={customHint}>
            <button
              type="button"
              className="zcode-prompt-sw-btn zcode-prompt-sw-cus"
              aria-pressed={isCustom}
              onClick={handleSelectCustom}
            >
              <span className="zcode-prompt-sw-sparkles" aria-hidden="true">
                <i className="zsp zsp1" />
                <i className="zsp zsp2" />
                <i className="zsp zsp3" />
                <i className="zsp zsp4" />
                <i className="zsp zsp5" />
                <i className="zsp zsp6" />
                <i className="zsp zsp7" />
              </span>
              <span className="zcode-prompt-sw-lbl">{customLabel}</span>
            </button>
          </ControlHintTooltip>
        </>
      )}
    </div>
  );

  return (
    <div className="flex min-w-0 items-center gap-2">
      {!locked && isCustom ? (
        <button
          type="button"
          onClick={openPersonalizationSettings}
          title={customHint}
          className="max-w-[160px] truncate rounded-md px-1.5 py-0.5 text-xs text-foreground-subtle transition-colors hover:bg-muted/60 hover:text-foreground"
        >
          {activeCustom
            ? activeCustom.name
            : intl.formatMessage({ id: "chat.promptSwitch.configureInSettings" })}
        </button>
      ) : null}

      {locked ? (
        <ControlHintTooltip title={lockedTitle} description={lockedDescription}>
          <div className="inline-flex cursor-not-allowed items-center gap-1.5 select-none">
            <Lock className="size-3 shrink-0 text-foreground-subtle/70" aria-hidden="true" />
            {pillNode}
          </div>
        </ControlHintTooltip>
      ) : (
        pillNode
      )}
    </div>
  );
}

export const AgentPromptSwitcher = memo(AgentPromptSwitcherImpl);
