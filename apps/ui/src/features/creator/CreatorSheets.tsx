import { useState } from "react";
import { useTranslation } from "react-i18next";
import { ArrowLeft } from "lucide-react";
import { Alert, Badge, Button, ChoiceCard, icon, IconButton, ListGroup, ListRowButton, Sheet } from "@lettuceai/crisp";
import type { CreatorDraft, CreatorProposalView, CreatorView } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { DraftDiff } from "./DraftDiff";

export function ReviewSheet({ open, phone, work, baseline, complete, canSave, busy, error, onClose, onApply }: {
  open: boolean;
  phone: boolean;
  work: CreatorView;
  baseline: CreatorDraft;
  complete: boolean;
  canSave: boolean;
  busy: boolean;
  onClose: () => void;
  error: unknown;
  onApply: (action: "save" | "copy" | "chat") => void;
}) {
  const { t } = useTranslation("creator");
  const existing = work.summary.target_id !== null;
  const choose = existing && (work.resume_proposal_id !== null || work.target_changed);
  const chat = work.summary.kind === "character" && !existing;
  const [picked, setPicked] = useState<"save" | "copy">("save");
  const destination = !choose ? "save" : work.target_changed ? "copy" : picked;
  const primary = destination === "copy" ? t(`saveNew.${work.summary.kind}`) : t(existing ? "saveChanges" : "create");
  return (
    <Sheet
      open={open}
      onClose={onClose}
      placement={phone ? "bottom" : "side"}
      size="lg"
      title={t("review")}
      {...(choose ? {} : { description: t(existing ? "reviewEdit" : "reviewNew") })}
      footer={
        <div className="flex gap-2">
          {chat && <Button variant="secondary" className="flex-1" disabled={!canSave || busy} onClick={() => onApply("chat")}>{t("createAndChat")}</Button>}
          <Button variant="primary" className="flex-1" disabled={!canSave} loading={busy} onClick={() => onApply(destination)}>{primary}</Button>
        </div>
      }
    >
      <div className="space-y-6">
        {error !== null && <FailureState size="sm" error={error} />}
        {choose && (
          <section className="space-y-2" role="group" aria-label={t("destination.label")}>
            <p className="text-sm font-medium text-fg">{t("destination.label")}</p>
            <div className="grid gap-2">
              <ChoiceCard
                selected={destination === "save"}
                disabled={busy || work.target_changed}
                onClick={() => setPicked("save")}
                title={t("destination.update", { name: baseline.name })}
                description={work.target_changed ? t(`targetChanged.${work.summary.kind}`) : t("destination.updateBody")}
              />
              <ChoiceCard
                selected={destination === "copy"}
                disabled={busy}
                onClick={() => setPicked("copy")}
                title={t(`saveNew.${work.summary.kind}`)}
                description={t(`destination.newBody.${work.summary.kind}`, { name: baseline.name })}
              />
            </div>
          </section>
        )}
        {complete
          ? <DraftDiff before={baseline} after={work.proposal.draft} kind={work.summary.kind} />
          : <Alert tone="warning" title={t("incomplete")} />}
      </div>
    </Sheet>
  );
}

export function HistorySheet({ open, phone, work, baseline, selected, canRestore, onSelect, onClose, onRestore }: {
  open: boolean;
  phone: boolean;
  work: CreatorView;
  baseline: CreatorDraft;
  selected: CreatorProposalView | null;
  canRestore: boolean;
  onSelect: (proposal: CreatorProposalView | null) => void;
  onClose: () => void;
  onRestore: (proposal: CreatorProposalView) => void;
}) {
  const { t, i18n } = useTranslation("creator");
  const date = new Intl.DateTimeFormat(i18n.language, { dateStyle: "medium", timeStyle: "short" });
  const versions = work.history.filter((proposal) => proposal.source !== "review");
  const number = (proposal: CreatorProposalView) => versions.findIndex((version) => version.id === proposal.id) + 1;
  const currentId = work.proposal.source === "review" ? work.proposal.parent_id : work.proposal.id;
  const parent = selected ? work.history.find((proposal) => proposal.id === selected.parent_id)?.draft ?? baseline : null;
  const current = selected?.id === currentId;
  return (
    <Sheet
      open={open}
      onClose={onClose}
      placement={phone ? "bottom" : "side"}
      size="lg"
      title={selected ? t("version", { number: number(selected) }) : t("history")}
      {...(selected ? { description: `${t(`source.${selected.source}`)} · ${date.format(selected.created_at)}` } : {})}
      leftAction={
        selected ? (
          <IconButton label={t("back")} variant="ghost" size="sm" onClick={() => onSelect(null)}>
            <ArrowLeft size={icon.md} />
          </IconButton>
        ) : undefined
      }
      footer={
        selected && !current && canRestore ? (
          <Button variant="secondary" block onClick={() => onRestore(selected)}>{t("restoreVersion")}</Button>
        ) : undefined
      }
    >
      {selected && parent ? (
        <DraftDiff before={parent} after={selected.draft} kind={work.summary.kind} />
      ) : (
        <ListGroup>
          {[...versions].reverse().map((proposal) => (
            <ListRowButton
              key={proposal.id}
              title={t("version", { number: number(proposal) })}
              description={`${t(`source.${proposal.source}`)} · ${date.format(proposal.created_at)}`}
              trailing={proposal.id === currentId ? <Badge>{t("current")}</Badge> : undefined}
              onClick={() => onSelect(proposal)}
            />
          ))}
        </ListGroup>
      )}
    </Sheet>
  );
}
