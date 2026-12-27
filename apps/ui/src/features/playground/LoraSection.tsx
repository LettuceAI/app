import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Plus, Trash2 } from "lucide-react";
import { icon, IconButton, ListGroup, ListRow, ListRowButton, Slider } from "@lettuceai/crisp";
import type { InstalledLora } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { useApi } from "@/api/use-api";
import type { ModelChoice } from "@/entities/model";
import { LoraPicker, useOpenLoraLibrary } from "@/entities/image-input";
import { parseModelConfig } from "@/entities/model/model-config";
import { SliderValue } from "@/shared/ui/SliderValue";
import type { PlaygroundDraft } from "./playground-data";

const defaultMultiplier = 0.8;
const fileName = (path: string) => path.split(/[\\/]/).at(-1) || path;

export function LoraSection({ choice, draft, update }: {
  choice: ModelChoice;
  draft: PlaygroundDraft;
  update: (patch: Partial<PlaygroundDraft>) => void;
}) {
  const { t } = useTranslation("playground");
  const api = useApi();
  const openLibrary = useOpenLoraLibrary();
  const [picking, setPicking] = useState(false);
  const profileId = parseModelConfig(choice.model.config).stable_diffusion.cpp?.profile_id ?? null;
  const library = useQuery({
    queryKey: [...queryKeys.loras.all, profileId],
    queryFn: () => api.call("lorasList", { profile_id: profileId }),
  });
  const files = library.data?.loras ?? [];
  const selected = draft.loras;
  const chosen = new Set(selected.map((lora) => lora.path));
  const architecture = (file: InstalledLora | undefined) => file?.architecture ?? t("loras.unknownBase");

  const toggle = (file: InstalledLora) => update({
    loras: chosen.has(file.path)
      ? selected.filter((item) => item.path !== file.path)
      : [...selected, { path: file.path, multiplier: defaultMultiplier, keywords: file.keywords }],
  });

  return (
    <>
      <ListGroup data-tour-id="playground-loras" label={t("loras.title")}>
        {selected.length === 0 && <ListRow title={t("loras.empty")} />}
        {selected.map((lora) => {
          const file = files.find((candidate) => candidate.path === lora.path);
          const name = fileName(lora.path);
          const strength = lora.multiplier ?? defaultMultiplier;
          const change = (multiplier: number) => update({ loras: selected.map((item) => (item.path === lora.path ? { ...item, multiplier } : item)) });
          return (
            <div key={lora.path} className="space-y-2 px-4 py-3">
              <div className="flex items-start gap-2">
                <div className="min-w-0 flex-1">
                  <p className="truncate font-mono text-sm text-fg">{name}</p>
                  {file && <p className="text-xs text-fg-3">{architecture(file)}</p>}
                </div>
                <IconButton size="sm" label={t("loras.remove", { name })} onClick={() => update({ loras: selected.filter((item) => item.path !== lora.path) })}>
                  <Trash2 size={icon.sm} />
                </IconButton>
              </div>
              <div className="flex items-center gap-3">
                <Slider aria-label={t("loras.strength", { name })} value={strength} min={0} max={2} step={0.05} onChange={change} className="min-w-0 flex-1" />
                <SliderValue value={strength} text={strength.toFixed(2)} overridden min={0} max={2} step={0.05} label={t("loras.strength", { name })} onCommit={change} />
              </div>
            </div>
          );
        })}
        <ListRowButton icon={<Plus size={icon.lg} />} title={t("loras.add")} chevron={false} onClick={() => setPicking(true)} />
      </ListGroup>

      <LoraPicker multiple open={picking} onClose={() => setPicking(false)} title={t("loras.pickerTitle")} library={library} selected={chosen} onPick={toggle} onOpenLibrary={openLibrary} />
    </>
  );
}
