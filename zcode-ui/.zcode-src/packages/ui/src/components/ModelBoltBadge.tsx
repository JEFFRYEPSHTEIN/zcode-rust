import type { MouseEvent } from "react";
import { cn } from "@/components/lib/utils.js";
import { ControlHintTooltip } from "@/ControlHintTooltip.js";
import type { BoltState, KeySlotProbeResult } from "@/store/modelHealthStore.js";

export interface ModelBoltBadgeProps {
  bolt: BoltState;
  ttftMs?: number | null;
  retryAfterSecs?: number | null;
  activeKeysCount?: number;
  totalKeysCount?: number;
  keyResults?: KeySlotProbeResult[];
  error?: string | null;
  disabled?: boolean;
  compact?: boolean;
  onProbeClick?: (e: MouseEvent<HTMLButtonElement>) => void;
  className?: string;
}

const BOLT_STYLES: Record<BoltState, { icon: string; badge: string; label: string }> = {
  unchecked: {
    icon: "text-foreground/45 fill-transparent stroke-current",
    badge:
      "border-foreground/[0.08] bg-foreground/[0.03] text-foreground/55 hover:border-foreground/20 hover:text-foreground/85",
    label: "Не проверено — нажмите для TTFT-теста",
  },
  checking: {
    icon: "text-amber-400 fill-amber-400/35 stroke-amber-400 animate-pulse",
    badge: "border-amber-400/35 bg-amber-500/10 text-amber-300",
    label: "Замер реального TTFT...",
  },
  fast: {
    icon: "text-emerald-400 fill-emerald-400 stroke-emerald-400 drop-shadow-[0_0_5px_rgba(52,211,153,0.65)]",
    badge:
      "border-emerald-500/30 bg-emerald-500/10 text-emerald-300 hover:bg-emerald-500/15",
    label: "Быстрый отклик (< 400 мс)",
  },
  normal: {
    icon: "text-yellow-400 fill-yellow-400 stroke-yellow-400 drop-shadow-[0_0_4px_rgba(250,204,21,0.45)]",
    badge:
      "border-yellow-500/30 bg-yellow-500/10 text-yellow-300 hover:bg-yellow-500/15",
    label: "Нормальный отклик (400–1000 мс)",
  },
  cooldown: {
    icon: "text-orange-400 fill-orange-400/70 stroke-orange-400 animate-pulse",
    badge: "border-orange-500/30 bg-orange-500/10 text-orange-300",
    label: "Cooldown (429 Rate Limit или > 1000 мс)",
  },
  dead: {
    icon: "text-rose-500 fill-rose-500/20 stroke-rose-500",
    badge: "border-rose-500/30 bg-rose-500/10 text-rose-300 hover:bg-rose-500/15",
    label: "Модель или ключ недоступны",
  },
};

export function ModelBoltBadge({
  bolt,
  ttftMs,
  retryAfterSecs,
  activeKeysCount,
  totalKeysCount,
  keyResults,
  error,
  disabled = false,
  compact = false,
  onProbeClick,
  className,
}: ModelBoltBadgeProps) {
  const style = BOLT_STYLES[bolt];
  const detailLines: string[] = [];
  if (ttftMs != null) {
    detailLines.push(`Первый токен (TTFT): ${ttftMs} мс`);
  }
  if (retryAfterSecs != null && bolt === "cooldown") {
    detailLines.push(`Cooldown: ${retryAfterSecs} с`);
  }
  if (totalKeysCount != null && totalKeysCount > 1) {
    detailLines.push(`Живых ключей в пуле: ${activeKeysCount ?? 0} из ${totalKeysCount}`);
  }
  if (keyResults && keyResults.length > 1) {
    for (const slot of keyResults.slice(0, 4)) {
      const statusStr =
        slot.ttftMs != null
          ? `${slot.ttftMs} мс`
          : slot.retryAfterSecs != null
            ? `429 (${slot.retryAfterSecs}с)`
            : slot.error || `HTTP ${slot.statusCode}`;
      detailLines.push(`${slot.label} (${slot.keyMask || "***"}): ${statusStr}`);
    }
  } else if (error) {
    detailLines.push(error);
  }

  return (
    <ControlHintTooltip
      title={style.label}
      description={detailLines.length > 0 ? detailLines.join("\n") : undefined}
      side="top"
    >
      <button
        type="button"
        data-testid="model-bolt-badge"
        data-bolt-state={bolt}
        disabled={disabled}
        onPointerDown={(e) => {
          e.stopPropagation();
        }}
        onMouseDown={(e) => {
          e.preventDefault();
          e.stopPropagation();
        }}
        onClick={(e) => {
          e.preventDefault();
          e.stopPropagation();
          if (!disabled) {
            onProbeClick?.(e);
          }
        }}
        aria-label={style.label}
        className={cn(
          "inline-flex shrink-0 items-center rounded-md border font-sans font-medium transition-all select-none",
          compact
            ? "h-5 gap-1 px-1.5 text-[10px]"
            : "h-6 gap-1.5 px-2 text-[11px]",
          disabled ? "cursor-not-allowed opacity-45" : "cursor-pointer",
          style.badge,
          className,
        )}
      >
        <svg
          viewBox="0 0 24 24"
          aria-hidden="true"
          className={cn(
            "shrink-0 transition-transform active:scale-90",
            compact ? "size-3" : "size-3.5",
            style.icon,
          )}
          strokeWidth={2}
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <path d="M13 2L3 14h9l-1 8 10-12h-9l1-8z" />
          {bolt === "dead" ? (
            <path d="M4 4l16 16" className="stroke-rose-500" strokeWidth={2.2} />
          ) : null}
        </svg>
        {ttftMs != null ? (
          <span className="tabular-nums">{ttftMs} ms</span>
        ) : null}
        {totalKeysCount != null && totalKeysCount > 1 ? (
          <span className="text-[10px] opacity-75 tabular-nums">
            [{activeKeysCount ?? totalKeysCount}/{totalKeysCount}]
          </span>
        ) : null}
      </button>
    </ControlHintTooltip>
  );
}
