import { EmptyState } from "@lettuceai/crisp";
import { useTranslation } from "react-i18next";
import { RouteBackButton } from "./RouteBackButton";

export function RouteNotFound() {
  const { t } = useTranslation();
  return (
    <div className="h-full pt-[var(--safe-top)]">
      <RouteBackButton />
      <EmptyState title={t("errors.notFoundTitle")} description={t("errors.notFoundDescription")} />
    </div>
  );
}
