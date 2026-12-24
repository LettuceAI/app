import { useState } from "react";
import { Users } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Avatar, icon, ListChoiceGroup, ListChoiceRow, SearchField, Sheet, Text } from "@lettuceai/crisp";

export interface Speaker {
  id: string;
  name: string;
  avatar: string | null;
  characterId: string | null;
  description?: string | null;
  muted: boolean;
}

export interface SpeakerSheetProps {
  open: boolean;
  purpose?: "speak" | "branch" | "regenerate";
  selectedId?: string | null;
  originalName?: string;
  speakers: readonly Speaker[];
  onClose: () => void;
  onPick: (speaker: Speaker | null) => void;
}

export function SpeakerSheet({ open, purpose = "speak", speakers, selectedId, originalName, onClose, onPick }: SpeakerSheetProps) {
  const { t } = useTranslation("conversations");
  const [query, setQuery] = useState("");
  const [wasOpen, setWasOpen] = useState(open);
  if (open !== wasOpen) {
    setWasOpen(open);
    if (open) setQuery("");
  }
  const needle = query.trim().toLocaleLowerCase();
  const shown = speakers.filter((speaker) => speaker.name.toLocaleLowerCase().includes(needle));
  const pick = (speaker: Speaker | null) => {
    onClose();
    onPick(speaker);
  };
  return (
    <Sheet open={open} onClose={onClose} size="sm" title={t(`speaker.${purpose}.title`)} description={t(`speaker.${purpose}.body`)}>
      <div className="space-y-3">
      {purpose === "regenerate" && speakers.length > 8 && <SearchField value={query} onChange={setQuery} placeholder={t("speaker.regenerate.search")} aria-label={t("speaker.regenerate.search")} />}
      <ListChoiceGroup aria-label={t(`speaker.${purpose}.title`)} className="mb-1">
        {purpose !== "branch" && (
          <ListChoiceRow
            selected={selectedId === null}
            icon={<Users size={icon.lg} />}
            title={t(purpose === "regenerate" ? "speaker.regenerate.same" : "speaker.auto")}
            description={purpose === "regenerate" ? originalName : t("speaker.autoBody")}
            onClick={() => pick(null)}
          />
        )}
        {shown.map((speaker) => (
          <ListChoiceRow
            key={speaker.id}
            selected={selectedId === speaker.id}
            icon={<Avatar className="h-full w-full rounded-lg border-0" src={speaker.avatar} name={speaker.name} size="sm" />}
            title={speaker.name}
            {...(speaker.muted && purpose !== "branch" ? { description: t("speaker.muted") } : {})}
            onClick={() => pick(speaker)}
          />
        ))}
      </ListChoiceGroup>
      {query && shown.length === 0 && <Text variant="hint">{t("speaker.regenerate.noMatches")}</Text>}
      </div>
    </Sheet>
  );
}
