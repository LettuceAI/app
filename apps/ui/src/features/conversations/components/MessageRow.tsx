import { AssetAudio } from "@/shared/ui/AssetAudio";
import { memo, useCallback, useState } from "react";
import { useTranslation } from "react-i18next";
import { Badge, cn, ImageViewer, MediaTile, Message, Prose, relativeTime, type MessageVariants } from "@lettuceai/crisp";
import type { ParticipantView, TimelineMessage } from "@/api/generated/bindings";
import { useChatLook, useMessageAppearance } from "@/entities/preferences";
import {
  authorOf,
  displayTextOf,
  mediaOf,
  resolveScenePlaceholders,
  type MediaItem,
  spacing,
  type Group,
} from "../data/messages";
import { useMouse, useVersionButtons } from "./message-actions";
import { PointerMenu, QuickActions, RegenerateButton } from "./MessageActions";
import { ReplyDetails } from "./ReplyDetails";
import { SpeakButton } from "./SpeakButton";
import { useSpeakRowClass } from "./use-speak-row-class";
import { SceneImageStatus } from "../scene-images/SceneImageStatus";
import { MessageImageViewer } from "./MessageImageViewer";
import { useOverlayBack } from "@/shared/hooks/useOverlayBack";
import { formatMessageTime } from "@/shared/formatting/messageTime";

function EmbeddedImageViewer({ image, onClose }: { image: { src: string; alt: string }; onClose: () => void }) {
  useOverlayBack(true, onClose);
  return <ImageViewer images={[image]} index={0} onIndexChange={onClose} />;
}

export function MessageBody({ text, query }: { text: string; query: string }) {
  const [image, setImage] = useState<{ src: string; alt: string } | null>(null);
  const closeImage = useCallback(() => setImage(null), []);
  return (
    <>
      <Prose html size="inherit" quotes codeVariant="chat" query={query} onImageClick={setImage} className="select-text">{text}</Prose>
      {image && <EmbeddedImageViewer image={image} onClose={closeImage} />}
    </>
  );
}

export function Attached({ media }: { media: readonly MediaItem[] }) {
  const { t } = useTranslation("conversations");
  const pictures = media.filter((item) => item.url && (item.kind === "image" || item.kind === null));
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selectedIndex = pictures.findIndex((picture) => picture.id === selectedId);
  return (
    <div className="space-y-1.5">
      {pictures.length > 0 && (
        <div className={cn("grid gap-1.5", pictures.length > 1 ? "grid-cols-2" : "grid-cols-1")}>
          {pictures.map((item) => (
              <MediaTile
                key={item.id}
                src={item.url!}
                alt={item.name ?? t("message.image")}
                className="max-h-56"
                onClick={() => setSelectedId(item.id)}
              />
          ))}
        </div>
      )}
      {selectedIndex >= 0 && <MessageImageViewer images={pictures} index={selectedIndex} onIndexChange={(index) => setSelectedId(index === null ? null : pictures[index]?.id ?? null)} />}
      {media.map((item) =>
        item.kind === "audio" ? (
          <AssetAudio key={item.id} title={item.name ?? t("message.audio")} src={item.url} />
        ) : item.kind === "video" || item.kind === "document" ? (
          <Badge key={item.id} tone="neutral">
            {item.name ?? t(`message.${item.kind}`)}
          </Badge>
        ) : null,
      )}
    </div>
  );
}

/** A scene's text and inline images in the order the scene places them. */
function SceneBody({
  message,
  participants,
  query,
}: {
  message: TimelineMessage;
  participants: readonly ParticipantView[];
  query: string;
}) {
  const segments: ({ kind: "text"; text: string } | { kind: "media"; media: MediaItem[] })[] = [];
  for (const part of message.parts) {
    const last = segments[segments.length - 1];
    if (part.type === "text") {
      if (last?.kind === "text") last.text += part.text;
      else segments.push({ kind: "text", text: part.text });
    } else if (part.type === "media") {
      const item: MediaItem = { id: part.asset.asset_id, url: part.asset.url, kind: part.kind };
      if (last?.kind === "media") {
        if (!last.media.some((entry) => entry.id === item.id)) last.media.push(item);
      }
      else segments.push({ kind: "media", media: [item] });
    }
  }
  return (
    <div className="space-y-2">
      {segments.map((segment, index) =>
        segment.kind === "text" ? (
          <MessageBody
            key={index}
            text={resolveScenePlaceholders(segment.text, participants)}
            query={query}
          />
        ) : (
          <Attached key={index} media={segment.media} />
        ),
      )}
    </div>
  );
}

export interface MessageRowProps {
  message: TimelineMessage;
  group: Group;
  participants: readonly ParticipantView[];
  locale: string;
  query: string;
  dimmed: boolean;
  held: boolean;
  latest: boolean;
  finished?: boolean;
  onMenu: (message: TimelineMessage) => void;
  onVariant: (message: TimelineMessage, delta: -1 | 1) => void;
  scene?: MessageVariants;
  conversationId: string;
  onSceneImage: (message: TimelineMessage) => void;
}

/** The hover buttons line up after the regenerate button. */
const BESIDE_REGENERATE = "[&:has([data-regenerate=beside])_div.left-full]:ml-10";

function Row({
  message,
  group,
  participants,
  locale,
  query,
  dimmed,
  held,
  latest,
  finished = false,
  onMenu,
  onVariant,
  scene,
  conversationId,
  onSceneImage,
}: MessageRowProps) {
  const look = useChatLook();
  const appearance = useMessageAppearance();
  const author = authorOf(participants, message);
  const media = mediaOf(message);
  const inlineScene = message.role === "scene" && media.length > 0;
  const picturesBelow = message.role === "assistant" ? media.filter((item) => item.kind === "image" || item.kind === null) : [];
  const attachments = message.role === "assistant" ? media.filter((item) => item.kind !== "image" && item.kind !== null) : media;
  const index = message.candidate_index;
  const fine = useMouse();
  const versionButtons = useVersionButtons();
  const speakRow = useSpeakRowClass(message, group);
  return (
    <PointerMenu message={message}>{(menu) => (
    <div id={`m-${message.id}`} className={cn(spacing(group, look.messageGap), "relative", speakRow)}>
      <Message
        appearance={appearance}
        {...(message.role === "assistant" && look.details.length
          ? { details: <ReplyDetails messageId={message.id} /> }
          : {})}
        role={message.role}
        {...(author ? { author } : {})}
        timestamp={
          look.timestampFormat === "relative"
            ? relativeTime(message.created_at, undefined, locale)
            : formatMessageTime(message.created_at, look.timestampFormat, locale)
        }
        group={group}
        pinned={message.pinned}
        {...(message.reasoning
          ? { reasoning: { text: <MessageBody text={message.reasoning} query="" /> } }
          : {})}
        {...(scene ? { variants: scene } : {})}
        {...(latest && index !== null && message.candidate_count > 1
          ? {
              variants: {
                index,
                total: message.candidate_count,
                onPrev: () => onVariant(message, -1),
                onNext: () => onVariant(message, 1),
              },
            }
          : {})}
        {...(!inlineScene && attachments.length > 0 ? { attachments: <Attached media={attachments} /> } : {})}
        {...(fine ? { actions: <QuickActions message={message} /> } : {})}
        {...(menu.open ? {} : { onMenu: () => onMenu(message) })}
        animateIn={false}
        finished={finished}
        versionButtons={versionButtons}
        held={held || menu.held}
        className={cn("mt-0! transition-opacity", latest && BESIDE_REGENERATE, dimmed && "opacity-25")}
      >
        {inlineScene ? (
          <SceneBody message={message} participants={participants} query={query} />
        ) : (
          <MessageBody text={displayTextOf(message, participants)} query={query} />
        )}
        {picturesBelow.length > 0 && <div className="mt-2"><Attached media={picturesBelow} /></div>}
        {message.scene_image && <SceneImageStatus conversationId={conversationId} message={message} onReview={onSceneImage} />}
        {latest && <RegenerateButton message={message} />}
      </Message>
      <SpeakButton message={message} group={group} />
    </div>
    )}</PointerMenu>
  );
}

export const MessageRow = memo(Row);
