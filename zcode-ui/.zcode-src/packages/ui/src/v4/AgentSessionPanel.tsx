import { useState } from "react";
import { CirclePause, ListChecks, RotateCcw, X } from "lucide-react";
import { Button } from "@/components/ui/button.js";
import { useZCodeIntl } from "@/i18n/IntlProvider.js";
import { useAgentSession, type AgentAction, type AgentSessionState } from "./useAgentSession.js";

interface Props {
  taskId: string;
  running: boolean;
  focused: boolean;
}

const inputStyle =
  "w-full rounded-lg border border-border bg-input px-3 py-2 text-ui-base text-foreground focus-visible:outline-2 focus-visible:outline-input-border-focused";
const cardStyle =
  "flex min-w-0 flex-col gap-2 rounded-xl border border-border bg-surface px-3 py-2 text-ui-base shadow-sm";

export function AgentSessionPanel(props: Props) {
  const session = useAgentSession(props.taskId, props.running, props.focused);
  return session.state ? (
    <Controls key={session.state.runId} session={session} state={session.state} />
  ) : null;
}

function Controls({
  session,
  state,
}: {
  session: ReturnType<typeof useAgentSession>;
  state: AgentSessionState;
}) {
  const { locale } = useZCodeIntl();
  const t = (ru: string, en: string) => (locale === "ru-RU" ? ru : en);
  const [panel, setPanel] = useState<"plan" | "restore" | "hint" | null>(null);
  const [hint, setHint] = useState("");
  const [plan, setPlan] = useState("");
  const [restore, setRestore] = useState<{ step: number; revision: number } | null>(null);
  const { busy, offline, error, submit } = session;
  const disabled = busy || offline;
  const paused = state.status === "paused";
  const active = state.status === "running" || state.status === "queued" || paused;
  const loop = state.pause === "loop" || state.pause === "stderr";
  const canExtend = loop || state.pause === "limit";
  const uncertain = state.pause === "unknown";
  const phases = state.phases ?? [];
  const items = state.checkpoints ?? [];
  const canRestore = !active && items.length > 0;
  const checkpoint = items.find(
    (c) => c.step === restore?.step && state.revision === restore.revision,
  );
  const selected = checkpoint ? items.filter((c) => c.step >= checkpoint.step) : [];
  const paths = Array.from(new Set(selected.flatMap((c) => c.paths)));
  const next = phases.findIndex((p) => !p.done);
  const phaseLabel =
    phases.length > 0 ? " " + (next < 0 ? phases.length : next + 1) + "/" + phases.length : "";
  const canPlan =
    !state.pendingPlan && (!active || (state.status === "running" && phases.length === 0));
  const titles = plan
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  const invalidPlan = titles.length > 32 || titles.some((title) => Array.from(title).length > 240);
  const title = loop
    ? t("Похоже, агент зациклился", "The agent may be in a loop")
    : state.pause === "limit"
      ? t("Запуск приостановлен", "Run paused")
      : state.pause === "budget"
        ? t("Достигнут порог токенов", "Token threshold reached")
      : state.pause === "exhausted"
        ? t("Доступные ключи исчерпаны", "No available provider keys")
        : state.pause === "checkpoint"
          ? t("Не удалось сохранить снимок", "Could not save a checkpoint")
          : uncertain
            ? t("Проверьте результат последней команды", "Check the last command’s result")
            : t("Запуск приостановлен", "Run paused");
  const detail =
    state.pause === "budget"
      ? t("Расход за запуск с учётом оценок", "Run usage including estimates") + " · " + (state.spent ?? 0).toLocaleString(locale) + ". " + t("Продолжить ещё на один бюджет?", "Allow another budget interval?")
      :
    state.pause === "loop"
      ? t(
          "Третий одинаковый вызов остановлен до выполнения.",
          "The third identical call was stopped before execution.",
        )
      : state.pause === "stderr"
        ? t(
            "Три команды подряд вернули одинаковую ошибку.",
            "Three commands returned the same error.",
          )
        : uncertain
          ? t(
              "Результат не подтверждён. Продолжение пропустит эту команду.",
              "The result is unknown. Continuing skips this command.",
            )
          : null;
  const act = async (action: AgentAction) => {
    const payload =
      action === "approvePlan"
        ? { phases: titles }
        : action === "rollbackStep"
          ? { step: checkpoint?.step }
          : action === "hint" || action === "reconcile"
            ? { hint: hint.trim() }
            : {};
    if (await submit(action, payload)) {
      setPanel(null);
      setHint("");
      setPlan("");
      setRestore(null);
    }
  };
  return (
    <section
      data-agent-session={state.status}
      className="pointer-events-auto mb-1 flex min-w-0 max-h-[45dvh] flex-col gap-1 overflow-y-auto text-foreground"
    >
      {paused && (
        <div className={cardStyle} data-agent-pause={state.pause}>
          <div role="status" className="flex items-center gap-2 font-medium">
            <CirclePause aria-hidden className="size-4 shrink-0 text-foreground-subtle" />
            {title}
          </div>
          {detail && <p className="text-ui-caption text-foreground-subtle">{detail}</p>}
          {(uncertain || (canExtend && panel === "hint")) && (
            <textarea
              className={inputStyle}
              value={hint}
              rows={2}
              maxLength={4000}
              disabled={disabled}
              aria-label={t("Подсказка агенту", "Agent guidance")}
              placeholder={
                uncertain
                  ? t("Что удалось проверить?", "What did you verify?")
                  : t("Как продолжить задачу?", "How should the agent continue?")
              }
              onChange={(event) => setHint(event.target.value)}
            />
          )}
          <div className="flex flex-wrap gap-1.5">
            {canExtend ? (
              <>
                <Button
                  type="button"
                  disabled={disabled || (panel === "hint" && !hint.trim())}
                  onClick={() => (panel === "hint" ? void act("hint") : setPanel("hint"))}
                >
                  {panel === "hint"
                    ? t("Отправить подсказку", "Send guidance")
                    : t("Подсказать решение", "Give guidance")}
                </Button>
                <Button
                  type="button"
                  variant="outline"
                  disabled={disabled}
                  onClick={() => void act("extend")}
                >
                  {t("Продолжить", "Continue")}
                </Button>
              </>
            ) : (
              <Button
                type="button"
                disabled={disabled}
                onClick={() => void act(uncertain ? "reconcile" : "retry")}
              >
                {uncertain
                  ? t("Проверено, пропустить", "Verified, skip")
                  : state.pause === "recovered" || state.pause === "budget"
                    ? t("Продолжить", "Resume")
                    : t("Повторить", "Retry")}
              </Button>
            )}
            <Button
              type="button"
              variant="ghost"
              disabled={disabled}
              onClick={() => void act("cancel")}
            >
              {t("Остановить", "Stop")}
            </Button>
          </div>
        </div>
      )}
      {panel === "plan" && (
        <div className={cardStyle}>
          <div className="flex items-center justify-between font-medium">
            {t("Этапы задачи", "Task phases")}
            <Button
              type="button"
              size="icon-sm"
              variant="ghost"
              aria-label={t("Закрыть", "Close")}
              onClick={() => setPanel(null)}
            >
              <X />
            </Button>
          </div>
          {phases.length > 0 && (
            <ol className="max-h-[20vh] overflow-y-auto">
              {phases.map((p, i) => (
                <li className="break-words py-0.5" key={i}>
                  <span className={p.done ? "text-foreground-subtle" : "font-medium"}>
                    {p.done ? "✓ " : String(i + 1) + ". "}
                    {p.title}
                  </span>
                  {p.summary && (
                    <p className="text-ui-caption text-foreground-subtle">{p.summary}</p>
                  )}
                </li>
              ))}
            </ol>
          )}
          {canPlan && (
            <>
              <textarea
                disabled={disabled}
                rows={3}
                className={inputStyle}
                value={plan}
                maxLength={4000}
                aria-label={t("Новый план", "New plan")}
                placeholder={t("По одному этапу на строку", "One phase per line")}
                onChange={(event) => setPlan(event.target.value)}
                aria-invalid={invalidPlan}
              />
              {invalidPlan && (
                <p role="alert" className="text-ui-caption text-destructive">
                  {t(
                    "До 32 этапов, по 240 символов в каждом",
                    "Use up to 32 phases, each up to 240 characters",
                  )}
                </p>
              )}
              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  disabled={disabled || titles.length === 0 || invalidPlan}
                  onClick={() => void act("approvePlan")}
                >
                  {t("Утвердить план", "Approve plan")}
                </Button>
                <span className="text-ui-caption text-foreground-subtle">
                  {active
                    ? t("Для текущего запуска", "For this run")
                    : t("Для следующего запуска", "For the next run")}
                </span>
              </div>
            </>
          )}
        </div>
      )}
      {panel === "restore" && canRestore && (
        <div className={cardStyle}>
          <label className="flex flex-wrap items-center gap-2 font-medium">
            {t("Откатить к началу шага", "Restore to start of step")}
            <select
              className="rounded-md border border-border bg-surface px-2 py-1"
              value={checkpoint?.step ?? ""}
              disabled={disabled}
              onChange={(event) =>
                setRestore({ step: Number(event.target.value), revision: state.revision })
              }
            >
              <option value="" disabled>
                {t("Выбрать шаг", "Select step")}
              </option>
              {items.map((c) => (
                <option key={c.step} value={c.step}>
                  {c.step}
                </option>
              ))}
            </select>
          </label>
          {checkpoint && (
            <>
              <ul className="max-h-[18vh] overflow-y-auto break-all text-ui-caption text-foreground-subtle">
                {paths.map((path) => (
                  <li key={path}>{path}</li>
                ))}
              </ul>
              {selected.some((c) => c.partial) && (
                <p role="alert" className="text-ui-caption font-medium">
                  {t(
                    "Частичный откат. Изменения внешних команд могут сохраниться. Восстановятся только перечисленные файлы.",
                    "Partial restore. External effects may remain. Only listed files will be restored.",
                  )}
                </p>
              )}
            </>
          )}
          <div className="flex flex-wrap gap-2">
            <Button
              type="button"
              variant="destructive"
              disabled={disabled || !checkpoint || !paths.length}
              onClick={() => void act("rollbackStep")}
            >
              {t("Откатить код", "Restore files")}
            </Button>
            <Button type="button" variant="ghost" onClick={() => setPanel(null)}>
              {t("Отмена", "Cancel")}
            </Button>
          </div>
        </div>
      )}
      {(error || offline) && (
        <p className="break-words text-ui-caption text-destructive" role="alert">
          {offline
            ? t("Связь с агентом потеряна", "Agent offline")
            : error === "stale_revision"
              ? t("Состояние изменилось. Проверьте шаг.", "Run changed. Check the step.")
              : error === "unconfirmed"
                ? t(
                    "Результат не подтверждён. Проверьте состояние.",
                    "Result unconfirmed. Check the run.",
                  )
                : error}
        </p>
      )}
      <div className="flex flex-wrap items-center gap-1">
        {(canPlan || phases.length > 0) && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            aria-expanded={panel === "plan"}
            onClick={() => setPanel(panel === "plan" ? null : "plan")}
          >
            <ListChecks />
            {state.pendingPlan ? t("План принят", "Plan ready") : t("Этапы", "Phases")}
            {phaseLabel}
          </Button>
        )}
        {canRestore && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            aria-expanded={panel === "restore"}
            onClick={() => {
              setRestore(null);
              setPanel(panel === "restore" ? null : "restore");
            }}
          >
            <RotateCcw />
            {t("Откатить", "Restore")}
          </Button>
        )}
      </div>
    </section>
  );
}
