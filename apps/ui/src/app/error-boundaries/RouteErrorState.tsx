import type { ErrorComponentProps } from "@tanstack/react-router";
import { FailureState } from "@/shared/ui/FailureState";
import { RouteBackButton } from "./RouteBackButton";

export function RouteErrorState({ error, reset }: ErrorComponentProps) {
  return (
    <div className="h-full pt-[var(--safe-top)]">
      <RouteBackButton />
      <FailureState error={error} onRetry={reset} />
    </div>
  );
}
