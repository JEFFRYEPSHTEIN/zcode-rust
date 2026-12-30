import { useCallback, useEffect, useRef, useState } from "react";

import { create } from "zustand";

type Sample = { tokens: number; estimated: boolean };
export const useContextSamples = create<Record<string, Sample | undefined>>(() => ({}));

export interface AgentSessionState {
  runId: number;
  revision: number;
  status: "paused" | "running" | "queued" | "completed" | "failed" | "cancelled" | "idle";
  pause?: "budget" | "limit" | "loop" | "stderr" | "exhausted" | "recovered" | "unknown" | "checkpoint";
  step: number;
  spent?: number;
  contextTokens?: number;
  estimated: boolean;
  pendingPlan?: boolean;
  phases: Array<{ title: string; done: boolean; summary?: string }>;
  checkpoints: Array<{ step: number; paths: string[]; partial: boolean }>;
  error?: string;
}

export type AgentAction =
  | "extend"
  | "hint"
  | "cancel"
  | "retry"
  | "reconcile"
  | "approvePlan"
  | "rollbackStep";

const endpoint = "/api/agent-session";
export function useAgentSession(taskId: string, running: boolean, focused: boolean) {
  const [state, setState] = useState<AgentSessionState | null>(null);
  useEffect(() => {
    const tokens = state?.contextTokens;
    const sample = tokens != null && Number.isFinite(tokens) && tokens >= 0
      ? { tokens, estimated: !!state?.estimated } : undefined;
    useContextSamples.setState({ [taskId]: sample });
    return () => {
      useContextSamples.setState((samples) => {
        if (samples[taskId] !== sample) return samples;
        const next = { ...samples };
        delete next[taskId];
        return next;
      }, true);
    };
  }, [taskId, state?.contextTokens, state?.estimated]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [offline, setOffline] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const writing = useRef(false);
  const serial = useRef(0);

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout>;
    let controller: AbortController | undefined;
    let disposed = false;
    let failures = 0;
    const poll = async () => {
      clearTimeout(timer);
      controller?.abort();
      const request = ++serial.current;
      if (disposed || document.hidden || !focused || writing.current) return;
      controller = new AbortController();
      let delay = 4000;
      try {
        const response = await fetch(endpoint + "?taskId=" + encodeURIComponent(taskId), {
          signal: AbortSignal.any([controller.signal, AbortSignal.timeout(10000)]),
          cache: "no-store",
        });
        if (!response.ok) throw new Error("Unavailable");
        const next: AgentSessionState = await response.json();
        if (disposed || request !== serial.current) return;
        failures = 0;
        setOffline(false);
        setState((previous) =>
          previous?.runId === next.runId &&
          previous.revision === next.revision &&
          previous.status === next.status &&
          previous.pendingPlan === next.pendingPlan &&
          previous.contextTokens === next.contextTokens &&
          previous.estimated === next.estimated &&
          previous.step === next.step
            ? previous
            : next,
        );
        delay =
          next.status === "running" || running
            ? 1000
            : next.status === "paused" || next.status === "queued"
              ? 1800
              : 8000;
      } catch {
        if (disposed || request !== serial.current) return;
        failures++;
        if (failures >= 2) setOffline(true);
        delay = Math.min(30000, 2000 * 2 ** failures);
      }
      if (!disposed && request === serial.current) timer = setTimeout(poll, delay);
    };
    void poll();
    document.addEventListener("visibilitychange", poll);
    return () => {
      disposed = true;
      controller?.abort();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", poll);
    };
  }, [taskId, running, focused, refresh]);

  // A mutation always targets the exact snapshot the user reviewed. Never retry a write on timeout.
  const submit = useCallback(
    async (
      action: AgentAction,
      payload: { hint?: string; phases?: string[]; step?: number } = {},
    ) => {
      if (!state || writing.current || offline) return false;
      writing.current = true;
      ++serial.current;
      setBusy(true);
      setError(null);
      try {
        const response = await fetch(endpoint, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          signal: AbortSignal.timeout(30000),
          body: JSON.stringify({
            taskId,
            runId: state.runId,
            revision: state.revision,
            action,
            ...payload,
          }),
        });
        const next = await response.json();
        if (!response.ok || next.error) {
          setError(typeof next.error === "string" ? next.error : "stale_revision");
          return false;
        }
        setState(next);
        return true;
      } catch {
        setError("unconfirmed");
        return false;
      } finally {
        writing.current = false;
        setBusy(false);
        setRefresh((n) => n + 1);
      }
    },
    [offline, state, taskId],
  );

  return { state, busy, offline, error, submit };
}
