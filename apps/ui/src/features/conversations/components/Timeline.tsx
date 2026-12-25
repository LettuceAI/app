import {
  Fragment,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type PointerEvent,
} from "react";
import { ArrowDown, Loader2 } from "lucide-react";
import { motion } from "framer-motion";
import { useTranslation } from "react-i18next";
import {
  Alert,
  Button,
  cn,
  EmptyState,
  icon,
  IconButton,
  MessageDivider,
  Message,
  motion as m,
  useCompactLayout,
} from "@lettuceai/crisp";
import { MessageSquare } from "lucide-react";
import type { ParticipantView, TimelineMessage } from "@/api/generated/bindings";
import type { GenerationStore } from "../data/generation-store";
import {
  authorOf,
  dayLabel,
  displayTextOf,
  groupOf,
  sameDay,
  spacing,
  type Author,
  type MediaItem,
} from "../data/messages";
import type { Timeline as TimelineData } from "../data/use-timeline";
import { Attached, MessageBody, MessageRow } from "./MessageRow";
import { PendingReply, StreamingReply } from "./StreamingReply";
import { useChatLook, useMessageAppearance } from "@/entities/preferences";

export interface TimelineProps {
  conversationId: string;
  onSceneImage: (message: TimelineMessage) => void;
  columnStyle?: CSSProperties;
  timeline: TimelineData;
  store: GenerationStore;
  onStick: (stuck: boolean) => void;
  followRequest: number;
  participants: readonly ParticipantView[];
  user: Author | undefined;
  character: Author | undefined;
  pendingTurn: boolean;
  pendingMedia: readonly MediaItem[];
  locale: string;
  query: string;
  focusId: string | null;
  menuFor: string | null;
  onMenu: (message: TimelineMessage) => void;
  onVariant: (message: TimelineMessage, delta: -1 | 1) => void;
  scene: { messageId: string; index: number; total: number } | null;
  onScene: (message: TimelineMessage, delta: -1 | 1) => void;
  onRetry: () => void;
  bottomInset?: boolean;
  preserveScroll?: boolean;
}

const nearBottom = 80;

export function Timeline({
  conversationId,
  onSceneImage,
  timeline,
  store,
  onStick,
  followRequest,
  participants,
  user,
  character,
  pendingTurn,
  pendingMedia,
  locale,
  query,
  focusId,
  menuFor,
  onMenu,
  onVariant,
  scene,
  onScene,
  onRetry,
  bottomInset = false,
  preserveScroll = false,
  columnStyle,
}: TimelineProps) {
  const { t } = useTranslation("conversations");
  const look = useChatLook();
  const appearance = useMessageAppearance();
  const phone = useCompactLayout();
  const meta = useSyncExternalStore(store.subscribeMeta, store.getMeta);
  const speaker = meta.speakerId
    ? participants.find((participant) => participant.character_id === meta.speakerId)
    : undefined;
  const replyAuthor = speaker
    ? { name: speaker.name, avatar: speaker.avatar?.url ?? null }
    : character;
  const scroller = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const top = useRef<HTMLDivElement>(null);
  const bottom = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const setStick = useCallback(
    (value: boolean) => {
      stick.current = value;
      onStick(value);
    },
    [onStick],
  );
  const prepend = useRef<{ height: number; top: number } | null>(null);
  const lastTop = useRef(0);
  const heldScroll = useRef<{ top: number; pinned: boolean } | null>(null);
  const dragging = useRef(false);
  const touchY = useRef<number | null>(null);
  const touching = useRef(false);
  const fingerDown = useRef(false);
  const scrolledSinceTouch = useRef(false);
  const focused = useRef<string | null>(null);
  const [atBottom, setAtBottom] = useState(true);
  const {
    messages,
    hasOlder,
    loadingOlder,
    loadOlder,
    hasNewer,
    loadNewer,
    windowed,
    jumpToLatest,
  } = timeline;
  const needle = query.trim().toLowerCase();
  const lastMessage = messages[messages.length - 1];
  const latestAssistantId = !windowed && lastMessage?.role === "assistant" ? lastMessage.id : null;
  const firstId = messages[0]?.id;

  const [now] = useState(() => Date.now());

  const requestOlder = useCallback(() => {
    const el = scroller.current;
    if (el) prepend.current = { height: el.scrollHeight, top: el.scrollTop };
    loadOlder();
  }, [loadOlder]);

  useLayoutEffect(() => {
    prepend.current = null;
    setStick(true);
  }, [followRequest, setStick]);

  useLayoutEffect(() => {
    const el = scroller.current;
    const saved = prepend.current;
    if (el && saved) {
      el.scrollTop = saved.top + (el.scrollHeight - saved.height);
      prepend.current = null;
    }
  }, [firstId]);

  useEffect(() => {
    if (!loadingOlder) prepend.current = null;
  }, [loadingOlder]);

  const changeVariant = useCallback(
    (message: TimelineMessage, delta: -1 | 1) => {
      setStick(true);
      const el = scroller.current;
      if (el) el.scrollTop = el.scrollHeight;
      onVariant(message, delta);
    },
    [onVariant, setStick],
  );

  useLayoutEffect(() => {
    const el = scroller.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [messages, meta.active, meta.userText, meta.failure, pendingTurn, followRequest]);

  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    if (preserveScroll) {
      heldScroll.current = { top: el.scrollTop, pinned: stick.current };
      return;
    }
    const saved = heldScroll.current;
    heldScroll.current = null;
    if (!saved) return;
    const restore = () => {
      el.scrollTop = saved.pinned ? el.scrollHeight : saved.top;
      lastTop.current = el.scrollTop;
    };
    restore();
    const frame = requestAnimationFrame(restore);
    return () => cancelAnimationFrame(frame);
  }, [preserveScroll]);

  useEffect(() => {
    const body = content.current;
    if (!body || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => {
      const el = scroller.current;
      if (!el) return;
      if (stick.current && !prepend.current) el.scrollTop = el.scrollHeight;
      setAtBottom(el.scrollHeight - el.scrollTop - el.clientHeight < nearBottom);
    });
    observer.observe(body);
    if (scroller.current) observer.observe(scroller.current);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const root = scroller.current;
    const target = top.current;
    if (
      !root ||
      !target ||
      !hasOlder ||
      loadingOlder ||
      typeof IntersectionObserver === "undefined"
    )
      return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) requestOlder();
      },
      { root },
    );
    observer.observe(target);
    return () => observer.disconnect();
  }, [hasOlder, loadingOlder, requestOlder, firstId]);

  useEffect(() => {
    const root = scroller.current;
    const target = bottom.current;
    if (!root || !target || !hasNewer || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) loadNewer();
      },
      { root },
    );
    observer.observe(target);
    return () => observer.disconnect();
  }, [hasNewer, loadNewer, messages.length]);

  useEffect(() => {
    if (!focusId) {
      focused.current = null;
      return;
    }
    if (focused.current === focusId) return;
    const element = scroller.current?.querySelector(`[id="m-${focusId}"]`);
    if (!element) return;
    focused.current = focusId;
    setStick(false);
    const root = scroller.current;
    if (!root || !(element instanceof HTMLElement)) return;
    const offset = element.getBoundingClientRect().top - root.getBoundingClientRect().top;
    root.scrollTop += offset - (root.clientHeight - element.offsetHeight) / 2;
  }, [focusId, messages, setStick]);

  const onScroll = () => {
    const el = scroller.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    const movedUp = el.scrollTop < lastTop.current - 1;
    const user = dragging.current || touching.current;
    if (touching.current) scrolledSinceTouch.current = true;
    if (stick.current && !user && distance > 2) {
      el.scrollTop = el.scrollHeight;
      lastTop.current = el.scrollTop;
      setAtBottom(true);
      return;
    }
    lastTop.current = el.scrollTop;
    if (stick.current && user && movedUp && distance > 2) setStick(false);
    else if (!stick.current && distance <= 2 && !movedUp && !windowed) setStick(true);
    setAtBottom(distance < nearBottom);
  };

  useEffect(() => {
    const el = scroller.current;
    if (!el || !("onscrollend" in el)) return;
    const settle = () => {
      if (!fingerDown.current) touching.current = false;
    };
    el.addEventListener("scrollend", settle);
    return () => el.removeEventListener("scrollend", settle);
  }, []);

  const leave = () => {
    const el = scroller.current;
    if (el && stick.current && el.scrollHeight > el.clientHeight) setStick(false);
  };

  const onPointerDown = (event: PointerEvent<HTMLDivElement>) => {
    if (event.target !== event.currentTarget) return;
    dragging.current = true;
    window.addEventListener("pointerup", () => (dragging.current = false), { once: true });
  };

  const jump = () => {
    setStick(true);
    if (windowed) jumpToLatest();
    const el = scroller.current;
    if (el) el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
  };

  const showUser =
    meta.userText !== null &&
    !(meta.userMessageId && messages.some((message) => message.id === meta.userMessageId));
  const trailing = meta.active && meta.targetId === null;
  const regenerating = meta.active ? meta.targetId : null;

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <div
        ref={scroller}
        onScroll={onScroll}
        onWheel={(event) => event.deltaY < 0 && leave()}
        onTouchStart={(event) => {
          touchY.current = event.touches[0]?.clientY ?? null;
          touching.current = true;
          fingerDown.current = true;
          scrolledSinceTouch.current = false;
        }}
        onTouchEnd={(event) => {
          if (event.touches.length > 0) return;
          fingerDown.current = false;
          const el = scroller.current;
          if (!el || !("onscrollend" in el) || !scrolledSinceTouch.current) touching.current = false;
        }}
        onTouchCancel={() => {
          fingerDown.current = false;
          touching.current = false;
        }}
        onTouchMove={(event) => {
          const y = event.touches[0]?.clientY;
          if (y !== undefined && touchY.current !== null && y > touchY.current + 4) leave();
        }}
        onKeyDown={(event) =>
          (event.key === "ArrowUp" || event.key === "PageUp" || event.key === "Home") && leave()
        }
        onPointerDown={onPointerDown}
        className="scrollbar-thin min-h-0 flex-1 overflow-y-auto [overflow-anchor:none]"
      >
        <div ref={content} style={columnStyle} className={cn("pt-3", bottomInset ? "pb-24" : "pb-6", phone ? "px-3" : "px-6")}>
          <div ref={top} aria-hidden className="h-px" />
          {loadingOlder && (
            <p role="status" className="pb-2 text-center text-2xs text-fg-3">
              {t("timeline.loadingOlder")}
            </p>
          )}
          {messages.length === 0 && !showUser && !trailing && (
            <EmptyState
              size="sm"
              icon={<MessageSquare size={icon.lg} />}
              title={t("timeline.empty")}
            />
          )}
          {messages.map((message, index) => {
            const previous = messages[index - 1];
            const label =
              !previous || !sameDay(previous.created_at, message.created_at)
                ? dayLabel(message.created_at, now, locale)
                : null;
            const group = groupOf(messages, index);
            const dimmed = needle.length > 0 && !displayTextOf(message, participants).toLowerCase().includes(needle);
            return (
              <Fragment key={message.id}>
                {label && (
                  <MessageDivider>
                    {label.kind === "date" ? label.text : t(`timeline.${label.kind}`)}
                  </MessageDivider>
                )}
                {regenerating === message.id ? (
                  <StreamingReply
                    store={store}
                    author={authorOf(participants, message)}
                    group={group}
                    pinned={message.pinned}
                  />
                ) : (
                  <MessageRow
                    conversationId={conversationId}
                    onSceneImage={onSceneImage}
                    message={message}
                    group={group}
                    participants={participants}
                    locale={locale}
                    query={needle ? query.trim() : ""}
                    dimmed={dimmed}
                    held={menuFor === message.id}
                    finished={meta.finishedId === message.id}
                    latest={latestAssistantId === message.id}
                    onMenu={onMenu}
                    onVariant={changeVariant}
                    {...(scene?.messageId === message.id
                      ? { scene: { index: scene.index, total: scene.total, onPrev: () => onScene(message, -1), onNext: () => onScene(message, 1) } }
                      : {})}
                  />
                )}
              </Fragment>
            );
          })}
          {showUser && (
            <motion.div className={spacing("only", look.messageGap)} initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} transition={m.quick}>
              <Message
                animateIn={false}
                appearance={appearance}
                role="user"
                {...(user ? { author: user } : {})}
                group="only"
                className="mt-0!"
                {...(pendingMedia.length > 0
                  ? { attachments: <Attached media={pendingMedia} /> }
                  : {})}
              >
                <MessageBody text={meta.userText ?? ""} query="" />
              </Message>
            </motion.div>
          )}
          {trailing && meta.selecting && (
            <motion.div
              className="mt-4 flex items-center gap-2 text-fg-3"
              initial={{ opacity: 0, y: 6 }}
              animate={{ opacity: 1, y: 0 }}
              transition={m.quick}
            >
              <Loader2 size={icon.md} className="animate-spin" />
              <span className="text-sm">{t("timeline.selectingSpeaker")}</span>
            </motion.div>
          )}
          {trailing && !meta.selecting && <StreamingReply store={store} author={replyAuthor} group="only" />}
          {!meta.active && pendingTurn && <PendingReply author={replyAuthor} group="only" />}
          {meta.failure && (
            <div className="mt-5">
              <Alert
                tone="danger"
                title={t("failure.title")}
                description={t(`failure.code.${meta.failure.code}`)}
                action={
                  <Button variant="secondary" size="sm" onClick={onRetry}>
                    {t("failure.retry")}
                  </Button>
                }
                onDismiss={() => store.dismissFailure()}
              />
            </div>
          )}
          <div ref={bottom} aria-hidden className="h-px" />
        </div>
      </div>
      {(!atBottom || windowed) && (
        <div className="pointer-events-none absolute inset-x-0 bottom-3 z-20 flex justify-center">
          <IconButton
            label={t("timeline.jumpToLatest")}
            shape="round"
            variant="secondary"
            onClick={jump}
            className="pointer-events-auto shadow-raised"
          >
            <ArrowDown size={icon.md} />
          </IconButton>
        </div>
      )}
    </div>
  );
}
