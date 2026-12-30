import { commands } from "./generated/bindings";

function describe(error: unknown): string {
  if (!(error instanceof Error)) return String(error);
  const cause = error.cause === undefined ? "" : ` cause: ${String(error.cause)}`;
  return `${error.name}: ${error.message}${cause}\n${error.stack ?? ""}`;
}

/** Writes a UI failure to the app's log file; outside the app shell there is none to write to. */
export function logUiError(source: string, error: unknown, detail = ""): void {
  if (!("__TAURI_INTERNALS__" in window)) return;
  const message = `${source} ${describe(error)}${detail}`.slice(0, 4000);
  commands
    .logAppend({ timestamp: new Date().toISOString(), level: "error", component: "frontend", function: null, message })
    .catch(() => {});
}

/** Logs what nothing else in the UI caught. */
export function logUncaughtErrors(): void {
  window.addEventListener("error", (event) => logUiError("uncaught", event.error ?? event.message));
  window.addEventListener("unhandledrejection", (event) => logUiError("unhandled rejection", event.reason));
}
