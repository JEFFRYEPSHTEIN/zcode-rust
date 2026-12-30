import { useCallback, useEffect, useMemo, useState } from "react";
import { Pause, Play, RefreshCw } from "lucide-react";
import { cn } from "@/components/lib/utils.js";

interface AgentLogEntry {
  ts?: number;
  kind?: string;
  run_id?: number;
  task_id?: number;
  provider?: string;
  model?: string;
  mode?: string;
  status?: string;
  detail?: string | null;
  tool?: string;
  ok?: boolean;
  preview?: string;
  input_tokens?: number;
  output_tokens?: number;
  total_tokens?: number;
  from_provider?: string;
  to_provider?: string;
  reason?: string;
  event?: Record<string, unknown>;
}

interface AgentLogResponse {
  ok?: boolean;
  path?: string;
  count?: number;
  entries?: AgentLogEntry[];
}

interface GroupedRun {
  runId: number;
  taskId: number;
  title: string;
  model: string;
  status: "running" | "done" | "error" | "stopped";
  startedTs: number;
  lastTs: number;
  totalTokens: number;
  latestAction: string;
  steps: { id: string; verb: string; detail: string; ok?: boolean; timeSec: number }[];
}

function formatStepVerb(entry: AgentLogEntry): { verb: string; detail: string; ok?: boolean } {
  switch (entry.kind) {
    case "run_start":
      return {
        verb: "Старт",
        detail: `${entry.provider ?? "provider"} / ${entry.model ?? "model"} (${entry.mode ?? "Auto"})`,
      };
    case "tool_start":
      return { verb: "Вызов", detail: entry.tool ?? "tool" };
    case "tool_result":
      return {
        verb: entry.ok === false ? "Ошибка" : "Готово",
        detail: `${entry.tool ?? "tool"}${entry.preview ? ` — ${entry.preview}` : ""}`,
        ok: entry.ok,
      };
    case "usage":
      return {
        verb: "Токены",
        detail: `${entry.input_tokens ?? 0} in / ${entry.output_tokens ?? 0} out`,
      };
    case "provider_failover":
      return {
        verb: "Failover",
        detail: `${entry.from_provider ?? "?"} → ${entry.to_provider ?? "?"} (${entry.reason ?? ""})`,
        ok: false,
      };
    case "subagent": {
      const ev = entry.event ?? {};
      const role = typeof ev.role === "string" ? ev.role : typeof ev.profile === "string" ? ev.profile : "subagent";
      const st = typeof ev.status === "string" ? ev.status : typeof ev.type === "string" ? ev.type : "event";
      return { verb: "Субагент", detail: `${role} · ${st}` };
    }
    case "run_status":
      return {
        verb: "Статус",
        detail: `${entry.status ?? "unknown"}${entry.detail ? ` — ${entry.detail}` : ""}`,
        ok: entry.status !== "failed",
      };
    default:
      return { verb: entry.kind ?? "event", detail: entry.detail ?? entry.preview ?? "" };
  }
}

function groupEntriesByRun(entries: AgentLogEntry[]): GroupedRun[] {
  const map = new Map<number, GroupedRun>();

  for (let i = 0; i < entries.length; i += 1) {
    const e = entries[i];
    const runId = typeof e.run_id === "number" ? e.run_id : 0;
    const taskId = typeof e.task_id === "number" ? e.task_id : 0;
    const ts = typeof e.ts === "number" ? e.ts : Date.now();
    let group = map.get(runId);
    if (!group) {
      group = {
        runId,
        taskId,
        title: runId > 0 ? `Запуск #${runId}` : "Фоновая активность",
        model: "",
        status: "running",
        startedTs: ts,
        lastTs: ts,
        totalTokens: 0,
        latestAction: "Инициализация",
        steps: [],
      };
      map.set(runId, group);
    }

    if (ts < group.startedTs) group.startedTs = ts;
    if (ts > group.lastTs) group.lastTs = ts;

    if (e.kind === "run_start" && e.model) {
      group.model = e.model;
      group.title = `${e.model} · #${runId}`;
    }
    if (e.kind === "usage" && typeof e.total_tokens === "number") {
      group.totalTokens += e.total_tokens;
    }
    if (e.kind === "run_status") {
      const st = (e.status ?? "").toLowerCase();
      if (st === "completed" || st === "done" || st === "idle") group.status = "done";
      else if (st === "failed" || st === "error") group.status = "error";
      else if (st === "cancelled" || st === "stopped" || st === "paused") group.status = "stopped";
      else if (st === "running") group.status = "running";
    }

    const formatted = formatStepVerb(e);
    const timeSec = Math.max(0, Math.round((ts - group.startedTs) / 1000));
    group.latestAction = formatted.detail ? `${formatted.verb} ${formatted.detail}` : formatted.verb;
    group.steps.push({
      id: `${runId}-${i}`,
      verb: formatted.verb,
      detail: formatted.detail,
      ok: formatted.ok,
      timeSec,
    });
  }

  return Array.from(map.values()).sort((a, b) => b.lastTs - a.lastTs);
}

export function AgentActivityLogsCard() {
  const [entries, setEntries] = useState<AgentLogEntry[]>([]);
  const [logPath, setLogPath] = useState<string>("");
  const [loading, setLoading] = useState<boolean>(false);
  const [live, setLive] = useState<boolean>(true);
  const [onlyErrors, setOnlyErrors] = useState<boolean>(false);
  const [expanded, setExpanded] = useState<Record<number, boolean>>({});

  const fetchLogs = useCallback(async () => {
    try {
      setLoading(true);
      const res = await fetch("/api/agent/logs?tail=160");
      if (!res.ok) return;
      const data = (await res.json()) as AgentLogResponse;
      if (Array.isArray(data.entries)) {
        setEntries(data.entries);
      }
      if (typeof data.path === "string") {
        setLogPath(data.path);
      }
    } catch {
      // Ignore transient network errors when host restarts
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void fetchLogs();
    if (!live) return;
    const timer = window.setInterval(() => {
      void fetchLogs();
    }, 3000);
    return () => window.clearInterval(timer);
  }, [fetchLogs, live]);

  const runs = useMemo(() => {
    const grouped = groupEntriesByRun(entries);
    if (!onlyErrors) return grouped;
    return grouped.filter(
      (r) => r.status === "error" || r.steps.some((s) => s.ok === false),
    );
  }, [entries, onlyErrors]);

  const runningCount = useMemo(
    () => runs.filter((r) => r.status === "running").length,
    [runs],
  );

  const toggleRun = (runId: number) => {
    setExpanded((prev) => ({ ...prev, [runId]: !prev[runId] }));
  };

  return (
    <section
      aria-label="Логи и активность агентов"
      className="mb-6 rounded-xl border border-border bg-surface/60 px-4 py-3 font-sans"
    >
      <div className="flex flex-wrap items-center gap-3">
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <span
            className={cn(
              "inline-block size-1.5 shrink-0 rounded-full",
              runningCount > 0
                ? "bg-emerald-400 animate-pulse"
                : "bg-foreground-subtle/50",
            )}
          />
          <h3 className="truncate text-sm font-medium text-foreground">
            Активность и логи агентов
          </h3>
          <span className="text-xs tabular-nums text-foreground-subtle">
            · {runningCount > 0 ? `Работают ${runningCount}` : `Запусков: ${runs.length}`}
          </span>
        </div>

        <div className="flex items-center gap-1.5 text-xs">
          <button
            type="button"
            onClick={() => setOnlyErrors((v) => !v)}
            className={cn(
              "rounded-md border px-2 py-1 transition-colors",
              onlyErrors
                ? "border-amber-500/40 bg-amber-500/15 text-amber-400"
                : "border-border text-foreground-subtle hover:bg-muted/50 hover:text-foreground",
            )}
          >
            Только ошибки
          </button>
          <button
            type="button"
            onClick={() => setLive((v) => !v)}
            title={live ? "Пауза автообновления" : "Включить автообновление"}
            className="inline-flex items-center gap-1 rounded-md border border-border px-2 py-1 text-foreground-subtle transition-colors hover:bg-muted/50 hover:text-foreground"
          >
            {live ? <Pause className="size-3" /> : <Play className="size-3" />}
            <span>{live ? "Live" : "Пауза"}</span>
          </button>
          <button
            type="button"
            onClick={() => void fetchLogs()}
            title="Обновить логи"
            className="inline-flex items-center rounded-md border border-border p-1 text-foreground-subtle transition-colors hover:bg-muted/50 hover:text-foreground"
          >
            <RefreshCw className={cn("size-3.5", loading && "animate-spin")} />
          </button>
        </div>
      </div>

      {runs.length === 0 ? (
        <div className="mt-3 py-3 text-xs text-foreground-subtle">
          Логов пока нет. Отправь запрос агенту — шаги, вызовы инструментов, токены и субагенты появятся здесь в реальном времени.
        </div>
      ) : (
        <div className="mt-2 divide-y divide-border/50">
          {runs.slice(0, 12).map((run) => {
            const isOpen = Boolean(expanded[run.runId]);
            const durationSec = Math.max(0, Math.round((run.lastTs - run.startedTs) / 1000));
            return (
              <div key={run.runId}>
                <button
                  type="button"
                  aria-expanded={isOpen}
                  onClick={() => toggleRun(run.runId)}
                  className="flex min-h-[40px] w-full items-center gap-3 py-1.5 text-left transition-colors hover:text-foreground"
                >
                  <span
                    className={cn(
                      "inline-block size-1.5 shrink-0 rounded-full",
                      run.status === "running" && "bg-emerald-400 animate-pulse",
                      run.status === "done" && "bg-foreground-subtle/60",
                      run.status === "error" && "bg-red-400",
                      run.status === "stopped" && "border border-foreground-subtle bg-transparent",
                    )}
                  />
                  <span className="shrink-0 text-[13px] font-medium text-foreground">
                    {run.title}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-xs text-foreground-subtle">
                    {run.status === "done"
                      ? "Готово"
                      : run.status === "stopped"
                        ? "Остановлен"
                        : run.latestAction}
                  </span>
                  {run.totalTokens > 0 ? (
                    <span className="hidden shrink-0 text-[11px] tabular-nums text-foreground-subtle/80 sm:inline">
                      {run.totalTokens.toLocaleString()} tok
                    </span>
                  ) : null}
                  <span className="shrink-0 text-xs tabular-nums text-foreground-subtle">
                    {durationSec} с
                  </span>
                </button>

                {isOpen ? (
                  <ol className="mb-2.5 flex list-none flex-col gap-1.5 pl-5 text-xs text-foreground-subtle">
                    {run.steps.map((step) => (
                      <li
                        key={step.id}
                        className={cn(
                          "flex items-baseline gap-2",
                          step.ok === false && "text-red-400",
                        )}
                      >
                        <span className="w-9 shrink-0 tabular-nums text-foreground-subtle/70">
                          +{step.timeSec}с
                        </span>
                        <span className="shrink-0 font-medium text-foreground/85">
                          {step.verb}
                        </span>
                        <span className="min-w-0 flex-1 break-words">{step.detail}</span>
                      </li>
                    ))}
                  </ol>
                ) : null}
              </div>
            );
          })}
        </div>
      )}

      {logPath ? (
        <div className="mt-2 truncate border-t border-border/40 pt-2 text-[11px] text-foreground-subtle/75">
          Файл: {logPath}
        </div>
      ) : null}
    </section>
  );
}
