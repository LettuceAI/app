import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { Pencil, Settings2, Trash2, UserPen, Users } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Avatar, Button, confirm, icon, Input, relativeTime, Sheet, toast, type Point } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import { isApiFailure } from "@/api/client";
import type { CharacterSummary, ConversationSummary } from "@/api/generated/bindings";
import { ActionMenu } from "@/shared/ui/ActionMenu";
import { deleteChat, renameChat } from "../data/actions";

export interface ChatMenuTarget {
  chat: ConversationSummary;
  character: CharacterSummary | null;
  point?: Point | undefined;
}

/** The menu a long press or right-click opens on a chat: open its settings or its character or group, rename it or delete it. */
export function ChatMenu({ api, target, onClose }: { api: ApiClient; target: ChatMenuTarget | null; onClose: () => void }) {
  const { t, i18n } = useTranslation("home");
  const { t: common } = useTranslation("common");
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const services = { api, queryClient };
  const [shown, setShown] = useState<ChatMenuTarget | null>(target);
  const [renaming, setRenaming] = useState<ChatMenuTarget | null>(null);
  const [title, setTitle] = useState("");
  const [busy, setBusy] = useState(false);
  if (target && target !== shown) setShown(target);

  const run = async (task: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    try {
      await task();
    } catch (error) {
      toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
    } finally {
      setBusy(false);
    }
  };

  const name = shown ? (shown.character?.name ?? shown.chat.title) : "";
  const save = () => {
    const current = renaming;
    if (!current || !title.trim()) return;
    void run(async () => {
      await renameChat(services, current.chat, title);
      setRenaming(null);
    });
  };

  return (
    <>
      <ActionMenu
        open={Boolean(target)}
        point={shown?.point}
        onClose={onClose}
        title={shown?.chat.title}
        description={shown && `${name} · ${relativeTime(shown.chat.updated_at, undefined, i18n.language).toLowerCase()}`}
        leading={shown && <Avatar src={shown.character?.avatar?.url ?? shown.chat.avatars[0]?.url ?? null} name={name} size="md" />}
        groups={shown ? [
          { actions: [
            { id: "chat", icon: <Settings2 size={icon.lg} />, title: t("chatMenu.editChat"), chevron: true, run: () => void navigate({ to: "/chat/$conversationId", params: { conversationId: shown.chat.id }, search: { panel: "settings" } }) },
            shown.chat.source.type === "direct"
              ? { id: "character", icon: <UserPen size={icon.lg} />, title: t("chatMenu.editCharacter"), chevron: true, run: () => { const source = shown.chat.source; if (source.type === "direct") void navigate({ to: "/characters/$characterId/edit", params: { characterId: source.character_id }, state: { entityName: shown.character?.name } }); } }
              : { id: "group", icon: <Users size={icon.lg} />, title: t("chatMenu.editGroup"), chevron: true, run: () => { const source = shown.chat.source; if (source.type === "group") void navigate({ to: "/groups/$groupId/edit", params: { groupId: source.group_id } }); } },
            { id: "rename", icon: <Pencil size={icon.lg} />, title: t("chatMenu.rename"), chevron: true, run: () => { setTitle(shown.chat.title); setRenaming(shown); } },
          ] },
          { actions: [{ id: "delete", icon: <Trash2 size={icon.lg} />, title: t("chatMenu.delete"), description: t("chatMenu.deleteBody"), danger: true, disabled: busy, run: () => {
            const chat = shown.chat;
            void (async () => {
              const sure = await confirm({ title: t("chatMenu.deleteTitle", { title: chat.title }), message: t("chatMenu.deleteBody"), confirmLabel: t("chatMenu.delete"), cancelLabel: common("actions.cancel"), destructive: true });
              if (sure) await run(() => deleteChat(services, chat));
            })();
          } }] },
        ] : []}
      />
      <Sheet
        open={Boolean(renaming)}
        onClose={() => setRenaming(null)}
        size="sm"
        title={t("chatMenu.renameTitle")}
        footer={
          <div className="flex gap-2">
            <Button variant="secondary" className="flex-1" onClick={() => setRenaming(null)}>{common("actions.cancel")}</Button>
            <Button variant="primary" className="flex-1" disabled={busy || !title.trim()} onClick={save}>{t("chatMenu.save")}</Button>
          </div>
        }
      >
        <Input
          value={title}
          onChange={(event) => setTitle(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Enter") save();
          }}
          aria-label={t("chatMenu.renameTitle")}
          data-autofocus
        />
      </Sheet>
    </>
  );
}
