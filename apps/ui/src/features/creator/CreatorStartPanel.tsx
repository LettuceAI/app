import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ArrowRight, FilePlus2, User, UserPen, UserRound } from "lucide-react";
import { Button, icon, ListGroup, ListRowButton, Panel, Segmented, Text, Textarea } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";
import { composeKey } from "./data";
import { ImproveSheet } from "./ImproveSheet";
import { useCreatorStart } from "./use-creator-start";

const ideaKey = composeKey("new");

/** Starts a session from an idea, from an empty draft or from someone already in the library. */
export function CreatorStartPanel({ api }: { api: ApiClient }) {
  const { t } = useTranslation("creator");
  const client = useQueryClient();
  const { start, pending } = useCreatorStart(api);
  const [draft, setDraft] = useState(() => client.getQueryData<{ kind: CreatorKind; idea: string }>(ideaKey)
    ?? { kind: "character" as CreatorKind, idea: "" });
  const { kind, idea } = draft;
  const [improving, setImproving] = useState(false);
  const message = idea.trim();
  const change = (next: typeof draft) => {
    setDraft(next);
    client.setQueryData(ideaKey, next);
  };
  const begin = () => {
    if (message && !pending) start({ kind, message }, { onSuccess: () => client.removeQueries({ queryKey: ideaKey }) });
  };
  return (
    <section aria-label={t("create")} className="space-y-2">
      <Text variant="label" className="block px-1">{t("create")}</Text>
      <Panel className="gap-3">
        <Segmented
          block
          aria-label={t("create")}
          value={kind}
          onChange={(kind: CreatorKind) => change({ kind, idea })}
          options={[
            { value: "character", label: t("kind.character"), icon: <User size={icon.sm} /> },
            { value: "persona", label: t("kind.persona"), icon: <UserRound size={icon.sm} /> },
          ]}
        />
        <Textarea
          rows={5}
          value={idea}
          disabled={pending}
          aria-label={t("startTitle")}
          placeholder={t(`idea.${kind}`)}
          onChange={(event) => change({ kind, idea: event.target.value })}
          onKeyDown={(event) => {
            if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) begin();
          }}
        />
        <Button variant="primary" block disabled={!message} loading={pending} trailing={<ArrowRight size={icon.md} />} onClick={begin}>
          {t("start")}
        </Button>
      </Panel>
      <ListGroup>
        <ListRowButton icon={<FilePlus2 size={icon.lg} />} title={t("startEmpty")} description={t("startEmptyBody")} disabled={pending} onClick={() => start({ kind })} />
        <ListRowButton icon={<UserPen size={icon.lg} />} title={t(`improve.${kind}`)} description={t("editWithAiBody")} disabled={pending} onClick={() => setImproving(true)} />
      </ListGroup>
      <ImproveSheet key={kind} api={api} open={improving} kind={kind} busy={pending} onPick={(targetId) => start({ kind, targetId })} onClose={() => setImproving(false)} />
    </section>
  );
}
