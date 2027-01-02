import { ApiFailure, isApiFailure, type ApiClient } from "@/api/client";
import { AudioSource } from "@/api/audio-source";
import type { JobView, SpeechFailure } from "@/api/generated/bindings";
import { watchJob } from "@/entities/job";

export type MessageAudioPhase = "loading" | "playing";
export type MessageAudioState = { messageId: string; phase: MessageAudioPhase } | null;

export type MessageAudioProblem =
  | { key: "noModel" | "noKey" | "noVoice" | "noRuntime" | "offline" | "unavailable" | "failed" }
  | { key: "refused"; status: number };

class SpeechJobFailure extends Error {
  readonly failure: JobView["failure"];

  constructor(failure: JobView["failure"]) {
    super("speech synthesis did not produce audio");
    this.name = "SpeechJobFailure";
    this.failure = failure;
  }
}

function speechProblem(failure: SpeechFailure): MessageAudioProblem {
  switch (failure.type) {
    case "model_required": return { key: "noModel" };
    case "secret_missing": return { key: "noKey" };
    case "voice_missing": return { key: "noVoice" };
    case "runtime_missing": return { key: "noRuntime" };
    case "provider_rejected": return { key: "refused", status: failure.status };
    case "secret_store_unavailable": return { key: "unavailable" };
    case "retries_exhausted": return { key: failure.cause.type === "network_unavailable" ? "offline" : "unavailable" };
    default: return { key: "failed" };
  }
}

export function messageAudioProblem(error: unknown): MessageAudioProblem {
  if (error instanceof SpeechJobFailure) {
    if (error.failure?.speech) return speechProblem(error.failure.speech);
    return { key: error.failure?.code === "authentication" ? "noKey" : "failed" };
  }
  if (!isApiFailure(error)) return { key: "failed" };
  if (error.details?.type === "speech") return speechProblem(error.details.failure);
  return { key: error.code === "model_required" ? "noModel" : error.code === "unavailable" ? "unavailable" : "failed" };
}

/** Speaks one chat message at a time; starting another stops the one before. */
export class MessageAudio {
  private readonly api: ApiClient;
  private readonly errorListeners = new Set<(error: unknown) => void>();
  private readonly listeners = new Set<() => void>();
  private state: MessageAudioState = null;
  private stopCurrent: (() => void) | null = null;

  constructor(api: ApiClient) {
    this.api = api;
  }

  readonly subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => { this.listeners.delete(listener); };
  };

  readonly subscribeErrors = (listener: (error: unknown) => void) => {
    this.errorListeners.add(listener);
    return () => { this.errorListeners.delete(listener); };
  };

  readonly getState = () => this.state;

  private set(state: MessageAudioState) {
    this.state = state;
    for (const listener of this.listeners) listener();
  }

  readonly toggle = (messageId: string, swapPlaces: boolean) => {
    if (this.state?.messageId === messageId) this.stop();
    else void this.play(messageId, swapPlaces);
  };

  readonly stop = () => {
    const stop = this.stopCurrent;
    this.stopCurrent = null;
    stop?.();
    if (this.state) this.set(null);
  };

  async play(messageId: string, swapPlaces: boolean): Promise<void> {
    this.stop();
    const controller = new AbortController();
    const { signal } = controller;
    let jobId: string | null = null;
    let source: AudioSource | null = null;
    let player: HTMLAudioElement | null = null;
    const cancelJob = () => {
      if (jobId === null) return;
      void this.api.call("jobCancel", { job_id: jobId }).catch(() => undefined);
      jobId = null;
    };
    const stop = () => {
      controller.abort();
      cancelJob();
      player?.pause();
      source?.release();
    };
    const finish = (error?: unknown) => {
      if (signal.aborted) return;
      this.stop();
      if (error !== undefined) for (const listener of this.errorListeners) listener(error);
    };
    this.stopCurrent = stop;
    this.set({ messageId, phase: "loading" });
    try {
      const accepted = await this.api.call("messageSpeak", { request_id: crypto.randomUUID(), message_id: messageId, voice_override: null, swap_places: swapPlaces });
      jobId = accepted.job_id;
      if (signal.aborted) {
        cancelJob();
        return;
      }
      const job = await watchJob(this.api, accepted.job_id, () => undefined, signal);
      jobId = null;
      if (job.state !== "succeeded" || job.result?.type !== "asset") throw new SpeechJobFailure(job.failure);
      const { url } = job.result.asset;
      if (!url) throw new ApiFailure("unavailable", "speech audio has no address", null);
      source = new AudioSource(url);
      const address = await source.load();
      if (signal.aborted) return;
      player = new Audio(address);
      player.addEventListener("ended", () => finish());
      player.addEventListener("error", () => finish(new ApiFailure("unavailable", "audio playback failed", null)));
      await player.play();
      if (!signal.aborted) this.set({ messageId, phase: "playing" });
    } catch (error) {
      finish(error);
    }
  }
}
