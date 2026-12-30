import { ErrorState } from "@lettuceai/crisp";
import { useTranslation } from "react-i18next";
import { errorMessage } from "./error-message";

export interface FailureStateProps {
  error: unknown;
  onRetry?: () => void;
  size?: "sm" | "md";
}

/** A failed load, described by its typed error code. */
export function FailureState({ error, onRetry, size = "md" }: FailureStateProps) {
  const { t } = useTranslation("common");
  return (
    <ErrorState
      title={t("errors.loadTitle")}
      description={errorMessage(t, error)}
      retryLabel={t("actions.retry")}
      size={size}
      {...(onRetry ? { onRetry } : {})}
    />
  );
}
