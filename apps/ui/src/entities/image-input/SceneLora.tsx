import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Plus, RefreshCw, Trash2 } from "lucide-react";
import { icon, IconButton, ListGroup, ListRowButton, Slider, Text } from "@lettuceai/crisp";
import { appStatusQuery } from "@/api/app-status-query";
import type { ApiClient } from "@/api/client";
import type { LibraryImageRecommendation } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { parseModelConfig } from "@/entities/model/model-config";
import { SliderValue } from "@/shared/ui/SliderValue";
import { LoraPicker } from "./LoraPicker";
import { useOpenLoraLibrary } from "./use-open-lora-library";

const defaultStrength = 0.8;

export function SceneLora({ api, value, onChange }: {
  api: ApiClient;
  value: LibraryImageRecommendation | null;
  onChange: (value: LibraryImageRecommendation | null) => void;
}) {
  const { t } = useTranslation("playground");
  const { t: settings } = useTranslation("settings");
  const [open, setOpen] = useState(false);
  const openLibrary = useOpenLoraLibrary();
  const platform = useQuery(appStatusQuery(api)).data?.platform;
  const preferences = useQuery({ queryKey: queryKeys.settings.detail(), queryFn: () => api.call("settingsGet"), enabled: open });
  const modelId = preferences.data?.global.image_generation?.scene_model_profile_id;
  const model = useQuery({ queryKey: [...queryKeys.models.all, "detail", modelId], queryFn: () => api.call("modelGet", { model_id: modelId! }), enabled: open && !!modelId });
  const profileId = model.data ? parseModelConfig(model.data.config).stable_diffusion.cpp?.profile_id ?? null : null;
  const library = useQuery({
    queryKey: [...queryKeys.loras.all, profileId],
    queryFn: () => api.call("lorasList", { profile_id: profileId }),
    enabled: open && !preferences.isPending && (!modelId || !model.isPending),
  });
  if (platform === "android" || platform === "ios") return null;
  const name = value?.unresolved_legacy_name?.split(/[\\/]/).pop() ?? value?.artifact_id ?? "";
  const strength = value?.strength ?? defaultStrength;
  const change = (next: number) => { if (value) onChange({ ...value, strength: next }); };
  return <div className="space-y-1.5">
    <ListGroup label={t("loras.sceneTitle")}>
      {value && <div className="space-y-2 px-4 py-3">
        <div className="flex items-center gap-2">
          <p className="min-w-0 flex-1 truncate font-mono text-sm text-fg">{name}</p>
          <IconButton size="sm" label={t("loras.remove", { name })} onClick={() => onChange(null)}><Trash2 size={icon.sm} /></IconButton>
        </div>
        <div className="flex items-center gap-3">
          <Slider className="min-w-0 flex-1" aria-label={t("loras.strength", { name })} min={0} max={2} step={0.05} value={strength} onChange={change} />
          <SliderValue value={strength} text={strength.toFixed(2)} overridden min={0} max={2} step={0.05} label={t("loras.strength", { name })} onCommit={change} />
        </div>
      </div>}
      <ListRowButton icon={value ? <RefreshCw size={icon.lg} /> : <Plus size={icon.lg} />} title={value ? settings("modelEditor.changeComponent") : t("loras.pickerTitle")} chevron={false} onClick={() => setOpen(true)} />
    </ListGroup>
    <Text variant="hint">{t("loras.sceneHint")}</Text>
    <LoraPicker
      open={open}
      onClose={() => setOpen(false)}
      title={value ? t("loras.changeTitle") : t("loras.pickerTitle")}
      library={library}
      selected={new Set(value?.unresolved_legacy_name ? [value.unresolved_legacy_name] : [])}
      onPick={(file) => {
        onChange({ artifact_id: null, unresolved_legacy_name: file.path, strength });
        setOpen(false);
      }}
      onOpenLibrary={openLibrary}
    />
  </div>;
}
