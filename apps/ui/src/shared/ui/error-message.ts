import type { TFunction } from "i18next";
import { isApiFailure } from "@/api/client";

/** What went wrong, in the reader's language, from the error's typed code and details. */
export function errorMessage(t: TFunction<"common">, error: unknown): string {
  if (!isApiFailure(error)) return t("errors.code.internal");
  const { details } = error;
  if (details?.type === "credential_store_unavailable" || (details?.type === "speech" && details.failure.type === "secret_store_unavailable")) return t("errors.credentialStore");
  return t(`errors.code.${error.code}`);
}
