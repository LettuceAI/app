import { useState, type KeyboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { History, ImageUp, Sparkles, X } from "lucide-react";
import { Button, Field, icon, Slider, Text, Textarea, toast } from "@lettuceai/crisp";
import { useApi } from "@/api/use-api";
import { pickImages } from "@/entities/image-input/files";
import { MaskEditor } from "@/entities/image-input/MaskEditor";
import { editorFields } from "@/entities/model/model-editor-fields";
import { InitImagePicker } from "./InitImagePicker";
import { defaultStrength, type PlaygroundAsset, type StartImage } from "./playground-data";

const strengthRange = editorFields.sdDenoisingStrength;

export function PromptPane({
  prompt,
  onPromptChange,
  negative,
  onNegativeChange,
  showNegative,
  showStartImage,
  images, maximum, required, local, onImagesChange,
  canGenerate,
  generating,
  onGenerate,
}: {
  prompt: string;
  onPromptChange: (value: string) => void;
  negative: string;
  onNegativeChange: (value: string) => void;
  showNegative: boolean;
  showStartImage: boolean;
  images: StartImage[];
  maximum: number;
  required: boolean;
  local: boolean;
  onImagesChange: (images: StartImage[]) => void;
  canGenerate: boolean;
  generating: boolean;
  onGenerate: () => void;
}) {
  const { t } = useTranslation("playground");
  const { t: settings } = useTranslation("settings");
  const api = useApi();
  const [historyOpen, setHistoryOpen] = useState(false);

  const startImage = images[0];
  const start = (...assets: PlaygroundAsset[]) => {
    const next = [...images];
    for (const asset of assets) {
      if (!next.some((image) => image.assetId === asset.asset_id)) {
        next.push({ assetId: asset.asset_id, url: asset.url, strength: defaultStrength });
      }
    }
    if (next.length > maximum) toast.info(t("prompt.imageLimit", { maximum }));
    onImagesChange(next.slice(0, maximum));
  };

  const pickFile = async () => {
    try {
      const picked = await pickImages(api, { role: "reference_image", multiple: maximum - images.length > 1 });
      start(...picked.map(({ asset }) => asset));
    } catch {
      toast.error(t("prompt.initImageFailed"));
    }
  };

  const submitShortcut = (event: KeyboardEvent) => {
    if ((event.ctrlKey || event.metaKey) && event.key === "Enter" && canGenerate) {
      event.preventDefault();
      onGenerate();
    }
  };

  return (
    <div className="flex flex-col gap-4">
      <div className="flex flex-col gap-4">
        <Field label={t("prompt.label")}>
          <Textarea
            data-tour-id="playground-prompt"
            value={prompt}
            onChange={(event) => onPromptChange(event.target.value)}
            onKeyDown={submitShortcut}
            placeholder={t("prompt.placeholder")}
            rows={8}
          />
        </Field>
        {showNegative && (
          <Field label={t("prompt.negativeLabel")}>
            <Textarea
              value={negative}
              onChange={(event) => onNegativeChange(event.target.value)}
              onKeyDown={submitShortcut}
              placeholder={t("prompt.negativePlaceholder")}
              rows={4}
            />
          </Field>
        )}
        {showStartImage && (
          <div className="space-y-1.5">
            <span className="block text-sm font-medium text-fg-2">{t("prompt.initImageLabel")}</span>
            {required && !startImage && <Text variant="hint">{settings("image.local.catalog.reference")}</Text>}
            {images.map((image, index) => (
              <div key={image.assetId} className="flex items-center gap-3 rounded-xl border border-line bg-surface-1 p-2.5">
                <img src={image.url} alt="" className="h-16 w-16 shrink-0 rounded-lg object-cover" />
                <div className="min-w-0 flex-1 space-y-1">
                  {maximum > 1 && <p className="truncate text-sm font-medium text-fg-2">{index === 0 ? t("prompt.startImage") : t("prompt.referenceImage", { number: index })}</p>}
                  {index === 0 && <Slider aria-label={t("prompt.strength")} value={image.strength} min={strengthRange.min}
                    max={strengthRange.max} step={strengthRange.step} showValue={(value) => value.toFixed(2)}
                    onChange={(strength) => onImagesChange([{ ...image, strength }, ...images.slice(1)])} />}
                  <Button size="sm" variant="ghost" leading={<X size={icon.sm} />} onClick={() => onImagesChange(images.filter((item) => item !== image))}>
                    {t("prompt.clearInitImage")}
                  </Button>
                </div>
              </div>
            ))}
            {local && images.length === 1 && startImage && <div className="flex flex-wrap gap-2"><MaskEditor key={startImage.assetId} api={api} url={startImage.url}
              value={startImage.mask} onChange={(mask) => onImagesChange([{ ...startImage, mask }])} /></div>}
            {startImage?.mask && maximum > 1 && <Text variant="hint">{t("prompt.maskLocked")}</Text>}
            {images.length < maximum && !startImage?.mask && (
              <div className="grid grid-cols-2 gap-2">
                <Button variant="secondary" size="sm" leading={<ImageUp size={icon.sm} />} onClick={() => void pickFile()}>
                  {t("prompt.pickInitImageFile")}
                </Button>
                <Button variant="secondary" size="sm" leading={<History size={icon.sm} />} onClick={() => setHistoryOpen(true)}>
                  {t("prompt.pickInitImageHistory")}
                </Button>
              </div>
            )}
          </div>
        )}
      </div>
      <InitImagePicker open={historyOpen} onClose={() => setHistoryOpen(false)} onPick={start} />
      <Button
        data-tour-id="playground-generate"
        variant="primary"
        size="lg"
        block
        loading={generating}
        disabled={!canGenerate}
        leading={generating ? undefined : <Sparkles size={icon.md} />}
        onClick={onGenerate}
      >
        {t(generating ? "prompt.generating" : "prompt.generate")}
      </Button>
      <Text variant="hint" className="text-center">{t("prompt.shortcutHint")}</Text>
    </div>
  );
}
