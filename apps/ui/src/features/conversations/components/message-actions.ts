import { createContext, useContext, useSyncExternalStore } from "react";
import { Bug, Copy, GitBranch, History, Image, Info, Pencil, Pin, PinOff, RefreshCw, ScrollText, SlidersHorizontal, Square, Trash2, Volume2, type LucideIcon } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { TimelineMessage } from "@/api/generated/bindings";
import { useChatLook, type MessageAction } from "@/entities/preferences";
import type { MessageAudio, MessageAudioPhase } from "../data/message-audio";
import { mediaOf } from "../data/messages";

/** `debug` depends on developer mode and `speak` on the character's voice, so neither is among the actions Customization can hide. */
export type ActionId = MessageAction | "debug" | "speak";

export const isFixedAction = (id: ActionId): id is "debug" | "speak" => id === "debug" || id === "speak";

export interface MessageActions {
  run: Record<ActionId, (message: TimelineMessage) => void>;
  /** Null while the timeline shows an older window without the end of the chat. */
  lastId: string | null;
  lastUserId: string | null;
  busy: boolean;
  tailOnly: boolean;
  direct: boolean;
  developer: boolean;
  speech: { audio: MessageAudio; canSpeak: (message: TimelineMessage) => boolean } | null;
}

export const MessageActionsContext = createContext<MessageActions | null>(null);

const silent = () => () => undefined;

/** What the chat's audio is doing with this message, or null when it is not its turn. */
export function useSpeechPhase(messageId: string, audio?: MessageAudio): MessageAudioPhase | null {
  const at = useContext(MessageActionsContext);
  const player = audio ?? at?.speech?.audio ?? null;
  return useSyncExternalStore(player?.subscribe ?? silent, () => {
    const state = player?.getState() ?? null;
    return state?.messageId === messageId ? state.phase : null;
  });
}

const MOUSE_QUERY = "(hover: hover) and (pointer: fine)";
const subscribeMouse = (notify: () => void) => {
  const query = window.matchMedia(MOUSE_QUERY);
  query.addEventListener("change", notify);
  return () => query.removeEventListener("change", notify);
};
const readMouse = () => window.matchMedia(MOUSE_QUERY).matches;
export function useMouse(): boolean {
  return useSyncExternalStore(subscribeMouse, readMouse);
}

export interface Action {
  id: ActionId;
  icon: LucideIcon;
  label: string;
  disabled?: boolean;
  hint?: string;
}

export const actionIcons: Record<MessageAction, LucideIcon> = {
  copy: Copy, edit: Pencil, pin: Pin, regenerate: RefreshCw, regenerateOptions: SlidersHorizontal, sceneImage: Image, branch: GitBranch,
  branchCharacter: GitBranch, branchGroup: GitBranch, rewind: History, promptDetails: ScrollText, info: Info, delete: Trash2,
};

export function useActionLabels(): Record<MessageAction, string> {
  const { t } = useTranslation("conversations");
  return {
    copy: t("menu.copy"), edit: t("menu.edit"), pin: t("menu.pin"), regenerate: t("menu.regenerate"), regenerateOptions: t("regeneration.title"),
    sceneImage: t("sceneImage.title"), branch: t("menu.branch"), branchCharacter: t("branchSetup.characterTitle"), branchGroup: t("branchSetup.groupTitle"),
    rewind: t("menu.rewind"), promptDetails: t("menu.details.title"), info: t("menu.info"), delete: t("menu.delete"),
  };
}

export function useSections(message: TimelineMessage): Action[][] {
  const { t } = useTranslation("conversations");
  const { t: debug } = useTranslation("message-debug");
  const labels = useActionLabels();
  const at = useContext(MessageActionsContext);
  const phase = useSpeechPhase(message.id);
  if (!at) return [];
  const reply = message.role === "assistant";
  const last = at.lastId === message.id;
  const locked = at.tailOnly && !last;
  const some = (when: boolean, id: MessageAction, more: Partial<Action> = {}): Action[] =>
    when ? [{ id, icon: actionIcons[id], label: labels[id], ...more }] : [];
  const busy = { disabled: at.busy };
  return [
    [
      ...some(true, "copy"),
      ...(at.speech?.canSpeak(message) ? [{ id: "speak" as const, icon: phase === null ? Volume2 : Square, label: t(phase === "loading" ? "audio.cancel" : phase === "playing" ? "audio.stop" : "audio.play") }] : []),
      ...some(message.role !== "user" || at.lastUserId === message.id || locked, "edit", { disabled: locked }),
      ...some(true, "pin", message.pinned ? { icon: PinOff, label: t("menu.unpin") } : {}),
    ],
    [
      ...some(reply && last, "regenerate", busy),
      ...some(reply && last, "regenerateOptions", busy),
      ...some(reply, "sceneImage", { ...busy, ...(mediaOf(message).some((item) => item.kind === "image") ? { label: t("sceneImage.regenerate") } : {}) }),
    ],
    [
      ...some(at.direct, "branch", busy),
      ...some(true, "branchCharacter", busy),
      ...some(at.direct, "branchGroup", busy),
      ...some(at.lastId !== null && !last, "rewind"),
    ],
    [
      ...some(reply, "promptDetails"),
      ...(reply && at.developer ? [{ id: "debug" as const, icon: Bug, label: debug("title") }] : []),
      ...some(true, "info"),
    ],
    some(true, "delete", { disabled: message.pinned || locked, ...(message.pinned && !locked ? { hint: t("menu.deleteHint") } : {}) }),
  ];
}

export function useVersionButtons(): boolean {
  const look = useChatLook();
  return useContext(MessageActionsContext) !== null && look.showMessageButtons && look.messageButtons.includes("versions");
}
