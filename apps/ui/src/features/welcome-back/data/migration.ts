import { useCallback, useEffect, useRef, useState } from "react";
import type { ApiClient } from "@/api/client";
import type { JobView } from "@/api/generated/bindings";
import { terminalJobStates, watchJob } from "@/entities/job";

export const migrationStages = ["read", "write", "verify", "switch"] as const;
export type MigrationStage = (typeof migrationStages)[number];

const stageOfLabel: Record<string, number> = { decode: 0, stage: 0, write: 1, verify: 2, switch: 3 };

/** How many stages of the move are finished, from the import job's stage label. */
export function finishedStages(job: JobView | null): number {
  if (!job) return 0;
  if (job.state === "succeeded") return migrationStages.length;
  const label = job.progress.label_code;
  return label === null ? 0 : (stageOfLabel[label] ?? 0);
}

/** Completed stages are 100%; the active stage uses measured job units only. */
export function stageCompletion(job: JobView | null, index: number): number {
  const finished = finishedStages(job);
  if (index < finished) return 1;
  if (index !== finished || !job?.progress.total) return 0;
  return Math.max(0, Math.min(job.progress.current / job.progress.total, 1));
}

export interface MigrationState {
  phase: "idle" | "running" | "done" | "failed";
  job: JobView | null;
  error: unknown;
  /** What stopped the move, as the app logged it. */
  details: string | null;
}

const idle: MigrationState = { phase: "idle", job: null, error: null, details: null };

/** The failure the log holds for a move; the job itself only carries a code. */
async function failureDetails(api: ApiClient, jobId: string): Promise<string | null> {
  try {
    const { files } = await api.call("logsList");
    const name = files[0];
    if (!name) return null;
    const { lines } = await api.call("logQuery", {
      name,
      filter: { levels: ["warn", "error"], hidden_components: [], from: null, to: null, query: jobId, case_sensitive: false, whole_word: false, regex: false, only_matches: true, isolation: null },
      offset: 0,
      limit: 20,
    });
    const reasons = lines.flatMap((line) => /\berror=(.+)$/.exec(line.raw)?.[1] ?? []);
    return reasons.at(-1) ?? null;
  } catch {
    return null;
  }
}

export function useLegacyMigration(api: ApiClient, onDone: () => Promise<void>) {
  const [state, setState] = useState<MigrationState>(idle);
  const abort = useRef<AbortController | null>(null);
  const running = useRef(false);
  const done = useRef(onDone);
  useEffect(() => {
    done.current = onDone;
  });
  useEffect(() => () => abort.current?.abort(), []);

  const start = useCallback(async () => {
    if (running.current) return;
    running.current = true;
    abort.current?.abort();
    const controller = new AbortController();
    abort.current = controller;
    setState({ phase: "running", job: null, error: null, details: null });
    try {
      const accepted = await api.call("legacyDatabaseImport", { client_operation_id: crypto.randomUUID() });
      const finished = await watchJob(
        api,
        accepted.job_id,
        (job) => {
          if (!terminalJobStates.has(job.state)) {
            setState((current) => {
              const incomingStage = finishedStages(job);
              const currentStage = finishedStages(current.job);
              const delayed = incomingStage < currentStage || (incomingStage === currentStage && stageCompletion(job, incomingStage) < stageCompletion(current.job, currentStage));
              return delayed ? current : { phase: "running", job, error: null, details: null };
            });
          }
        },
        controller.signal,
      );
      if (controller.signal.aborted) return;
      if (finished.state !== "succeeded") {
        setState({ phase: "failed", job: finished, error: finished.failure, details: null });
        const details = await failureDetails(api, finished.id);
        if (!controller.signal.aborted) setState((current) => ({ ...current, details }));
        return;
      }
      setState({ phase: "done", job: finished, error: null, details: null });
      await done.current();
    } catch (error) {
      if (!controller.signal.aborted) setState((current) => ({ phase: "failed", job: current.job, error, details: null }));
    } finally {
      running.current = false;
    }
  }, [api]);

  return { state, start };
}
