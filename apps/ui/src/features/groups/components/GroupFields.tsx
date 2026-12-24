import { useState } from "react";
import { pickImage } from "@/entities/image-input";
import { Brain, Drama, Hand, Image, RefreshCw, Scale, Sprout } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, icon, ListChoiceGroup, ListChoiceRow, ListGroup, ListRow, Segmented, toast } from "@lettuceai/crisp";
import { useMissingSoulWarning } from "@/features/conversations";
import { isApiFailure } from "@/api/client";
import type { SpeakerSelectionMethod } from "@/api/generated/bindings";
import type { StepProps } from "./MembersStep";

const speakers = ["llm", "heuristic", "round_robin", "director"] as const;
const icons = { llm: Brain, heuristic: Scale, round_robin: RefreshCw, director: Hand };

export function BackgroundGroup({ api, form, update }: StepProps) {
  const { t } = useTranslation("groups");
  const { t: common } = useTranslation();
  const [picking, setPicking] = useState(false);
  const pickBackground = async () => {
    if (picking) return;
    setPicking(true);
    try {
      const asset = await pickImage(api, "background");
      if (!asset) return;
      update((current) => ({ ...current, background: asset, draft: { ...current.draft, background_asset_id: asset.asset_id } }));
    } catch (error) { toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`)); }
    finally { setPicking(false); }
  };
  return <ListGroup><ListRow icon={<Image size={icon.lg} />} title={t("setup.background")} description={t(form.background ? "setup.backgroundChosen" : "setup.backgroundBody")} trailing={form.background ? <Button size="sm" variant="ghost" onClick={() => update((current) => ({ ...current, background: null, draft: { ...current.draft, background_asset_id: null } }))}>{t("remove")}</Button> : <Button size="sm" variant="tonal" loading={picking} onClick={() => void pickBackground()}>{t("choose")}</Button>} /></ListGroup>;
}

export function SpeakerGroup({ form, update }: StepProps) {
  const { t } = useTranslation("groups");
  const draft = form.draft;
  const setDraft = (patch: Partial<typeof draft>) => update((current) => ({ ...current, draft: { ...current.draft, ...patch } }));
  const director = draft.speaker_selection === "director" || draft.speaker_selection === "director_action";
  return <ListChoiceGroup label={t("setup.speaker")}>{speakers.map((id) => {
        const selected = id === "director" ? director : draft.speaker_selection === id;
        const Icon = icons[id];
        return <ListChoiceRow key={id} selected={selected} icon={<Icon size={icon.lg} />} title={t(`speaker.${id}`)} description={t(`speaker.${id}Body`)} onClick={() => setDraft({ speaker_selection: id })} />;
      })}{director && <ListRow title={t("setup.when")} description={t(draft.speaker_selection === "director" ? "setup.beforeBody" : "setup.afterBody")} trailing={<Segmented<SpeakerSelectionMethod> size="sm" aria-label={t("setup.when")} value={draft.speaker_selection} onChange={(speaker_selection) => setDraft({ speaker_selection })} options={[{ value: "director", label: t("setup.before") }, { value: "director_action", label: t("setup.after") }]} />} />}</ListChoiceGroup>;
}

export function MemoryGroup({ form, update, dynamicMemory }: StepProps & { dynamicMemory: boolean }) {
  const { t } = useTranslation("groups");
  const draft = form.draft;
  const setDraft = (patch: Partial<typeof draft>) => update((current) => ({ ...current, draft: { ...current.draft, ...patch } }));
  return <ListChoiceGroup label={t("setup.memory")}>{(["dynamic", "manual"] as const).map((policy) => <ListChoiceRow key={policy} selected={draft.memory_policy === policy} disabled={policy === "dynamic" && !dynamicMemory} title={t(`memory.${policy}`)} description={t(policy === "dynamic" && !dynamicMemory ? "memory.unavailable" : `memory.${policy}Body`)} onClick={() => setDraft({ memory_policy: policy })} />)}</ListChoiceGroup>;
}

export function ModeGroup({ api, form, update, editable = false }: StepProps & { editable?: boolean }) {
  const { t } = useTranslation("groups");
  const soulWarning = useMissingSoulWarning(api, { editable });
  const draft = form.draft;
  const setDraft = (patch: Partial<typeof draft>) => update((current) => ({ ...current, draft: { ...current.draft, ...patch } }));
  const choose = (companion_mode: boolean) => {
    if (companion_mode === draft.companion_mode) return;
    setDraft({ companion_mode });
    if (companion_mode) void soulWarning.warn(draft.members.map((member) => member.character_id));
  };
  return <>
    <ListChoiceGroup label={t("setup.mode")}>
      <ListChoiceRow selected={!draft.companion_mode} icon={<Drama size={icon.lg} />} title={t("mode.roleplay")} description={t("extras.companionModeOff")} onClick={() => choose(false)} />
      <ListChoiceRow selected={draft.companion_mode} icon={<Sprout size={icon.lg} />} title={t("mode.companion")} description={t("extras.companionModeOn")} onClick={() => choose(true)} />
    </ListChoiceGroup>
    {soulWarning.dialog}
  </>;
}
