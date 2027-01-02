import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Compass, Cpu, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Alert, Button, Checkbox, cn, EmptyState, Field, icon, IconButton, ListGroup, ListRow, ListRowButton, Sheet, Skeleton, Spinner, Switch, Text, Textarea, useCompactLayout } from "@lettuceai/crisp";
import { isApiFailure } from "@/api/client";
import type { ApiClient } from "@/api/client";
import type { CompanionSoulConfigView, CompanionSoulDraft } from "@/api/generated/bindings";
import { watchJob } from "@/entities/job";
import { ModelChoiceSheet } from "@/entities/model";
import { modelsQuery } from "@/features/conversations";
import { useModelName } from "../components/use-model-name";
import { soulWriterModelQuery } from "../data/queries";
import { applySoulSelection, openingContext, relationshipPoints, soulChanges, soulDraftOf, soulTextKeys, type SettingChange, type SoulChanges, type SoulTextKey } from "../data/soul";
import type { CharacterForm } from "../data/form";

type Step = "ask" | "running" | "review";

interface Proposal {
  draft: CompanionSoulDraft;
  changes: SoulChanges;
  texts: Partial<Record<SoulTextKey, string>>;
  used: Partial<Record<SoulTextKey, boolean>>;
  settings: boolean;
}

function proposalFrom(config: CompanionSoulConfigView, draft: CompanionSoulDraft): Proposal {
  const changes = soulChanges(config, draft);
  return {
    draft,
    changes,
    texts: Object.fromEntries(changes.texts.map((change) => [change.key, change.proposed])),
    used: Object.fromEntries(changes.texts.map((change) => [change.key, true])),
    settings: true,
  };
}

const isUnchanged = ({ changes }: Proposal) => changes.texts.length + changes.settings.length === 0 && !changes.factsChanged;

function applied(config: CompanionSoulConfigView, { draft, changes, texts, used, settings }: Proposal): CompanionSoulConfigView {
  const chosen = Object.fromEntries(changes.texts.filter((change) => used[change.key]).map((change) => [change.key, texts[change.key] ?? change.proposed]));
  return applySoulSelection(config, draft, {
    texts: chosen,
    settings: settings && changes.settings.length > 0,
    facts: changes.factsChanged && (Object.keys(chosen).length > 0 || changes.texts.length === 0),
  });
}

function Writing({ streamed }: { streamed: string }) {
  const { t } = useTranslation("characters");
  const box = useRef<HTMLParagraphElement>(null);
  useLayoutEffect(() => {
    if (box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [streamed]);
  return <div className="space-y-5">
    <div role="status" className="flex items-center gap-3"><Spinner /><Text>{t("generateSoul.generating")}</Text></div>
    {streamed && <p ref={box} className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words rounded-xl border border-line bg-surface-1 p-3 text-sm text-fg-3">{streamed}</p>}
    <div className="space-y-4" aria-hidden="true">
      {soulTextKeys.slice(0, 5).map((key) => <div key={key} className="space-y-2">
        <p className="text-sm font-medium text-fg-3">{t(`soul.fields.${key}.label`)}</p>
        <Skeleton className="h-4 w-full" />
        <Skeleton className="h-4 w-2/3" />
      </div>)}
    </div>
  </div>;
}

function Review({ proposal, onChange }: { proposal: Proposal; onChange: (patch: Partial<Proposal>) => void }) {
  const { t, i18n } = useTranslation("characters");
  const { changes, texts, used, settings } = proposal;
  const points = new Intl.NumberFormat(i18n.language, { maximumFractionDigits: 0 });
  const settingLabel = (change: SettingChange) => change.group === "regulation" ? t(`soul.regulation.${change.key}.label`) : t(`soul.relationship.${change.key}`);
  const settingValue = (change: SettingChange, value: string | number) => change.group === "regulation" ? t(`soul.regulationOptions.${change.key}.${value}` as never) : points.format(Math.round(Number(value) * relationshipPoints));
  if (isUnchanged(proposal)) return <EmptyState size="sm" title={t("generateSoul.noDifferences")} />;
  return <div className="space-y-6">
    {changes.texts.length > 0 && <section className="space-y-5">
      <h3 className="text-base font-semibold text-fg">{t("soul.identity")}</h3>
      {changes.texts.map((change) => {
        const label = t(`soul.fields.${change.key}.label`);
        const on = used[change.key] ?? false;
        return <div key={change.key} className="space-y-2">
          <div className="flex items-center gap-3">
            <Checkbox checked={on} onChange={(next) => onChange({ used: { ...used, [change.key]: next } })} aria-label={t("generateSoul.useField", { field: label })} />
            <span className={cn("min-w-0 truncate text-sm font-medium", on ? "text-fg" : "text-fg-3")}>{label}</span>
          </div>
          <Textarea rows={2} autoGrow maxRows={10} value={texts[change.key] ?? ""} aria-label={label} disabled={!on} onChange={(event) => onChange({ texts: { ...texts, [change.key]: event.target.value } })} />
          {change.now.trim() && <p className="whitespace-pre-wrap break-words text-sm text-fg-3">{t("generateSoul.now", { value: change.now.trim() })}</p>}
        </div>;
      })}
    </section>}
    {changes.settings.length > 0 && <ListGroup label={t("generateSoul.feelings")}>
      <ListRow title={t("generateSoul.useFeelings")} trailing={<Switch checked={settings} onChange={(next) => onChange({ settings: next })} aria-label={t("generateSoul.useFeelings")} />} />
      {changes.settings.map((change) => <ListRow key={`${change.group}.${change.key}`} className={settings ? "" : "opacity-50"} title={settingLabel(change)} trailing={<span className="text-sm tabular-nums text-fg-2">{t("generateSoul.shift", { from: settingValue(change, change.now), to: settingValue(change, change.proposed) })}</span>} />)}
    </ListGroup>}
    {changes.factsChanged && <Text variant="secondary">{changes.facts > 0 ? t("generateSoul.facts", { count: changes.facts }) : t("generateSoul.factsCleared")}</Text>}
  </div>;
}

export function GenerateSoulSheet({ api, open, form, config, onClose, onApply }: { api: ApiClient; open: boolean; form: CharacterForm; config: CompanionSoulConfigView; onClose: () => void; onApply: (next: CompanionSoulConfigView) => void }) {
  const { t } = useTranslation("characters");
  const { t: common, i18n } = useTranslation("common");
  const phone = useCompactLayout();
  const { data: writerModelId = null } = useQuery(soulWriterModelQuery(api));
  const { data: models } = useQuery(modelsQuery(api));
  const [modelId, setModelId] = useState<string | null>(null);
  const modelName = useModelName(api, modelId ?? writerModelId ?? models?.default_model_id ?? null);
  const [choosingModel, setChoosingModel] = useState(false);
  const [step, setStep] = useState<Step>("ask");
  const [direction, setDirection] = useState("");
  const [steering, setSteering] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const [streamed, setStreamed] = useState("");
  const [proposal, setProposal] = useState<Proposal | null>(null);
  const controller = useRef<AbortController | null>(null);
  const jobId = useRef<string | null>(null);

  const cancelJob = () => {
    const id = jobId.current;
    controller.current?.abort();
    controller.current = null;
    jobId.current = null;
    if (id) void api.call("jobCancel", { job_id: id }).catch(() => undefined);
  };

  const cancelRef = useRef(cancelJob);
  useLayoutEffect(() => {
    cancelRef.current = cancelJob;
  });
  useEffect(() => () => cancelRef.current(), []);

  const describe = (error: unknown) => common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`);
  const goBack = () => setStep(proposal ? "review" : "ask");

  const run = async () => {
    if (controller.current) return;
    const abort = new AbortController();
    controller.current = abort;
    setStep("running");
    setSteering(false);
    setFailure(null);
    setStreamed("");
    try {
      const accepted = await api.call("companionSoulWriterRun", {
        character_name: form.draft.profile.name.trim(),
        character_definition: form.draft.profile.definition,
        character_description: form.draft.profile.description,
        opening_context: openingContext(form.draft.scenes),
        current_soul: soulDraftOf(config),
        user_notes: direction.trim() || null,
        model_profile_id: modelId,
        client_operation_id: crypto.randomUUID(),
      });
      if (abort.signal.aborted) {
        void api.call("jobCancel", { job_id: accepted.job_id }).catch(() => undefined);
        return;
      }
      jobId.current = accepted.job_id;
      const job = await watchJob(api, accepted.job_id, () => undefined, abort.signal, (text) => {
        if (text) setStreamed((current) => current + text);
      });
      if (abort.signal.aborted) return;
      if (job.state === "succeeded" && job.result?.type === "companion_soul_draft") {
        setProposal(proposalFrom(config, job.result.draft));
        setStep("review");
        return;
      }
      if (job.state !== "cancelled") {
        const code = job.failure?.code;
        setFailure(code && i18n.exists(`errors.code.${code}`, { ns: "common" }) ? common(`errors.code.${code}` as never) : t("generateSoul.failed"));
      }
      goBack();
    } catch (error) {
      if (abort.signal.aborted) return;
      setFailure(isApiFailure(error) ? describe(error) : t("generateSoul.failed"));
      goBack();
    } finally {
      if (controller.current === abort) {
        controller.current = null;
        jobId.current = null;
      }
    }
  };

  const close = () => {
    cancelJob();
    setStep("ask");
    setSteering(false);
    setFailure(null);
    setProposal(null);
    onClose();
  };

  const unchanged = proposal !== null && isUnchanged(proposal);
  const reviewing = step === "review" && proposal !== null;
  const description = !reviewing ? t("generateSoul.body") : unchanged ? undefined : t("generateSoul.changes", { count: proposal.changes.texts.length + proposal.changes.settings.length });
  const footer = reviewing ? <div className="space-y-3">
    {steering && <Field label={t("generateSoul.direction")} hint={t("generateSoul.directionApplyHint")}>
      <Textarea rows={2} autoGrow maxRows={5} autoFocus value={direction} placeholder={t("generateSoul.directionPlaceholder")} onChange={(event) => setDirection(event.target.value)} />
    </Field>}
    <div className="flex items-center gap-2">
      <IconButton label={t("generateSoul.direction")} active={steering} aria-expanded={steering} onClick={() => setSteering((shown) => !shown)}><Compass size={icon.lg} /></IconButton>
      <IconButton label={t("generateSoul.regenerate")} onClick={() => void run()}><RefreshCw size={icon.lg} /></IconButton>
      <span className="flex-1" />
      <Button variant="ghost" onClick={close}>{t("generateSoul.discard")}</Button>
      <Button variant="primary" disabled={unchanged} onClick={() => { onApply(applied(config, proposal)); close(); }}>{t("generateSoul.apply")}</Button>
    </div>
  </div> : step === "running"
    ? <Button variant="secondary" block onClick={() => { cancelJob(); goBack(); }}>{t("generateSoul.stop")}</Button>
    : <Button variant="primary" block onClick={() => void run()}>{t("generateSoul.generate")}</Button>;

  return <>
    <Sheet open={open} onClose={close} dismissible={!reviewing} placement={phone ? "bottom" : "side"} size="lg" title={t(reviewing ? "generateSoul.reviewTitle" : "generateSoul.title")} description={description} footer={footer}>
      <div className="space-y-5">
        {failure && <Alert tone="danger" title={failure} action={<Button size="sm" variant="ghost" onClick={() => void run()}>{common("actions.retry")}</Button>} />}
        {step === "ask" && <>
          <Field label={t("generateSoul.direction")} hint={t("generateSoul.directionHint")}>
            <Textarea rows={5} autoGrow maxRows={10} value={direction} placeholder={t("generateSoul.directionPlaceholder")} onChange={(event) => setDirection(event.target.value)} />
          </Field>
          <ListGroup>
            <ListRowButton icon={<Cpu size={icon.lg} />} title={t("details.model")} description={modelName} onClick={() => setChoosingModel(true)} />
          </ListGroup>
        </>}
        {step === "running" && <Writing streamed={streamed} />}
        {reviewing && <Review proposal={proposal} onChange={(patch) => setProposal((current) => current && { ...current, ...patch })} />}
      </div>
    </Sheet>
    <ModelChoiceSheet api={api} open={open && choosingModel} title={t("pickers.model")} value={modelId} requirement={{ kind: "chat" }} nullChoice={{ title: t("details.modelDefault"), description: t("pickers.modelDefaultBody") }} onChange={setModelId} onClose={() => setChoosingModel(false)} />
  </>;
}
