import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Sparkles } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Accordion, AccordionItem, Alert, Button, Field, icon, ListGroup, ListRow, Select, Slider, Textarea } from "@lettuceai/crisp";
import { FailureState } from "@/shared/ui/FailureState";
import type { CompanionSoulConfigView, CompanionSoulIdentity } from "@/api/generated/bindings";
import type { StepProps } from "../components/step-props";
import { draftDefaultQuery } from "../data/queries";
import { regulationKeys, regulationOptions, relationshipKeys, relationshipPoints } from "../data/soul";
import { GenerateSoulSheet } from "./GenerateSoulSheet";

type TextField = { [K in keyof CompanionSoulIdentity]: CompanionSoulIdentity[K] extends string ? K : never }[keyof CompanionSoulIdentity];

const textFields: readonly TextField[] = ["essence", "traits", "backstory", "appearance", "goals", "likes", "voice", "relational_style", "vulnerabilities", "fears", "habits", "boundaries"];

export function SoulTab({ api, form, update }: StepProps) {
  const { t } = useTranslation("characters");
  const [generating, setGenerating] = useState(false);
  const stored = form.draft.defaults.companion_soul;
  const start = useQuery({ ...draftDefaultQuery(api, "companion"), enabled: stored === null });
  const fallback = start.data?.defaults.companion_soul ?? null;
  const config = stored ?? fallback;
  if (!config) return start.isError ? <FailureState error={start.error} onRetry={() => void start.refetch()} /> : null;
  const change = (edit: (current: CompanionSoulConfigView) => CompanionSoulConfigView) => update((current) => {
    const existing = current.draft.defaults.companion_soul ?? fallback;
    return existing ? { ...current, draft: { ...current.draft, defaults: { ...current.draft.defaults, companion_soul: edit(existing) } } } : current;
  });
  const { soul } = config;
  const missing = !form.draft.profile.name.trim() ? "generateSoul.addName" : !(form.draft.profile.definition ?? "").trim() ? "generateSoul.addDefinition" : null;
  return <div className="space-y-8">
    <Alert tone="info" title={t("soul.baseline.title")} description={t("soul.baseline.body")} />
    <ListGroup>
      <ListRow icon={<Sparkles size={icon.lg} />} title={t("generateSoul.title")} description={missing ? t(missing) : t("generateSoul.body")} trailing={<Button size="sm" variant="tonal" disabled={missing !== null} onClick={() => setGenerating(true)}>{t("generateSoul.generate")}</Button>} />
    </ListGroup>
    <GenerateSoulSheet api={api} open={generating} form={form} config={config} onClose={() => setGenerating(false)} onApply={(next) => change(() => next)} />
    <section className="space-y-4">
      <h2 className="text-base font-semibold text-fg">{t("soul.identity")}</h2>
      <div className="grid gap-x-10 gap-y-5 @4xl:grid-cols-2">
        {textFields.map((key) => <Field key={key} label={t(`soul.fields.${key}.label`)}>
          <Textarea rows={3} autoGrow maxRows={10} value={soul[key]} placeholder={t(`soul.fields.${key}.placeholder`)} onChange={(event) => { const value = event.target.value; change((current) => ({ ...current, soul: { ...current.soul, [key]: value } })); }} />
        </Field>)}
      </div>
    </section>
    <section className="space-y-4">
      <h2 className="text-base font-semibold text-fg">{t("soul.feelings")}</h2>
      <Accordion multiple>
        <AccordionItem value="regulation" title={t("soul.regulationTitle")} description={t("soul.regulationBody")}>
          <div className="grid gap-x-8 gap-y-4 @3xl:grid-cols-2">
            {regulationKeys.map((key) => <Field key={key} label={t(`soul.regulation.${key}.label`)} hint={t(`soul.regulation.${key}.hint`)}>
              <Select value={soul.regulation_style[key]} options={regulationOptions[key].map((value) => ({ value, label: t(`soul.regulationOptions.${key}.${value}` as never) }))} onChange={(event) => { const value = event.target.value; change((current) => ({ ...current, soul: { ...current.soul, regulation_style: { ...current.soul.regulation_style, [key]: value } } })); }} />
            </Field>)}
          </div>
        </AccordionItem>
        <AccordionItem value="relationship" title={t("soul.relationshipTitle")} description={t("soul.relationshipBody")}>
          <div className="grid gap-x-8 gap-y-4 @3xl:grid-cols-2">
            {relationshipKeys.map((key) => <Field key={key} label={t(`soul.relationship.${key}`)}>
              <Slider min={key === "tension" ? 0 : -relationshipPoints} max={relationshipPoints} step={1} value={Math.round((config.relationship_defaults[key] ?? 0) * relationshipPoints)} showValue onChange={(value) => change((current) => ({ ...current, relationship_defaults: { ...current.relationship_defaults, [key]: Math.round(value) / relationshipPoints } }))} />
            </Field>)}
          </div>
        </AccordionItem>
      </Accordion>
    </section>
    <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-2 @4xl:gap-x-10">
      <div className="min-w-0 space-y-6">
        <Field label={t("soul.styleNotes")} hint={t("soul.styleNotesHint")}>
          <Textarea rows={4} autoGrow maxRows={12} value={config.prompting.style_notes} placeholder={t("soul.styleNotesPlaceholder")} onChange={(event) => { const style_notes = event.target.value; change((current) => ({ ...current, prompting: { ...current.prompting, style_notes } })); }} />
        </Field>
      </div>
    </div>
  </div>;
}
