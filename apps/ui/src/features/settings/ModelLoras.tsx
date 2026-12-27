import { useEffect, useRef, useState } from "react";
import { AlertTriangle, Check, FolderOpen, Layers, Plus, Tags, Trash2 } from "lucide-react";
import { useMutation } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Button, EmptyState, Field, icon, IconButton, ListGroup, ListRow, ListRowButton, Sheet, Slider, Switch, Textarea } from "@lettuceai/crisp";
import type { InstalledLora, LoraKeywordDiscovery } from "@/api/generated/bindings";
import { writeField, type ModelConfig, type ModelLora } from "@/entities/model/model-config";
import { FailureState } from "@/shared/ui/FailureState";
import { RowsSkeleton } from "@/shared/ui/skeletons";
import { SliderValue } from "@/shared/ui/SliderValue";
import { useSettingsApi } from "./data";
import type { useModelLoras } from "./use-model-loras";

const defaultMultiplier = 0.8;
const keywordPreview = 4;
const maxKeywords = 32;
const fileName = (path: string) => path.split(/[\\/]/).at(-1) || path;

function parseKeywords(text: string) {
  const words = new Map<string, string>();
  for (const part of text.split(/[\n,;]+/)) {
    const word = part.trim();
    if (word && !words.has(word.toLowerCase())) words.set(word.toLowerCase(), word);
  }
  return [...words.values()].slice(0, maxKeywords);
}

export function ModelLoras({ config, onChange, editor, onOpenLibrary }: {
  config: ModelConfig;
  onChange: (value: ModelConfig) => void;
  editor: ReturnType<typeof useModelLoras>;
  onOpenLibrary: () => void;
}) {
  const { t } = useTranslation("settings");
  const { t: playground } = useTranslation("playground");
  const { list, loras, files, checking, setEditing, needsKeywords, needsDiscovery, remember, findKeywords, markChecked } = editor;
  const [picking, setPicking] = useState(false);
  const watcher = useRef<AbortController | null>(null);
  useEffect(() => () => watcher.current?.abort(), []);
  const set = (values: ModelLora[]) => onChange(writeField(config, "chat", "sd", "base_loras", values));
  const discover = useMutation({
    mutationFn: async (file: InstalledLora) => {
      if (!needsDiscovery(file)) return null;
      const controller = new AbortController();
      watcher.current = controller;
      return findKeywords(file.path, controller.signal);
    },
  });
  const add = (file: InstalledLora, result?: LoraKeywordDiscovery | null) => {
    markChecked(file.path);
    if (result) remember(file.path, result);
    if ((result?.compatibility ?? file.compatibility) === "incompatible") return;
    const keywords = result?.keywords ?? file.keywords;
    set([...loras, { path: file.path, multiplier: defaultMultiplier, keywords, is_high_noise: false }]);
    setPicking(false);
    if (!keywords.length && (result?.source ?? file.keyword_source) === "none") setEditing(file.path);
  };
  const closePicker = () => {
    watcher.current?.abort();
    discover.reset();
    setPicking(false);
  };
  const architecture = (file: InstalledLora) => file.architecture ?? t("image.local.lora.unknownBase");
  const status = (lora: ModelLora, file: InstalledLora | undefined): { text: string; tone?: "danger" | "busy" } => {
    if (checking === lora.path) return { text: t("modelEditor.loraFinding"), tone: "busy" };
    if (list.data && !file) return { text: t("modelEditor.loraFileMissing"), tone: "danger" };
    if (file?.compatibility === "incompatible") return { text: `${architecture(file)} · ${playground("loras.incompatible")}`, tone: "danger" };
    if (needsKeywords(lora, file)) return { text: t("modelEditor.loraRequired"), tone: "danger" };
    const extra = lora.keywords.length - keywordPreview;
    const keywords = lora.keywords.length
      ? t(extra > 0 ? "image.local.lora.addsMore" : "image.local.lora.adds", { words: lora.keywords.slice(0, keywordPreview).join(", "), count: extra })
      : t(file?.keyword_source === "manual" ? "image.local.lora.alwaysActive" : "image.local.lora.noKeywords");
    return { text: file ? `${architecture(file)} · ${keywords}` : keywords };
  };
  const library = list.data?.loras ?? [];
  const chosen = new Set(loras.map((lora) => lora.path));

  return <>
    {list.isError && <FailureState error={list.error} onRetry={() => void list.refetch()} />}
    <ListGroup>
      {loras.length === 0 && <ListRow title={t("modelEditor.noLoras")} />}
      {loras.map((lora, index) => {
        const name = fileName(lora.path);
        const file = files.get(lora.path);
        const { text, tone } = status(lora, file);
        const strength = lora.multiplier ?? 1;
        const change = (multiplier: number) => set(loras.map((item, i) => i === index ? { ...item, multiplier } : item));
        return <div key={lora.path + index} className="space-y-2 px-4 py-3">
          <div className="flex items-start gap-2">
            <div className="min-w-0 flex-1">
              <p className="truncate font-mono text-sm text-fg">{name}</p>
              <p role={tone === "danger" ? "alert" : tone === "busy" ? "status" : undefined} className={`text-xs ${tone === "danger" ? "text-danger" : "text-fg-3"}`}>{text}</p>
            </div>
            {file && <IconButton size="sm" label={t("image.local.lora.keywords")} disabled={checking === lora.path} onClick={() => setEditing(lora.path)}><Tags size={icon.sm} /></IconButton>}
            <IconButton size="sm" label={t("modelEditor.removeLora", { name })} onClick={() => set(loras.filter((_, i) => i !== index))}><Trash2 size={icon.sm} /></IconButton>
          </div>
          <div className="flex items-center gap-3">
            <Slider aria-label={t("modelEditor.strength", { name })} value={strength} min={0} max={2} step={0.05} onChange={change} className="min-w-0 flex-1" />
            <SliderValue value={strength} text={strength.toFixed(2)} overridden min={0} max={2} step={0.05} label={t("modelEditor.valueLabel", { field: t("modelEditor.strength", { name }) })} onCommit={change} />
          </div>
        </div>;
      })}
      <ListRowButton icon={<Plus size={icon.lg} />} title={t("modelEditor.addLora")} chevron={false} onClick={() => setPicking(true)} />
    </ListGroup>
    <Sheet open={picking} onClose={closePicker} placement="auto" size="md" title={t("modelEditor.addLora")}>
      <div className="space-y-5">
        <ListGroup>
          <ListRowButton icon={<FolderOpen size={icon.lg} />} title={playground("loras.openLibrary")} description={playground("loras.libraryDescription")} onClick={() => { closePicker(); onOpenLibrary(); }} />
        </ListGroup>
        {list.isError ? <FailureState size="sm" error={list.error} onRetry={() => void list.refetch()} />
          : list.isPending ? <RowsSkeleton icon={false} />
          : library.length === 0 ? <EmptyState size="sm" title={t("image.local.lora.empty")} />
          : <ListGroup>{library.map((file) => {
            const on = chosen.has(file.path);
            const incompatible = file.compatibility === "incompatible";
            const finding = discover.isPending && discover.variables.path === file.path;
            return <ListRowButton key={file.path} icon={<Layers size={icon.lg} />} title={file.filename} chevron={false}
              description={finding ? <span role="status">{t("modelEditor.loraFinding")}</span> : incompatible ? `${architecture(file)} · ${playground("loras.incompatible")}` : architecture(file)}
              trailing={on ? <Check size={icon.md} className="text-accent" /> : incompatible ? <AlertTriangle size={icon.md} className="text-danger" /> : undefined}
              disabled={on || incompatible || (discover.isPending && !finding)}
              onClick={() => { if (!discover.isPending) discover.mutate(file, { onSuccess: (result) => add(file, result), onError: () => add(file) }); }} />;
          })}</ListGroup>}
      </div>
    </Sheet>
    <LoraKeywordSheet editor={editor} onSaved={(path, keywords) => set(loras.map((item) => item.path === path ? { ...item, keywords } : item))} />
  </>;
}

function LoraKeywordSheet({ editor, onSaved }: { editor: ReturnType<typeof useModelLoras>; onSaved: (path: string, keywords: string[]) => void }) {
  const { t } = useTranslation("settings");
  const api = useSettingsApi();
  const { editing, setEditing, loras, files, profileId, remember } = editor;
  const [opened, setOpened] = useState<string | null>(null);
  const [name, setName] = useState("");
  const [draft, setDraft] = useState("");
  const [always, setAlways] = useState(false);
  if (opened !== editing) {
    setOpened(editing);
    if (editing !== null) {
      const current = loras.find((lora) => lora.path === editing)?.keywords ?? [];
      setName(fileName(editing));
      setDraft(current.join("\n"));
      setAlways(!current.length && files.get(editing)?.keyword_source === "manual");
    }
  }
  const save = useMutation({
    mutationFn: (request: { path: string; keywords: string[] }) => api.call("lorasUpdateKeywords", { ...request, profile_id: profileId }),
    onSuccess: (result, { path }) => remember(path, result),
  });
  const close = () => { save.reset(); setEditing(null); };
  const keywords = always ? [] : parseKeywords(draft);
  const commit = () => {
    if (editing === null) return;
    save.mutate({ path: editing, keywords }, { onSuccess: (result) => {
      onSaved(editing, result.keywords);
      setEditing(null);
    } });
  };
  return <Sheet open={editing !== null} placement="auto" size="md" title={name} description={t("modelEditor.loraShared")} dismissible={!save.isPending} onClose={close}
    footer={<div className="flex justify-end gap-2">
      <Button variant="ghost" disabled={save.isPending} onClick={close}>{t("manage.cancel")}</Button>
      <Button loading={save.isPending} disabled={!always && !keywords.length} onClick={commit}>{t("manage.save")}</Button>
    </div>}>
    <div className="space-y-5">
      <Field label={t("image.local.lora.alwaysActive")} hint={t("modelEditor.loraAlwaysHint")} inline>
        <Switch aria-label={t("image.local.lora.alwaysActive")} checked={always} disabled={save.isPending} onChange={setAlways} />
      </Field>
      <Field label={t("image.local.lora.triggerWords")} hint={t("modelEditor.loraFormat")}>
        <Textarea aria-label={t("image.local.lora.keywords")} rows={5} value={draft} disabled={always || save.isPending} onChange={(event) => setDraft(event.target.value)} />
      </Field>
      {save.isError && <FailureState error={save.error} size="sm" />}
    </div>
  </Sheet>;
}
