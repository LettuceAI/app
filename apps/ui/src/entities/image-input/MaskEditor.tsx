import { useEffect, useRef, useState, type PointerEvent } from "react";
import { useTranslation } from "react-i18next";
import { Brush, Undo2 } from "lucide-react";
import { Button, confirm, icon, IconButton, Segmented, Sheet, Slider, toast } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import { ingestImage } from "./files";

interface MaskStroke { erase: boolean; width: number; points: [number, number][] }
export interface PaintedMask { assetId: string; width: number; height: number; strokes: readonly MaskStroke[] }
type Tool = "paint" | "erase";

function drawStroke(layer: HTMLCanvasElement, stroke: MaskStroke, from = 0) {
  const brush = layer.getContext("2d");
  const first = stroke.points[from];
  if (!brush || !first) return;
  brush.globalCompositeOperation = stroke.erase ? "destination-out" : "source-over";
  brush.lineCap = "round";
  brush.lineJoin = "round";
  brush.lineWidth = stroke.width;
  brush.strokeStyle = getComputedStyle(layer).color;
  brush.beginPath();
  brush.moveTo(...first);
  brush.lineTo(...first);
  for (const point of stroke.points.slice(from + 1)) brush.lineTo(...point);
  brush.stroke();
}

function redraw(layer: HTMLCanvasElement | null, strokes: readonly MaskStroke[]) {
  if (!layer) return;
  layer.getContext("2d")?.clearRect(0, 0, layer.width, layer.height);
  for (const stroke of strokes) drawStroke(layer, stroke);
}

function maskImage(layer: HTMLCanvasElement): string {
  const mask = document.createElement("canvas");
  mask.width = layer.width;
  mask.height = layer.height;
  const context = mask.getContext("2d");
  if (!context) throw new Error("Canvas unavailable");
  context.drawImage(layer, 0, 0);
  context.globalCompositeOperation = "source-in";
  context.fillStyle = "white";
  context.fillRect(0, 0, mask.width, mask.height);
  context.globalCompositeOperation = "destination-over";
  context.fillStyle = "black";
  context.fillRect(0, 0, mask.width, mask.height);
  return mask.toDataURL("image/png");
}

export function MaskOverlay({ mask }: { mask: PaintedMask }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  useEffect(() => redraw(canvas.current, mask.strokes), [mask]);
  return <canvas ref={canvas} width={mask.width} height={mask.height} aria-hidden="true" className="pointer-events-none absolute inset-0 size-full object-cover text-danger opacity-60" />;
}

export function MaskEditor({ api, url, value, onChange, compact = false, disabled = false }: {
  api: ApiClient;
  url: string;
  value: PaintedMask | undefined;
  onChange: (mask: PaintedMask | undefined) => void;
  compact?: boolean;
  disabled?: boolean;
}) {
  const { t } = useTranslation("playground");
  const { t: settings } = useTranslation("settings");
  const [open, setOpen] = useState(false);
  const [tool, setTool] = useState<Tool>("paint");
  const [size, setSize] = useState(8);
  const [strokes, setStrokes] = useState<readonly MaskStroke[]>([]);
  const [saving, setSaving] = useState(false);
  const canvas = useRef<HTMLCanvasElement>(null);
  const active = useRef<{ pointer: number; stroke: MaskStroke } | null>(null);
  const painted = strokes.some((stroke) => !stroke.erase);
  const changed = strokes !== (value?.strokes ?? strokes) || (!value && strokes.length > 0);

  const show = () => {
    active.current = null;
    setStrokes(value?.strokes ?? []);
    setTool("paint");
    setOpen(true);
  };
  const replace = (next: readonly MaskStroke[]) => {
    active.current = null;
    setStrokes(next);
    redraw(canvas.current, next);
  };
  const paint = (event: PointerEvent<HTMLCanvasElement>) => {
    const layer = event.currentTarget;
    if (saving) return;
    const bounds = layer.getBoundingClientRect();
    const point: [number, number] = [
      (event.clientX - bounds.left) * layer.width / bounds.width,
      (event.clientY - bounds.top) * layer.height / bounds.height,
    ];
    if (event.type === "pointerdown" && !active.current) {
      layer.setPointerCapture(event.pointerId);
      const stroke: MaskStroke = { erase: tool === "erase", width: Math.max(1, Math.min(layer.width, layer.height) * size / 100), points: [point] };
      active.current = { pointer: event.pointerId, stroke };
      setStrokes((current) => [...current, stroke]);
      drawStroke(layer, stroke);
      return;
    }
    if (active.current?.pointer !== event.pointerId) return;
    const { stroke } = active.current;
    stroke.points.push(point);
    drawStroke(layer, stroke, stroke.points.length - 2);
  };
  const close = async () => {
    if (changed && !await confirm({
      title: settings("modelEditor.leaveTitle"), message: settings("modelEditor.leaveBody"),
      confirmLabel: settings("modelEditor.discard"), cancelLabel: settings("manage.cancel"),
    })) return;
    setOpen(false);
  };
  const save = async () => {
    const layer = canvas.current;
    if (!layer) return;
    if (!painted) {
      onChange(undefined);
      setOpen(false);
      return;
    }
    setSaving(true);
    try {
      const asset = await ingestImage(api, { uri: maskImage(layer) }, "reference_image");
      onChange({ assetId: asset.asset_id, width: layer.width, height: layer.height, strokes });
      setOpen(false);
    } catch {
      toast.error(t("prompt.initImageFailed"));
    } finally {
      setSaving(false);
    }
  };
  const label = t(value ? "prompt.maskEdit" : "prompt.mask");
  const locked = saving || strokes.length === 0;

  return <>
    {compact
      ? <IconButton size="lg" variant="secondary" label={label} title={label} active={Boolean(value)} disabled={disabled} onClick={show}><Brush size={icon.md} /></IconButton>
      : <Button size="sm" variant="secondary" disabled={disabled} onClick={show}>{label}</Button>}
    {value && !compact && <Button size="sm" variant="ghost" onClick={() => onChange(undefined)}>{t("prompt.removeMask")}</Button>}
    <Sheet open={open} placement="auto" size="lg" title={t("prompt.mask")} dismissible={!saving} onClose={() => void close()}
      footer={<div className="flex justify-end gap-2">
        <Button variant="ghost" disabled={saving} onClick={() => void close()}>{settings("manage.cancel")}</Button>
        <Button variant="primary" disabled={!changed || (!painted && !value)} loading={saving} onClick={() => void save()}>{settings("manage.save")}</Button>
      </div>}>
      <div className="space-y-4">
        <div className="flex items-center gap-2">
          <Segmented<Tool> size="sm" className="min-w-0 flex-1" block aria-label={t("prompt.mask")} value={tool} onChange={setTool}
            options={[{ value: "paint", label: t("prompt.maskPaint") }, { value: "erase", label: t("prompt.maskErase") }]} />
          <IconButton size="sm" label={t("prompt.maskUndo")} disabled={locked} onClick={() => replace(strokes.slice(0, -1))}><Undo2 size={icon.sm} /></IconButton>
          <Button size="sm" variant="ghost" disabled={locked} onClick={() => replace([])}>{settings("modelEditor.reset")}</Button>
        </div>
        <div className="flex items-center gap-3">
          <span className="shrink-0 text-sm text-fg-2">{t("prompt.brush")}</span>
          <Slider className="min-w-0 flex-1" aria-label={t("prompt.brush")} value={size} min={1} max={40} step={1} onChange={setSize} showValue={(current) => `${current}%`} />
        </div>
        <div className="relative mx-auto w-fit max-w-full overflow-hidden rounded-lg border border-line">
          <img src={url} alt="" draggable={false} className="block max-h-[60dvh] max-w-full" onLoad={({ currentTarget }) => {
            if (!canvas.current) return;
            canvas.current.width = currentTarget.naturalWidth;
            canvas.current.height = currentTarget.naturalHeight;
            redraw(canvas.current, strokes);
          }} />
          <canvas ref={canvas} aria-label={t("prompt.mask")} className="absolute inset-0 h-full w-full cursor-crosshair touch-none text-danger opacity-60"
            onPointerDown={paint} onPointerMove={paint} onLostPointerCapture={() => { active.current = null; }} />
        </div>
      </div>
    </Sheet>
  </>;
}
