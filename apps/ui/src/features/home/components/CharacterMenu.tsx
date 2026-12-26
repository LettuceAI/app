import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { Copy, Download, EyeOff, History, Pencil, FileCode, Package, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Avatar, confirm, icon, ListGroup, ListRowButton, relativeTime, Sheet, toast, type Point } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import { isApiFailure } from "@/api/client";
import type { CharacterExportFormat } from "@/api/generated/bindings";
import { deleteCharacter, duplicateCharacter, exportCharacter, hideCharacter } from "../data/actions";
import { ActionMenu } from "@/shared/ui/ActionMenu";
import type { HomeCharacter } from "../data/home-characters";

const formats: readonly { format: CharacterExportFormat; icon: React.ReactNode }[] = [
  { format: "uec", icon: <Package size={icon.lg} /> },
  { format: "v3", icon: <FileCode size={icon.lg} /> },
  { format: "v2", icon: <FileCode size={icon.lg} /> },
];

/** The menu a long press or right-click opens on a home character. */
export function CharacterMenu({ api, home, point, onClose }: { api: ApiClient; home: HomeCharacter | null; point: Point | undefined; onClose: () => void }) {
  const { t, i18n } = useTranslation("home");
  const { t: common } = useTranslation("common");
  const { t: dup } = useTranslation(["settings", "characters"]);
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const services = { api, queryClient };
  const [shown, setShown] = useState<HomeCharacter | null>(home);
  const [exporting, setExporting] = useState<HomeCharacter | null>(null);
  const [busy, setBusy] = useState(false);
  if (home && home !== shown) setShown(home);

  const fail = (error: unknown) => {
    toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
  };
  const run = async (task: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    try {
      await task();
    } catch (error) {
      fail(error);
    } finally {
      setBusy(false);
    }
  };

  const character = shown?.character;
  return (
    <>
      <ActionMenu
        open={Boolean(home)}
        point={point}
        onClose={onClose}
        title={character?.name}
        description={shown?.latest ? t("lastChat", { when: relativeTime(shown.latest.updated_at, undefined, i18n.language).toLowerCase() }) : shown ? t("menu.noChats") : undefined}
        leading={character && <Avatar src={character.avatar?.url ?? null} name={character.name} size="md" />}
        groups={shown && character ? [
          { actions: [
            { id: "history", icon: <History size={icon.lg} />, title: t("menu.history"), description: t("menu.historyBody"), chevron: true, disabled: busy, run: () => void navigate({ to: "/characters/$characterId/history", params: { characterId: character.id } }) },
            { id: "edit", icon: <Pencil size={icon.lg} />, title: t("menu.edit"), disabled: busy, run: () => void navigate({ to: "/characters/$characterId/edit", params: { characterId: character.id }, state: { entityName: character.name } }) },
            { id: "duplicate", icon: <Copy size={icon.lg} />, title: dup("manage.duplicate"), description: dup("models.duplicateHint"), disabled: busy, run: () => void run(async () => {
              const copy = await duplicateCharacter(services, character);
              toast.success(dup("characters:edit.duplicated", { name: copy.name }));
            }) },
            { id: "export", icon: <Download size={icon.lg} />, title: t("menu.export"), description: t("menu.exportBody"), chevron: true, run: () => setExporting(shown) },
          ] },
          { actions: [
            ...(shown.latest ? [{ id: "hide", icon: <EyeOff size={icon.lg} />, title: t("menu.hide"), description: t("menu.hideBody"), disabled: busy, run: () => { const latest = shown.latest; if (latest) void run(() => hideCharacter(services, latest)); } }] : []),
            { id: "delete", icon: <Trash2 size={icon.lg} />, title: t("menu.delete"), danger: true, disabled: busy, run: () => void (async () => {
              const sure = await confirm({ title: t("menu.deleteTitle", { name: character.name }), message: t("menu.deleteBody"), confirmLabel: t("menu.delete"), cancelLabel: common("actions.cancel"), destructive: true });
              if (sure) await run(() => deleteCharacter(services, character));
            })() },
          ] },
        ] : []}
      />
      <Sheet open={Boolean(exporting)} onClose={() => setExporting(null)} size="sm" title={t("export.title")} description={t("export.body")}>
        <ListGroup className="mb-1">
          {formats.map(({ format, icon: glyph }) => (
            <ListRowButton
              key={format}
              icon={glyph}
              title={t(`export.${format}.title`)}
              description={t(`export.${format}.body`)}
              chevron={false}
              disabled={busy}
              onClick={() => {
                const target = exporting;
                if (!target) return;
                void run(async () => {
                  const result = await exportCharacter(services, target.character, format);
                  if (!result) return;
                  setExporting(null);
                  toast.success(t("export.done", { name: result.suggested_name }));
                });
              }}
            />
          ))}
        </ListGroup>
      </Sheet>
    </>
  );
}
