import { useCallback } from "react";
import { useTranslation } from "react-i18next";
import type { JobView } from "@/api/generated/bindings";

/** Describes what a finished backup, restore or move could not include. */
export function useBackupWarningText() {
  const { t } = useTranslation();
  return useCallback((job: JobView | null): string | undefined => {
    const result = job?.result;
    if (result?.type !== "backup_exported" && result?.type !== "backup_restored") return undefined;
    const lines: string[] = [];
    const leftOut: string[] = [];
    for (const warning of result.warnings) {
      if (warning.type === "missing_files") lines.push(t("backupWarnings.missingFiles", { number: warning.count }));
      if (warning.type === "left_out") leftOut.push(`${t(`backupWarnings.records.${warning.record}`)}: ${warning.count}`);
    }
    if (leftOut.length > 0) lines.push(t("backupWarnings.leftOut", { items: leftOut.join(", ") }));
    return lines.length > 0 ? lines.join("\n") : undefined;
  }, [t]);
}
