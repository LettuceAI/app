import { useTranslation } from "react-i18next";
import { CharacterCard, cn, InlineMarkdown, relativeTime, useLongPress, type Point } from "@lettuceai/crisp";
import type { ApiClient } from "@/api/client";
import type { CharacterSummary, ConversationSummary } from "@/api/generated/bindings";
import { useCardColors } from "../data/gradient";

export interface HomeCharacterCardProps {
  api: ApiClient;
  character: CharacterSummary;
  latest?: ConversationSummary | null;
  onOpen: () => void;
  onMenu: (point?: Point) => void;
  held: boolean;
}

export function HomeCharacterCard({ api, character, latest, onOpen, onMenu, held }: HomeCharacterCardProps) {
  const { t, i18n } = useTranslation("home");
  const colors = useCardColors(api, character);
  const line = latest?.last_message_preview || character.description;
  const press = useLongPress(onMenu);
  return (
    <CharacterCard
      name={character.name}
      description={line ? <InlineMarkdown>{line}</InlineMarkdown> : t("noDescription")}
      avatar={character.avatar?.url ?? null}
      banner={character.banner?.url ?? null}
      gradient={colors?.css ?? null}
      fg={colors?.fg ?? null}
      fgMuted={colors?.fgMuted ?? null}
      {...(latest ? { trailing: <span className="shrink-0 self-start text-2xs tabular-nums text-fg-3">{relativeTime(latest.updated_at, undefined, i18n.language)}</span> } : {})}
      variant={character.card_style === "banner" ? "banner" : "row"}
      aria-haspopup="dialog"
      {...press.handlers}
      onClick={press.guardClick(onOpen)}
      className={cn(held && "ring-2 ring-fg/40")}
    />
  );
}
