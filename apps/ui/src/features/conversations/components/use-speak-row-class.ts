import { useContext } from "react";
import type { TimelineMessage } from "@/api/generated/bindings";
import { useChatLook } from "@/entities/preferences";
import type { Group } from "../data/messages";
import { MessageActionsContext } from "./message-actions";

/** The height a row needs so the button under the avatar stays inside it. */
export function useSpeakRowClass(message: TimelineMessage, group: Group): string | null {
  const look = useChatLook();
  const at = useContext(MessageActionsContext);
  if (!at?.speech?.canSpeak(message) || look.avatarShape === "hidden") return null;
  if (group !== "only" && group !== "start") return "min-h-7";
  return { small: "min-h-14", medium: "min-h-16", large: "min-h-18" }[look.avatarSize];
}
