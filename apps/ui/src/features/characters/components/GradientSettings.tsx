import { useId } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Plus, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, ColorPicker, icon, IconButton, ListRow, Segmented, tintFromName } from "@lettuceai/crisp";
import { avatarGradientQuery } from "@/features/home";
import { EditorRow } from "@/shared/ui/EditorRow";
import type { StepProps } from "./step-props";

type GradientMode = "off" | "auto" | "custom";

function hslToHex(hue: number, saturation: number, lightness: number) {
  const channel = (offset: number) => {
    const position = (offset + hue / 30) % 12;
    const value = lightness - saturation * Math.min(lightness, 1 - lightness) * Math.max(-1, Math.min(position - 3, 9 - position, 1));
    return Math.round(value * 255).toString(16).padStart(2, "0");
  };
  return `#${channel(0)}${channel(8)}${channel(4)}`;
}

function nameColors(name: string) {
  const { hue } = tintFromName(name);
  return { start: hslToHex(hue, 0.45, 0.38), middle: hslToHex((hue + 20) % 360, 0.42, 0.3), end: hslToHex((hue + 40) % 360, 0.4, 0.22) };
}

export function GradientSettings({ api, form, update, inline = false }: StepProps & { inline?: boolean }) {
  const { t } = useTranslation("characters");
  const queryClient = useQueryClient();
  const id = useId();
  const { presentation } = form.draft;
  const suggested = nameColors(form.draft.profile.name.trim());
  const palette = presentation.custom_gradient_colors;
  const mode: GradientMode = presentation.custom_gradient_enabled && palette.length > 0 ? "custom" : presentation.disable_gradient ? "off" : "auto";
  const selectMode = (next: GradientMode) => {
    const assetId = form.images.avatar_original?.asset_id;
    const detected = assetId ? queryClient.getQueryData(avatarGradientQuery(api, assetId).queryKey)?.colors.map((color) => color.hex).slice(0, 3) : undefined;
    update((current) => {
      const colors = current.draft.presentation.custom_gradient_colors;
      return { ...current, draft: { ...current.draft, presentation: {
        ...current.draft.presentation,
        disable_gradient: next === "off",
        custom_gradient_enabled: next === "custom",
        custom_gradient_colors: next === "custom" && colors.length < 2 ? detected && detected.length >= 2 ? detected : [suggested.start, suggested.end] : colors,
      } } };
    });
  };
  const changeColors = (change: (colors: string[]) => string[]) => update((current) => ({ ...current, draft: { ...current.draft, presentation: { ...current.draft.presentation, custom_gradient_colors: change(current.draft.presentation.custom_gradient_colors) } } }));
  const colorField = (index: number, label: string) => <div className="flex items-center justify-between gap-4 px-4 py-3">
    <div className="flex min-w-0 items-center gap-1">
      <label htmlFor={`${id}-${index}`} className="truncate text-sm font-medium text-fg-2">{label}</label>
      {index === 2 && <IconButton size="sm" label={t("identity.removeMiddleColor")} onClick={() => changeColors((colors) => colors.slice(0, 2))}><X size={icon.sm} /></IconButton>}
    </div>
    <ColorPicker id={`${id}-${index}`} value={palette[index] ?? [suggested.start, suggested.end, suggested.middle][index] ?? suggested.start} onChange={(value) => changeColors((colors) => colors.map((color, position) => position === index ? value : color))} />
  </div>;

  return <>
    <EditorRow label={t("identity.gradient")} hint={t("identity.gradientBody")} inline={inline}>
      <Segmented<GradientMode> block={!inline} size={inline ? "sm" : "md"} aria-label={t("identity.gradient")} value={mode} options={[{ value: "off", label: t("identity.gradientOff") }, { value: "auto", label: t("identity.gradientAuto") }, { value: "custom", label: t("identity.gradientCustom") }]} onChange={selectMode} />
    </EditorRow>
    {mode === "custom" && <>
      {colorField(0, t("identity.gradientStart"))}
      {palette.length >= 3 ? colorField(2, t("identity.gradientMiddle")) : <ListRow title={t("identity.gradientMiddle")} trailing={<Button size="sm" variant="ghost" leading={<Plus size={icon.sm} />} onClick={() => changeColors((colors) => [...colors.slice(0, 2), suggested.middle])}>{t("identity.addMiddleColor")}</Button>} />}
      {colorField(1, t("identity.gradientEnd"))}
    </>}
  </>;
}
