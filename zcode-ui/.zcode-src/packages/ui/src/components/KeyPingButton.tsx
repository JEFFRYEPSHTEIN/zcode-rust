import { type MouseEvent } from "react";
import type { ProviderApiType } from "@zcode/provider";
import type { ModelConnectivityResult } from "@zcode/shared";
import { ControlHintTooltip } from "@/ControlHintTooltip.js";
import { cn } from "@/components/lib/utils.js";
import { useOptionalServices } from "@/hooks/useServices.js";
import {
  modelHealthActions,
  useModelHealthHydration,
  useProviderKeysHealth,
  type BoltState,
  type KeySlotProbeResult,
} from "@/store/modelHealthStore.js";

export function KeyPingIcon({
  bolt,
  className,
}: {
  bolt: BoltState;
  className?: string;
}) {
  const boltClass =
    bolt === "checking"
      ? "text-amber-400 animate-pulse"
      : bolt === "fast"
        ? "text-emerald-400 drop-shadow-[0_0_4px_rgba(52,211,153,0.75)]"
        : bolt === "normal"
          ? "text-amber-400"
          : bolt === "cooldown"
            ? "text-orange-400"
            : bolt === "dead"
              ? "text-rose-400"
              : "text-current";

  const boltFilled = bolt !== "unchecked";

  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      aria-hidden="true"
      className={className}
    >
      <circle
        cx="7.4"
        cy="16.4"
        r="4.1"
        stroke="currentColor"
        strokeWidth="1.9"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M10.35 13.45 L20.4 3.4 M18.2 5.6 L20.7 8.1 M15.3 8.5 L17.6 10.8"
        stroke="currentColor"
        strokeWidth="1.9"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M17.3 12.1 L14.1 17.1 H16.9 L15.7 21.8 L20.3 16.0 H17.2 L17.3 12.1 Z"
        className={boltClass}
        stroke="currentColor"
        fill={boltFilled ? "currentColor" : "none"}
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      {bolt === "dead" ? (
        <path
          d="M13.6 20.8 L20.8 13.2"
          className="text-rose-400"
          stroke="currentColor"
          strokeWidth="1.7"
          strokeLinecap="round"
        />
      ) : null}
    </svg>
  );
}

function formatSlotLine(slot: KeySlotProbeResult, index: number): string {
  const prefix = `#${index + 1} ${slot.keyMask || "***"}`;
  if (slot.ttftMs != null && !slot.error) {
    return `${prefix}: ${slot.ttftMs} мс`;
  }
  if (slot.bolt === "cooldown") {
    return `${prefix}: 429${slot.retryAfterSecs ? ` (${slot.retryAfterSecs}с)` : ""}`;
  }
  const code = slot.statusCode ? `HTTP ${slot.statusCode}` : "ошибка";
  return `${prefix}: ${code}${slot.error ? ` — ${slot.error.slice(0, 64)}` : ""}`;
}

export function KeyPingButton({
  providerId,
  baseUrl,
  apiKeyValue,
  apiFormat,
}: {
  providerId: string;
  baseUrl?: string;
  apiKeyValue: string;
  apiFormat?: ProviderApiType;
}) {
  const services = useOptionalServices();
  const providerSettingsService = services?.providerSettingsService as
    | {
        testModelConnectivity: (params: {
          workspacePath: string;
          providerId: string;
          modelId: string;
          baseUrl?: string;
          apiKey?: string;
          apiType?: string;
        }) => Promise<ModelConnectivityResult>;
        getModelHealthSnapshot?: () => Promise<Record<string, never>>;
      }
    | undefined;

  useModelHealthHydration(providerSettingsService);
  const health = useProviderKeysHealth(providerId);
  const bolt = health.bolt;
  const isChecking = bolt === "checking";

  const handleClick = (event: MouseEvent<HTMLButtonElement>) => {
    event.preventDefault();
    event.stopPropagation();
    if (isChecking || !providerSettingsService) return;
    if (!baseUrl?.trim()) {
      modelHealthActions.recordError(
        providerId,
        "",
        "Укажите Base URL для проверки пинга ключей к сайту",
      );
      return;
    }
    void modelHealthActions.probeProviderKeys(providerSettingsService, {
      providerId,
      baseUrl: baseUrl.trim(),
      apiKey: apiKeyValue,
      apiType: apiFormat,
    });
  };

  const buttonTone =
    bolt === "fast"
      ? "border-emerald-500/30 bg-emerald-500/10 text-emerald-300 hover:bg-emerald-500/15"
      : bolt === "normal"
        ? "border-amber-500/30 bg-amber-500/10 text-amber-300 hover:bg-amber-500/15"
        : bolt === "cooldown"
          ? "border-orange-500/35 bg-orange-500/10 text-orange-300 hover:bg-orange-500/15"
          : bolt === "dead"
            ? "border-rose-500/35 bg-rose-500/10 text-rose-300 hover:bg-rose-500/15"
            : bolt === "checking"
              ? "border-amber-500/30 bg-amber-500/10 text-amber-300"
              : "border-border bg-surface text-foreground-subtle hover:bg-hover hover:text-foreground";

  const tooltipTitle =
    bolt === "checking"
      ? "Проверка пинга ключей к сайту..."
      : bolt === "fast" || bolt === "normal"
        ? `Пинг сайта: ${health.ttftMs ?? 0} мс${
            health.totalKeysCount && health.totalKeysCount > 1
              ? ` · ${health.activeKeysCount ?? 0}/${health.totalKeysCount} ключей`
              : ""
          }`
        : bolt === "cooldown"
          ? `Rate Limit (429)${health.retryAfterSecs ? ` · повтор через ${health.retryAfterSecs}с` : ""}`
          : bolt === "dead"
            ? "Ошибка подключения ключей"
            : "Пинг ключей к сайту";

  const detailLines: string[] = [];
  if (health.keyResults && health.keyResults.length > 0) {
    for (const [idx, slot] of health.keyResults.slice(0, 5).entries()) {
      detailLines.push(formatSlotLine(slot, idx));
    }
  } else if (health.error) {
    detailLines.push(health.error);
  } else {
    detailLines.push("Нажмите, чтобы проверить отклик сайта по всем ключам");
  }

  const compactMetric =
    bolt === "fast" || bolt === "normal"
      ? `${health.ttftMs ?? 0}ms${
          health.totalKeysCount && health.totalKeysCount > 1
            ? ` · ${health.activeKeysCount ?? 0}/${health.totalKeysCount}`
            : ""
        }`
      : bolt === "cooldown"
        ? "429"
        : bolt === "dead"
          ? health.statusCode
            ? `${health.statusCode}`
            : "err"
          : null;

  return (
    <ControlHintTooltip
      title={tooltipTitle}
      description={detailLines.join("\n")}
      side="top"
    >
      <button
        type="button"
        data-testid="provider-key-pool-ping-button"
        data-bolt-state={bolt}
        aria-label="Проверить пинг ключей к сайту"
        disabled={isChecking}
        onClick={handleClick}
        className={cn(
          "inline-flex h-[22px] items-center gap-1 rounded-md border px-1.5 text-[11px] font-medium tabular-nums transition-colors cursor-pointer disabled:cursor-wait",
          buttonTone,
        )}
      >
        <KeyPingIcon bolt={bolt} className="size-3.5 shrink-0" />
        {compactMetric ? <span>{compactMetric}</span> : null}
      </button>
    </ControlHintTooltip>
  );
}
