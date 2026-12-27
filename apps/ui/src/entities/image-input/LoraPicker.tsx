import { useState } from "react";
import type { UseQueryResult } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { AlertTriangle, FolderOpen, Layers } from "lucide-react";
import { EmptyState, icon, ListChoiceGroup, ListChoiceRow, ListGroup, ListRowButton, SearchField, Sheet } from "@lettuceai/crisp";
import type { InstalledLora, LoraList } from "@/api/generated/bindings";
import { FailureState } from "@/shared/ui/FailureState";
import { RowsSkeleton } from "@/shared/ui/skeletons";

const searchFrom = 8;
const keywordPreview = 4;

export function LoraPicker({ open, onClose, title, library, selected, multiple = false, finding, onPick, onOpenLibrary }: {
  open: boolean;
  onClose: () => void;
  title: string;
  library: UseQueryResult<LoraList>;
  selected: ReadonlySet<string>;
  multiple?: boolean;
  finding?: string | undefined;
  onPick: (file: InstalledLora) => void;
  onOpenLibrary: () => void;
}) {
  const { t } = useTranslation("playground");
  const [query, setQuery] = useState("");
  const [initial, setInitial] = useState(selected);
  const [wasOpen, setWasOpen] = useState(open);
  if (open !== wasOpen) {
    setWasOpen(open);
    if (open) {
      setQuery("");
      setInitial(selected);
    }
  }
  const rank = (file: InstalledLora) => file.compatibility === "incompatible" ? 2 : multiple && initial.has(file.path) ? 1 : 0;
  const files = library.data?.loras ?? [];
  const needle = query.trim().toLocaleLowerCase();
  const shown = files
    .filter((file) => !needle || [file.filename, file.architecture, ...file.keywords].some((text) => text?.toLocaleLowerCase().includes(needle)))
    .sort((a, b) => rank(a) - rank(b));
  const describe = (file: InstalledLora) => {
    if (finding === file.path) return <span role="status">{t("loras.finding")}</span>;
    const detail = file.compatibility === "incompatible" ? t("loras.incompatible") : file.keywords.slice(0, keywordPreview).join(", ");
    return [file.architecture ?? t("loras.unknownBase"), detail].filter(Boolean).join(" · ");
  };
  const rows = shown.map((file) => {
    const on = selected.has(file.path);
    const incompatible = file.compatibility === "incompatible";
    return <ListChoiceRow
      key={file.path}
      selected={on}
      indicator={multiple ? "checkbox" : "radio"}
      icon={<Layers size={icon.lg} />}
      title={file.filename}
      description={describe(file)}
      trailing={incompatible ? <AlertTriangle size={icon.md} className="text-danger" /> : undefined}
      disabled={(incompatible && !on) || finding !== undefined}
      onClick={() => onPick(file)}
    />;
  });
  return <Sheet open={open} onClose={onClose} placement="auto" size="md" title={title}>
    <div className="space-y-5">
      <ListGroup>
        <ListRowButton icon={<FolderOpen size={icon.lg} />} title={t("loras.openLibrary")} description={t("loras.libraryDescription")} onClick={() => { onClose(); onOpenLibrary(); }} />
      </ListGroup>
      {library.isError ? <FailureState size="sm" error={library.error} onRetry={() => void library.refetch()} />
        : library.isPending ? <RowsSkeleton icon={false} />
        : files.length === 0 ? <EmptyState size="sm" title={t("loras.none")} />
        : <div className="space-y-3">
          {files.length > searchFrom && <SearchField value={query} onChange={setQuery} placeholder={t("loras.search")} aria-label={t("loras.search")} />}
          {shown.length === 0 ? <EmptyState size="sm" title={t("loras.noMatches")} />
            : multiple ? <ListGroup>{rows}</ListGroup>
            : <ListChoiceGroup aria-label={title}>{rows}</ListChoiceGroup>}
        </div>}
    </div>
  </Sheet>;
}
