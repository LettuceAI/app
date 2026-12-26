import { useState } from "react";
import { useNavigate } from "@tanstack/react-router";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { BookOpen, Copy, Download, MessageSquarePlus, Pencil, Radar, Trash2, UserCheck, Wand2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Avatar, Button, icon, Sheet, toast, type Point } from "@lettuceai/crisp";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { LorebookExportFormat, PersonaDefaultView } from "@/api/generated/bindings";
import { useChatNavigation } from "@/features/conversations";
import { useCreatorStart } from "@/features/creator";
import { FailureState } from "@/shared/ui/FailureState";
import { duplicateCharacter } from "@/features/characters";
import { ActionMenu, type MenuAction } from "@/shared/ui/ActionMenu";
import { deleteEntry, exportEntry, refreshLibrary } from "./data/actions";
import { entryQuery, type Entry } from "./data/queries";
import { LorebookExportSheet } from "./lorebook-editor/LorebookExportSheet";

export function EntryMenu({
  api,
  entry,
  defaultPersona,
  open,
  point,
  onClose,
}: {
  api: ApiClient;
  entry: Entry;
  defaultPersona?: PersonaDefaultView | undefined;
  open: boolean;
  point?: Point;
  onClose: () => void;
}) {
  const { t } = useTranslation("library");
  const { t: common } = useTranslation();
  const { t: dup } = useTranslation(["settings", "characters"]);
  const queryClient = useQueryClient();
  const detail = useQuery({ ...entryQuery(api, entry), enabled: open });
  const [mode, setMode] = useState<"menu" | "delete">("menu");
  const [choosing, setChoosing] = useState(false);
  const [operationId] = useState(() => crypto.randomUUID());
  const chats = useChatNavigation();
  const navigate = useNavigate();
  const creator = useCreatorStart(api);
  const { t: ai } = useTranslation("creator");
  const mutation = useMutation({
    mutationFn: async (action: "delete" | "duplicate" | "export" | "default" | LorebookExportFormat) => {
      if (action === "export" || action === "uec" || action === "world_info") {
        const result = await exportEntry(api, entry, action === "export" ? undefined : action);
        if (!result) return false;
        if (result.warnings.length)
          toast.warning(t("toast.warnings", { count: result.warnings.length }));
        else toast.success(t("toast.exported"));
      } else if (action === "duplicate" && entry.kind === "character") {
        const copy = await duplicateCharacter(api, entry.id);
        toast.success(dup("characters:edit.duplicated", { name: copy.name }));
      } else if (action === "duplicate" && entry.kind === "lorebook") {
        const copy = await api.call("lorebookDuplicate", {
          lorebook_id: entry.id,
          client_operation_id: crypto.randomUUID(),
        });
        toast.success(dup("characters:edit.duplicated", { name: copy.lorebook.name }));
      } else if (action === "duplicate" && entry.kind === "persona") {
        const copy = await api.call("personaDuplicate", {
          persona_id: entry.id,
          client_operation_id: crypto.randomUUID(),
        });
        toast.success(dup("characters:edit.duplicated", { name: copy.draft.title }));
      } else if (action === "delete" && detail.data) {
        await deleteEntry(api, detail.data, operationId);
        toast.success(t("toast.deleted", { name: entry.name }));
      } else if (action === "default" && defaultPersona) {
        await api.call("personaDefaultSet", {
          persona_id: entry.id,
          expected_revision: defaultPersona.revision,
          client_operation_id: operationId,
        });
        toast.success(t("toast.default", { name: entry.name }));
      } else return false;
      return true;
    },
    onSettled: () => setChoosing(false),
    onError: (error) => {
      if (point) toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
    },
    onSuccess: (done) => {
      if (done) {
        onClose();
        void refreshLibrary(queryClient);
      }
    },
  });
  const busy = mutation.isPending;
  const intro = detail.data?.kind === "persona" ? detail.data.view.draft.intro?.trim() : null;
  const ready = Boolean(detail.data) && !detail.isError;
  const replace = !point;
  const close = () => {
    if (!busy) onClose();
  };
  const alert = mutation.isError && (
    <p role="alert" className="mt-3 text-sm text-danger">
      {common(`errors.code.${isApiFailure(mutation.error) ? mutation.error.code : "internal"}`)}
    </p>
  );
  const edit = () => {
    if (entry.kind === "character") void navigate({ to: "/characters/$characterId/edit", params: { characterId: entry.id }, state: { entityName: entry.name }, replace });
    else if (entry.kind === "persona") void navigate({ to: "/personas/$personaId/edit", params: { personaId: entry.id }, state: { entityName: entry.name }, replace });
    else void navigate({ to: "/library/lorebooks/$lorebookId", params: { lorebookId: entry.id }, state: { entityName: entry.name }, replace });
  };
  const kind = entry.kind;
  const actions: MenuAction[] = [
    ...(kind === "character" || kind === "persona" ? [{ id: "ai", icon: <Wand2 size={icon.lg} />, title: ai("editWithAi"), description: ai("editWithAiBody"), chevron: true, keepOpen: !point, disabled: busy || creator.pending, run: () => creator.start({ kind, targetId: entry.id, replace }) }] : []),
    ...(entry.kind === "character" ? [{ id: "start", icon: <MessageSquarePlus size={icon.lg} />, tone: "accent" as const, title: t("menu.start"), disabled: busy, run: () => void chats.openCharacter(entry.id, null) }] : []),
    { id: "edit", icon: <Pencil size={icon.lg} />, title: t(`menu.edit_${entry.kind}`), description: detail.data?.kind === "lorebook" ? t("entries", { count: detail.data.view.entries.length }) : undefined, chevron: true, keepOpen: !point, disabled: busy, run: edit },
    ...(entry.kind === "lorebook" ? [{ id: "preview", icon: <Radar size={icon.lg} />, title: t("triggerPreview"), chevron: true, keepOpen: !point, disabled: busy || !ready, run: () => void navigate({ to: "/library/lorebooks/$lorebookId/preview", params: { lorebookId: entry.id }, state: { entityName: entry.name }, replace }) }] : []),
    ...(entry.kind === "persona" && !entry.isDefault ? [{ id: "default", icon: <UserCheck size={icon.lg} />, title: t("menu.default"), description: t("menu.defaultHint"), keepOpen: !point, disabled: busy || !defaultPersona, run: () => mutation.mutate("default") }] : []),
    { id: "duplicate", icon: <Copy size={icon.lg} />, title: dup("manage.duplicate"), description: dup("models.duplicateHint"), keepOpen: !point, disabled: busy, run: () => mutation.mutate("duplicate") },
    { id: "export", icon: <Download size={icon.lg} />, title: t("menu.export"), description: t(`menu.export_${entry.kind}`), keepOpen: !point || entry.kind === "lorebook", disabled: busy, run: () => (entry.kind === "lorebook" ? setChoosing(true) : mutation.mutate("export")) },
  ];
  return (
    <>
      <ActionMenu
        open={open && mode === "menu" && !(point && choosing)}
        point={point}
        onClose={close}
        title={entry.name}
        description={entry.kind === "persona" && entry.isDefault ? t("defaultPersona") : t(`kinds.${entry.kind}`)}
        leading={entry.kind === "lorebook" ? (
          <span className="flex h-10 w-10 items-center justify-center rounded-xl border border-line bg-fill-2 text-warning">
            <BookOpen size={icon.md} />
          </span>
        ) : (
          <Avatar src={entry.image} name={entry.name} size="md" />
        )}
        groups={[
          { actions },
          { actions: [{ id: "delete", icon: <Trash2 size={icon.lg} />, title: t(`menu.delete_${entry.kind}`), danger: true, keepOpen: true, disabled: busy || !ready, run: () => setMode("delete") }] },
        ]}
      >
        {intro && <p className="whitespace-pre-wrap break-words text-sm text-fg-2">{intro}</p>}
        {detail.isError && <FailureState error={detail.error} onRetry={() => void detail.refetch()} size="sm" />}
        {alert}
      </ActionMenu>
      <Sheet
        open={open && mode === "delete"}
        onClose={close}
        size="sm"
        title={t("delete.title", { name: entry.name })}
        footer={
          <div className="flex gap-2">
            <Button variant="secondary" className="flex-1" disabled={busy} onClick={onClose}>
              {t("edit.cancel")}
            </Button>
            <Button variant="danger" className="flex-1" loading={busy} disabled={busy || !ready} onClick={() => mutation.mutate("delete")}>
              {t("delete.confirm")}
            </Button>
          </div>
        }
      >
        <p className="text-base text-fg-2">{t(`delete.${entry.kind}`)}</p>
        {alert}
      </Sheet>
      <LorebookExportSheet
        open={open && choosing}
        busy={busy}
        onClose={() => {
          setChoosing(false);
          if (point) onClose();
        }}
        onChoose={(format) => mutation.mutate(format)}
      />
    </>
  );
}
