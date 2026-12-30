import { useTranslation } from "react-i18next";
import { Button } from "@lettuceai/crisp";
import { errorMessage } from "./error-message";

export interface ActionErrorProps {
  error: unknown;
  busy: boolean;
  onRetry: () => void;
}

export function ActionError({ error, busy, onRetry }: ActionErrorProps) {
  const { t: common } = useTranslation("common");
  if (error === null || error === undefined) return null;
  return (
    <div role="alert" className="space-y-1">
      <p className="text-base text-danger">{errorMessage(common, error)}</p>
      <Button variant="ghost" size="sm" disabled={busy} onClick={onRetry}>
        {common("actions.retry")}
      </Button>
    </div>
  );
}
