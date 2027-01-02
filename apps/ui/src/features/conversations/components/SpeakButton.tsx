import { useContext } from "react";
import { Loader2, Square, Volume2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn, icon, IconButton, ListRowButton } from "@lettuceai/crisp";
import type { TimelineMessage } from "@/api/generated/bindings";
import { useChatLook } from "@/entities/preferences";
import type { MessageAudio } from "../data/message-audio";
import type { Group } from "../data/messages";
import { MessageActionsContext, useSpeechPhase } from "./message-actions";

const lanes = {
  small: { width: "w-6", below: "top-7" },
  medium: { width: "w-8", below: "top-9" },
  large: { width: "w-10", below: "top-11" },
} as const;

/** Plays the message aloud. It sits under the avatar, in the lane the avatars share. */
export function SpeakButton({ message, group }: { message: TimelineMessage; group: Group }) {
  const { t } = useTranslation("conversations");
  const look = useChatLook();
  const at = useContext(MessageActionsContext);
  const phase = useSpeechPhase(message.id);
  if (!at?.speech?.canSpeak(message) || look.avatarShape === "hidden") return null;
  const lane = lanes[look.avatarSize];
  const avatarShown = group === "only" || group === "start";
  return (
    <span className={cn("absolute left-0 z-10 flex justify-center", lane.width, avatarShown ? lane.below : "top-0")}>
      <IconButton
        size="sm"
        shape="round"
        className="h-7! w-7! min-w-0"
        label={t(phase === "loading" ? "audio.cancel" : phase === "playing" ? "audio.stop" : "audio.play")}
        active={phase !== null}
        onClick={() => at.run.speak(message)}
      >
        {phase === "loading" ? <Loader2 size={14} className="animate-spin" /> : phase === "playing" ? <Square size={12} fill="currentColor" /> : <Volume2 size={14} />}
      </IconButton>
    </span>
  );
}

/** The height a row needs so the button under the avatar stays inside it. */
export function useSpeakRowClass(message: TimelineMessage, group: Group): string | null {
  const look = useChatLook();
  const at = useContext(MessageActionsContext);
  if (!at?.speech?.canSpeak(message) || look.avatarShape === "hidden") return null;
  if (group !== "only" && group !== "start") return "min-h-7";
  return { small: "min-h-14", medium: "min-h-16", large: "min-h-18" }[look.avatarSize];
}

export function SpeakRow({ audio, message, onToggle }: { audio: MessageAudio; message: TimelineMessage; onToggle: () => void }) {
  const { t } = useTranslation("conversations");
  const phase = useSpeechPhase(message.id, audio);
  return (
    <ListRowButton
      icon={phase === null ? <Volume2 size={icon.lg} /> : <Square size={icon.lg} />}
      title={t(phase === "loading" ? "audio.cancel" : phase === "playing" ? "audio.stop" : "audio.play")}
      chevron={false}
      onClick={onToggle}
    />
  );
}
