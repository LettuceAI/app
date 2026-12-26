import { useTranslation } from "react-i18next";
import { UserPlus, UserRound } from "lucide-react";
import { icon, ListRowButton } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";
import { useCreatorStart } from "./use-creator-start";

/** Starts a creator session for a new item of `kind` and opens it. */
export function CreatorStartRow({ api, kind }: { api: ApiClient; kind: CreatorKind }) {
  const { t } = useTranslation("creator");
  const { start, pending } = useCreatorStart(api);
  return (
    <ListRowButton
      icon={kind === "character" ? <UserPlus size={icon.lg} /> : <UserRound size={icon.lg} />}
      title={t(`new.${kind}`)}
      description={t(`new.${kind}Body`)}
      disabled={pending}
      onClick={() => start({ kind })}
    />
  );
}
