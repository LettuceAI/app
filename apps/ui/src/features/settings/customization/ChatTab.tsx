import { useState, type ComponentProps, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import {
  AlignCenter,
  Bold,
  ChevronsLeftRight,
  Clock,
  Columns3,
  Copy,
  Image,
  Info,
  Layers,
  MessageSquare,
  MousePointerClick,
  MoveHorizontal,
  Palette,
  RefreshCw,
  RectangleEllipsis,
  RotateCcw,
  Space,
  SquareMenu,
  SquareRoundCorner,
  TextCursorInput,
  Type,
  User,
  Users,
} from "lucide-react";
import {
  Avatar,
  AvatarGroup,
  Button,
  ColorPicker,
  Collapsible,
  Composer,
  Field,
  InlineMarkdown,
  ListGroup,
  Message,
  type MessageProps,
  NumberInput,
  Segmented,
  SelectMenu,
  type SelectMenuOption,
  Slider,
  Surface,
  Switch,
  Text,
} from "@lettuceai/crisp";
import { contrastRatio } from "@lettuceai/crisp";
import { cn } from "@lettuceai/crisp";
import { icon } from "@lettuceai/crisp";
import { mixHex, useTheme, themeToVars } from "@lettuceai/crisp";
import backdropImage from "@/shared/assets/customization/throne-room.webp";
import seraAvatar from "@/shared/assets/customization/sera-face.webp";
import hunterAvatar from "@/shared/assets/customization/hunter-face.webp";
import { ChatAppearanceProvider, MESSAGE_ACTIONS, MESSAGE_BUTTONS, type MessageAction, type MessageButton } from "@/entities/preferences";
import type { TimelineMessage } from "@/api/generated/bindings";
import { actionIcons, MenuInfo, MessageActionsContext, ParticipantsBar, PointerMenu, QuickActions, RegenerateButton, useActionLabels, useVersionButtons, type MessageActions } from "@/features/conversations";
import { DETAILS, opts, type ChatLook, type Detail, type Opt } from "./options";
import { SettingsControlRow as Row, type SettingOwn } from "@/shared/ui/SettingsControlRow";
import { SettingsPick as Pick } from "@/shared/ui/SettingsPick";
import { formatMessageTime } from "@/shared/formatting/messageTime";
export { SettingsControlRow as Row } from "@/shared/ui/SettingsControlRow";

export { SettingsPick as Pick } from "@/shared/ui/SettingsPick";

const SAMPLE = "Aa";
const idle = () => {};
const previewActions: MessageActions = {
  run: {
    copy: idle, edit: idle, pin: idle, regenerate: idle, regenerateOptions: idle, sceneImage: idle, branch: idle,
    branchCharacter: idle, branchGroup: idle, rewind: idle, promptDetails: idle, debug: idle, speak: idle, info: idle, delete: idle,
  },
  lastId: "preview", lastUserId: null, busy: false, tailOnly: false, direct: true, developer: false, speech: null,
};
const previewMessage: TimelineMessage = {
  id: "preview", role: "assistant", author_participant_id: null, parts: [], reasoning: null, created_at: 0, effective_time: 0,
  candidate_index: 1, candidate_count: 3, pinned: false, scene_image: null,
};

type Set = <K extends keyof ChatLook>(key: K, value: ChatLook[K]) => void;

import { chatAppearance } from "@/entities/preferences";

export function PreviewBackground({ image, onChange }: { image: boolean; onChange: (image: boolean) => void }) {
  const { t } = useTranslation("customization");
  return (
    <Segmented<"plain" | "image">
      size="sm"
      aria-label={t("previewBackground")}
      value={image ? "image" : "plain"}
      onChange={(v) => onChange(v === "image")}
      options={[
        { value: "plain", label: t("plain") },
        { value: "image", label: t("backgroundImage") },
      ]}
    />
  );
}

function PreviewReply({ numbers, children }: { numbers: ComponentProps<typeof MenuInfo>["numbers"]; children: (props: Partial<MessageProps>) => ReactNode }) {
  const versionButtons = useVersionButtons();
  return (
    <PointerMenu message={previewMessage} info={<MenuInfo numbers={numbers} />}>
      {(menu) =>
        children({
          held: menu.held,
          actionsShown: true,
          versionButtons,
          variants: { index: 1, total: 3, onPrev: idle, onNext: idle },
          actions: <QuickActions message={previewMessage} />,
        })
      }
    </PointerMenu>
  );
}

/**
 * Without `image` the preview owns its background switch and sits above the chat; with it,
 * the caller renders the switch (a panel or screen header) and controls the background.
 */
export function ChatPreview({
  look,
  className,
  group = false,
  actions = false,
  image,
}: {
  look: ChatLook;
  className?: string;
  group?: boolean;
  actions?: boolean;
  image?: boolean;
}) {
  const { t, i18n } = useTranslation("customization");
  const [ownImage, setOwnImage] = useState(false);
  const [draft, setDraft] = useState("");
  const [selected, setSelected] = useState<string | null>("sera");
  const [muted, setMuted] = useState<string[]>([]);
  const backdropOn = image ?? ownImage;
  const members = [
    { id: "sera", name: t("seraphine"), avatar: seraAvatar, characterId: "sera", muted: muted.includes("sera") },
    { id: "hunter", name: t("hunter"), avatar: hunterAvatar, characterId: "hunter", muted: muted.includes("hunter") },
  ];
  const appearance = chatAppearance(look);
  const time = {
    relative: t("previewRelativeTime"),
    time: "19:04",
    time12: formatMessageTime(new Date(2026, 9, 24, 19, 4), "time12", i18n.language),
    datetime: t("oct241904"),
  }[look.timestampFormat];
  const format = new Intl.NumberFormat(i18n.language, { maximumFractionDigits: 1 });
  const samples = {
    model: "Gemma 4 31B",
    input: t("metricInput", { value: format.format(3812) }),
    output: t("metricOutput", { value: format.format(412) }),
    total: t("metricTotal", { value: format.format(4224) }),
    ttft: t("metricTtft", { value: format.format(0.8) }),
    tps: t("metricSpeed", { value: format.format(38) }),
    mtp: t("metricDraft", { value: format.format(71) }),
  };
  const details =
    look.details.length > 0
      ? DETAILS.filter((d) => look.details.includes(d.value)).map((d) => (
          <span key={d.value}>{samples[d.value]}</span>
        ))
      : undefined;
  const sera = { name: t("seraphine"), avatar: seraAvatar };
  const hunter = { name: t("hunter"), avatar: hunterAvatar };
  const message = (
    key: string,
    role: "assistant" | "user",
    author: { name: string; avatar?: string },
    text: string,
    extra?: ReactNode,
    props?: Partial<MessageProps>,
    corner?: ReactNode,
  ) => (
    <Message
      key={key}
      role={role}
      author={author}
      timestamp={time}
      appearance={appearance}
      details={extra}
      {...props}
    >
      <InlineMarkdown quotes>{text}</InlineMarkdown>
      {corner}
    </Message>
  );

  return (
    <div className={cn("flex min-h-0 flex-col gap-2", className)}>
      {image === undefined && <PreviewBackground image={ownImage} onChange={setOwnImage} />}
      <Surface
        image={backdropOn ? backdropImage : null}
        dim={look.backgroundDim}
        blur={look.backgroundBlur}
        {...(look.textMode !== "auto"
          ? { tone: look.textMode === "light" ? ("dark" as const) : ("light" as const) }
          : {})}
        className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-xl border border-line bg-surface"
      >
        <div
          className={cn(
            "flex shrink-0 items-center gap-2 px-3 py-2 text-sm font-medium text-fg",
            !(backdropOn && look.transparentHeader) && "border-b border-line bg-surface-1",
          )}
        >
          {group ? (
            <AvatarGroup people={[{ name: sera.name, src: sera.avatar }, { name: hunter.name, src: hunter.avatar }]} size="sm" />
          ) : (
            <Avatar name={sera.name} src={sera.avatar} size="sm" />
          )}
          <span className="truncate">{group ? t("previewGroupName") : sera.name}</span>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto p-3">
          {message("a1", "assistant", sera, t("sheSetsTheLanternDownYouHeardThatTooRightTheOldKeyIsStillWarm"), details)}
          {group
            ? message("a2", "assistant", hunter, t("iNodSlowlyThenWeGoNow"))
            : message("u1", "user", hunter, t("iNodSlowlyThenWeGoNow"))}
          {group && message("u1", "user", { name: t("previewYou") }, t("previewGroupReply"))}
          {actions ? (
            <ChatAppearanceProvider value={look}>
              <MessageActionsContext.Provider value={previewActions}>
                <PreviewReply numbers={{ model: samples.model, input: format.format(3812), output: format.format(412), total: format.format(4224), ttft: format.format(0.8), tps: format.format(38), mtp: format.format(71) }}>
                  {(extra) => message("a3", "assistant", sera, t("previewFollowUp"), undefined, extra, <RegenerateButton message={previewMessage} />)}
                </PreviewReply>
              </MessageActionsContext.Provider>
            </ChatAppearanceProvider>
          ) : (
            message("a3", "assistant", sera, t("previewFollowUp"))
          )}
        </div>
        <div className="shrink-0 p-3">
          {group && look.participantsBarEnabled && (
            <ChatAppearanceProvider value={look}>
              <ParticipantsBar
                members={members}
                draft={draft}
                setDraft={setDraft}
                disabled={false}
                director={{ behavior: "cue", selectedId: selected, wiggle: 0 }}
                onSelect={(member) => setSelected(member.id)}
                onToggleMute={(member, value) => setMuted((current) => value ? [...current, member.id] : current.filter((id) => id !== member.id))}
              />
            </ChatAppearanceProvider>
          )}
          <Composer
            value={draft}
            onChange={setDraft}
            onSend={() => {}}
            placeholder={t(group ? "messageGroup" : "messageSeraphine")}
            fontSize={look.composerFontSize}
            {...(look.footerInputColorHex ? { color: look.footerInputColorHex } : {})}
          />
        </div>
      </Surface>
    </div>
  );
}

function ColorRow({
  phone,
  title,
  icon: rowIcon,
  value,
  fallback,
  onChange,
  checkContrast = true,
  own,
}: {
  phone: boolean;
  title: string;
  icon?: ReactNode;
  value: string | null;
  fallback: string;
  checkContrast?: boolean;
  own?: SettingOwn;
  onChange: (value: string | null) => void;
}) {
  const { t } = useTranslation("customization");
  const { theme } = useTheme();
  const low = checkContrast && value !== null && contrastRatio(value, theme.colors.surface) < 4.5;
  return (
    <Row
      phone={phone}
      title={title}
      icon={rowIcon}
      description={low && t("lowContrast", { ratio: contrastRatio(value, theme.colors.surface).toFixed(1) })}
      {...(low ? { tone: "warning" as const } : {})}
      own={own ?? { set: value !== null, resetLabel: t("resetColor", { title }), reset: () => onChange(null) }}
      control={
        <Field label={<span className="sr-only">{title}</span>} className="space-y-0">
          <ColorPicker {...(phone ? { className: "w-full" } : {})} value={value ?? fallback} onChange={onChange} />
        </Field>
      }
    />
  );
}

export function ChatSettings({
  look,
  set,
  phone,
  onReset,
  group = false,
  groupView = group,
  resetField,
  overridden,
  ownLabel,
  resetLabel,
  onCopy,
}: {
  look: ChatLook;
  set: Set;
  phone: boolean;
  onReset: () => void;
  onCopy?: () => void;
  group?: boolean;
  groupView?: boolean;
  resetField?: (key: keyof ChatLook) => void;
  overridden?: (key: keyof ChatLook) => boolean;
  ownLabel?: string;
  resetLabel?: (title: string) => string;
}) {
  const { t } = useTranslation("customization");
  const { theme } = useTheme();
  const actionLabels = useActionLabels();
  const isOwn = (key: keyof ChatLook) => overridden?.(key) === true;
  const own = (key: keyof ChatLook, title: string): SettingOwn | undefined =>
    overridden && ownLabel
      ? { set: isOwn(key), label: ownLabel, resetLabel: resetLabel?.(title) ?? t("controls.reset"), reset: () => resetField?.(key) }
      : undefined;
  const ownProp = (key: keyof ChatLook, title: string) => {
    const value = own(key, title);
    return value ? { own: value } : {};
  };
  const SIZE3 = opts([
    ["small", t("small")],
    ["medium", t("medium")],
    ["large", t("large")],
  ] as const);
  const SPACING3 = opts([
    ["tight", t("tight")],
    ["normal", t("normal")],
    ["relaxed", t("relaxed")],
  ] as const);
  const ALIGN3 = opts([
    ["left", t("left")],
    ["center", t("center")],
    ["right", t("right")],
  ] as const);
  const row = <K extends keyof ChatLook>(
    key: K,
    title: string,
    options: Opt<Extract<ChatLook[K], string>>,
    rowIcon?: ReactNode,
    description?: string,
  ) => (
    <Row
      phone={phone}
      icon={rowIcon}
      title={title}
      description={description}
      {...ownProp(key, title)}
      control={
        <Pick
          label={title}
          native={phone}
          block={phone}
          menu={options.length > 3}
          value={look[key] as Extract<ChatLook[K], string>}
          options={options}
          onChange={(v) => set(key, v as ChatLook[K])}
        />
      }
    />
  );
  const toggle = (
    key: keyof ChatLook,
    title: string,
    description?: string,
    rowIcon?: ReactNode,
  ) => (
    <Row
      phone={false}
      icon={rowIcon}
      title={title}
      description={description}
      {...ownProp(key, title)}
      control={<Switch checked={look[key] as boolean} onChange={(v) => set(key, v as never)} aria-label={title} />}
    />
  );

  const actionOption = <T extends MessageButton>(id: T) => {
    const Glyph = id === "versions" ? ChevronsLeftRight : actionIcons[id as MessageAction];
    return { value: id, label: id === "versions" ? t("versionButtons") : actionLabels[id as MessageAction], icon: <Glyph size={icon.md} /> };
  };
  const several = <T extends string>(
    key: keyof ChatLook,
    title: string,
    options: SelectMenuOption<T>[],
    rowIcon: ReactNode,
    description?: string,
  ) => (
    <Row
      phone={phone}
      icon={rowIcon}
      title={title}
      description={description}
      {...ownProp(key, title)}
      control={
        <SelectMenu<T>
          multiple
          className="w-40"
          menuClassName="w-64"
          maxLabels={1}
          placeholder={t("none")}
          value={look[key] as T[]}
          options={options}
          onChange={(value) => set(key, options.map((option) => option.value).filter((entry) => value.includes(entry)) as never)}
        />
      }
    />
  );

  const spoken = look.messageTextColorHex ?? look.plainTextColorHex ?? theme.colors.fg;
  const quietStrength = parseFloat(themeToVars(theme)["--color-fg-2"]?.match(/[\d.]+(?=%)/)?.[0] ?? "100") / 100;
  const textColors = [
    { key: "messageTextColorHex", title: t("allMessageText"), fallback: theme.colors.fg, sample: SAMPLE },
    { key: "plainTextColorHex", title: t("plainText"), fallback: look.messageTextColorHex ?? theme.colors.fg, sample: SAMPLE },
    { key: "italicTextColorHex", title: t("italicActions"), fallback: spoken, sample: <em>{SAMPLE}</em> },
    { key: "quotedTextColorHex", title: t("quotesDialogue"), fallback: spoken, sample: `“${SAMPLE}”` },
    {
      key: "inlineCodeTextColorHex",
      title: t("inlineCode"),
      fallback: look.messageTextColorHex ?? mixHex(theme.colors.surface, theme.colors.fg, quietStrength),
      sample: <code className="font-mono">{SAMPLE}</code>,
    },
  ] as const;

  return (
    <div className="space-y-7">
      <ListGroup label={t("text")}>
        {row(
          "fontSize",
          t("textSize"),
          opts([
            ["small", t("small")],
            ["medium", t("medium")],
            ["large", t("large")],
            ["xlarge", t("extraLarge")],
          ] as const),
          <Type size={icon.lg} />,
        )}
        {row("lineSpacing", t("lineSpacing"), SPACING3, <AlignCenter size={icon.lg} />)}
        {!group && row(
          "composerFontSize",
          t("composerTextSize"),
          opts([
            ["small", t("small")],
            ["medium", t("medium")],
            ["large", t("large")],
            ["xlarge", t("extraLarge")],
          ] as const),
          <Type size={icon.lg} />,
          t("theBoxYouTypeIn"),
        )}
      </ListGroup>

      <ListGroup label={t("bubbles")}>
        {row(
          "bubbleStyle",
          t("style"),
          opts([
            ["bordered", t("outline")],
            ["filled", t("filled")],
            ["minimal", t("noBubble")],
          ] as const),
          <MessageSquare size={icon.lg} />,
        )}
        {row(
          "bubbleRadius",
          t("corners"),
          opts([
            ["sharp", t("sharp")],
            ["rounded", t("rounded")],
            ["pill", t("round")],
          ] as const),
          <SquareRoundCorner size={icon.lg} />,
        )}
        {row(
          "bubbleMaxWidth",
          t("width"),
          opts([
            ["compact", t("narrow")],
            ["normal", t("normal")],
            ["wide", t("wide")],
          ] as const),
          <MoveHorizontal size={icon.lg} />,
        )}
        {row(
          "bubblePadding",
          t("padding"),
          opts([
            ["compact", t("tight")],
            ["normal", t("normal")],
            ["spacious", t("roomy")],
          ] as const),
          <Space size={icon.lg} />,
        )}
      </ListGroup>

      <ListGroup label={t("namesAndTime")}>
        {toggle(
          "showMessageAuthor",
          t("showNames"),
          t("theSpeakersNameOnEachMessage"),
          <User size={icon.lg} />,
        )}
        {toggle("showMessageTimestamp", t("showTime"), undefined, <Clock size={icon.lg} />)}
        {look.showMessageTimestamp &&
          row(
            "timestampFormat",
            t("timeFormat"),
            opts([
              ["relative", "2m ago"],
              ["time", "19:04"],
              ["time12", t("amPm")],
              ["datetime", t("oct241904")],
            ] as const),
          )}
        {(look.showMessageAuthor || look.showMessageTimestamp) &&
          row(
            "messageHeaderPlacement",
            t("placement"),
            opts([
              ["inside", t("inTheBubble")],
              ["above", t("aboveIt")],
              ["below", t("bottom")],
            ] as const),
          )}
      </ListGroup>

      <ListGroup label={t("replyDetails")}>
        <Row
          phone={phone}
          icon={<Info size={icon.lg} />}
          title={t("showUnderReplies")}
          description={t("modelTokenCountsAndSpeed")}
          {...ownProp("details", t("showUnderReplies"))}
          control={
            <SelectMenu<Detail>
              multiple
              className={phone ? "w-full" : "w-48"}
              placeholder={t("none")}
              value={look.details}
              options={DETAILS.map(({ value }) => ({ value, label: t(`details.${value}`) }))}
              onChange={(v) => set("details", v)}
            />
          }
        />
        {look.details.length > 0 &&
          row(
            "messageInfoPlacement",
            t("placement"),
            opts([
              ["belowHeader", t("underTheName")],
              ["belowHeaderOutside", t("underTheNameOutside")],
              ["insideBubble", t("inTheBubble")],
              ["belowBubble", t("underTheBubble")],
            ] as const),
          )}
        {look.details.length > 0 && row("messageInfoSize", t("size"), SIZE3)}
      </ListGroup>

      <ListGroup label={t("controls.messageActions")}>
        {toggle("showRegenerateButton", t("showRegenerateButton"), t("showRegenerateButtonHint"), <RefreshCw size={icon.lg} />)}
        {!phone && (
          <>
            {toggle("showMessageButtons", t("showMessageButtons"), t("showMessageButtonsHint"), <MessageSquare size={icon.lg} />)}
            {look.showMessageButtons && several("messageButtons", t("messageButtons"), MESSAGE_BUTTONS.map(actionOption), <RectangleEllipsis size={icon.lg} />)}
            {toggle("fullMenuOnRightClick", t("fullMenuOnRightClick"), t("fullMenuOnRightClickHint"), <SquareMenu size={icon.lg} />)}
            {!look.fullMenuOnRightClick && (
              <>
                {several("messageMenuActions", t("messageMenu"), MESSAGE_ACTIONS.map(actionOption), <MousePointerClick size={icon.lg} />)}
                {several(
                  "messageMenuInfo",
                  t("messageMenuInfo"),
                  DETAILS.map(({ value }) => ({ value, label: t(`details.${value}`) })),
                  <Info size={icon.lg} />,
                  t("modelTokenCountsAndSpeed"),
                )}
              </>
            )}
          </>
        )}
      </ListGroup>

      <ListGroup label={t("layout")}>
        {row("messageGap", t("spaceBetweenMessages"), SPACING3, <Layers size={icon.lg} />)}
        {row(
          "avatarShape",
          t("avatars"),
          opts([
            ["circle", t("circle")],
            ["rounded", t("square")],
            ["hidden", t("hidden")],
          ] as const),
          <User size={icon.lg} />,
        )}
        {look.avatarShape !== "hidden" && row("avatarSize", t("avatarSize"), SIZE3)}
      </ListGroup>

      {groupView && <ListGroup label={t("participantsBar")}>
        {toggle("participantsBarEnabled", t("showParticipantsBar"), t("showParticipantsBarHint"), <Users size={icon.lg} />)}
        {look.participantsBarEnabled && (
          <>
            {row("participantsBarAvatarSize", t("avatarSize"), SIZE3, <User size={icon.lg} />)}
            {row(
              "participantsBarAvatarShape",
              t("barAvatarShape"),
              opts([
                ["round", t("barRound")],
                ["boxed", t("barBoxed")],
                ["rounded_box", t("barRoundedBox")],
              ] as const),
              <SquareRoundCorner size={icon.lg} />,
            )}
            {row(
              "participantsBarBackground",
              t("barBackground"),
              opts([
                ["solid", t("solid")],
                ["fading", t("barFading")],
                ["transparent", t("barTransparent")],
              ] as const),
              <Image size={icon.lg} />,
            )}
            {row("participantsBarGap", t("barSpacing"), SPACING3, <Space size={icon.lg} />)}
            {row("participantsBarAlign", t("alignment"), ALIGN3, <AlignCenter size={icon.lg} />)}
            {row(
              "participantsBarHintPosition",
              t("barHint"),
              opts([
                ["top", t("barHintTop")],
                ["bottom", t("barHintBottom")],
                ["hidden", t("hidden")],
              ] as const),
              <Info size={icon.lg} />,
            )}
          </>
        )}
      </ListGroup>}

      {!phone && (
        <ListGroup label={t("chatColumn")}>
          {row(
            "chatColumnWidth",
            t("width"),
            opts([
              ["narrow", t("narrow")],
              ["normal", t("normal")],
              ["wide", t("wide")],
              ["xl", t("extraWide")],
              ["full", t("fullWindow")],
              ["custom", t("custom")],
            ] as const),
            <Columns3 size={icon.lg} />,
          )}
          {look.chatColumnWidth === "custom" && (
            <Row
              phone={phone}
              title={t("customWidth")}
              description={t("400To2400Pixels")}
              {...ownProp("chatColumnWidthPx", t("customWidth"))}
              control={
                <NumberInput
                  className={phone ? "w-full" : "w-32"}
                  value={look.chatColumnWidthPx}
                  min={400}
                  max={2400}
                  step={40}
                  onChange={(v) => set("chatColumnWidthPx", v ?? 960)}
                />
              }
            />
          )}
          {look.chatColumnWidth !== "full" && row("chatColumnAlign", t("position"), ALIGN3)}
          {look.chatColumnWidth !== "full" &&
            toggle("chatHeaderMoves", t("headerFollowsTheColumn"))}
          {look.chatColumnWidth !== "full" &&
            toggle("chatFooterMoves", t("composerFollowsTheColumn"))}
          {look.chatColumnWidth !== "full" &&
            toggle("chatWidgetAreaEnabled", t("widgetsBesideTheChat"), t("widgetsBesideTheChatHint"))}
          {look.chatColumnWidth !== "full" &&
            look.chatWidgetAreaEnabled &&
            look.chatColumnAlign === "center" &&
            row(
              "chatWidgetCenterMode",
              t("widgetSides"),
              opts([
                ["both", t("both")],
                ["left", t("left")],
                ["right", t("right")],
              ] as const),
            )}
        </ListGroup>
      )}

      <section className="space-y-2">
        <ListGroup label={t("colors")}>
          <Row
            phone={phone}
            icon={<Palette size={icon.lg} />}
            title={t("yourMessages")}
            {...ownProp("userBubbleColor", t("yourMessages"))}
            control={
              <Pick
                label={t("yourMessages")}
                menu
                native={phone}
                block={phone}
                value={look.userBubbleColor}
                options={opts([
                  ["accent", t("accent")],
                  ["info", t("info")],
                  ["secondary", t("secondary")],
                  ["warning", t("warning")],
                  ["custom", t("custom")],
                ] as const)}
                onChange={(v) => set("userBubbleColor", v)}
              />
            }
          />
          {look.userBubbleColor === "custom" && (
            <ColorRow
            phone={phone}
              checkContrast={false}
              title={t("yourBubbleColor")}
              value={look.userBubbleColorHex}
              {...ownProp("userBubbleColorHex", t("yourBubbleColor"))}
              fallback={theme.colors.accent}
              onChange={(v) => set("userBubbleColorHex", v)}
            />
          )}
          <Row
            phone={phone}
            icon={<Palette size={icon.lg} />}
            title={t("characterMessages")}
            {...ownProp("assistantBubbleColor", t("characterMessages"))}
            control={
              <Pick
                label={t("characterMessages")}
                menu
                native={phone}
                block={phone}
                value={look.assistantBubbleColor}
                options={opts([
                  ["neutral", t("neutral")],
                  ["accent", t("accent")],
                  ["info", t("info")],
                  ["secondary", t("secondary")],
                  ["custom", t("custom")],
                ] as const)}
                onChange={(v) => set("assistantBubbleColor", v)}
              />
            }
          />
          {look.assistantBubbleColor === "custom" && (
            <ColorRow
            phone={phone}
              checkContrast={false}
              title={t("characterBubbleColor")}
              value={look.assistantBubbleColorHex}
              {...ownProp("assistantBubbleColorHex", t("characterBubbleColor"))}
              fallback={themeToVars(theme)["--color-surface-1"] ?? theme.colors.surface}
              onChange={(v) => set("assistantBubbleColorHex", v)}
            />
          )}
          <ColorRow
            phone={phone}
            checkContrast={false}
            title={t("composer")}
            icon={<TextCursorInput size={icon.lg} />}
            value={look.footerInputColorHex}
              {...ownProp("footerInputColorHex", t("composer"))}
            fallback={themeToVars(theme)["--color-surface-el"] ?? theme.colors.surface}
            onChange={(v) => set("footerInputColorHex", v)}
          />
        </ListGroup>
        <Collapsible
          title={t("textColors")}
          description={t("narrationDialogueAndCodeCanEachHaveTheirOwnColor")}
          variant="panel"
          contentClassName="divide-y divide-line p-0"
        >
          {textColors.map(({ key, title, fallback, sample }) => (
            <ColorRow
              key={key}
              phone={phone}
              icon={<span aria-hidden="true" className="text-sm" style={{ color: look[key] ?? fallback }}>{sample}</span>}
              title={title}
              value={look[key]}
              {...ownProp(key, title)}
              fallback={fallback}
              onChange={(v) => set(key, v)}
            />
          ))}
        </Collapsible>
      </section>

      <section className="space-y-2">
        <ListGroup label={t("backgroundImage")}>
          {toggle("transparentHeader", t("seethroughHeader"), undefined, <Image size={icon.lg} />)}
          <Row
            phone={phone}
            title={t("dim")}
            {...ownProp("backgroundDim", t("dim"))}
            control={
              <Slider
                className={phone ? "w-full" : "w-40"}
                value={look.backgroundDim}
                min={0}
                max={80}
                onChange={(v) => set("backgroundDim", v)}
                showValue={(v) => t("percent", { value: v })}
                aria-label={t("dim")}
              />
            }
          />
          <Row
            phone={phone}
            title={t("blur")}
            {...ownProp("backgroundBlur", t("blur"))}
            control={
              <Slider
                className={phone ? "w-full" : "w-40"}
                value={look.backgroundBlur}
                min={0}
                max={20}
                onChange={(v) => set("backgroundBlur", v)}
                showValue={(v) => t("pixels", { value: v })}
                aria-label={t("blur")}
              />
            }
          />
          <Row
            phone={phone}
            title={t("bubbleOpacity")}
            {...ownProp("bubbleOpacity", t("bubbleOpacity"))}
            control={
              <Slider
                className={phone ? "w-full" : "w-40"}
                value={look.bubbleOpacity}
                min={20}
                max={100}
                onChange={(v) => set("bubbleOpacity", v)}
                showValue={(v) => t("percent", { value: v })}
                aria-label={t("bubbleOpacity")}
              />
            }
          />
          {row(
            "bubbleBlur",
            t("bubbleBlur"),
            opts([
              ["none", t("none")],
              ["light", t("blurLight")],
              ["medium", t("medium")],
              ["heavy", t("heavy")],
            ] as const),
          )}
          {row(
            "textMode",
            t("textOverTheImage"),
            opts([
              ["auto", t("automatic")],
              ["light", t("light")],
              ["dark", t("dark")],
            ] as const),
            <Bold size={icon.lg} />,
          )}
        </ListGroup>
        <Text variant="hint" className="px-1">
          {t("onlyAppliesWhenACharacterHasABackgroundImage")}
        </Text>
      </section>

      <div className="flex flex-wrap items-center justify-between gap-3 px-1">
        <Text variant="hint" className="max-w-md">
          {t("inheritanceHint")}
        </Text>
        <div className="flex flex-wrap items-center gap-1">
          {onCopy && (
            <Button variant="ghost" size="sm" leading={<Copy size={icon.sm} />} onClick={onCopy}>
              {t("copyFromNormalChat")}
            </Button>
          )}
          <Button variant="ghost" size="sm" leading={<RotateCcw size={icon.sm} />} onClick={onReset}>
            {t("resetChatLook")}
          </Button>
        </div>
      </div>
    </div>
  );
}
