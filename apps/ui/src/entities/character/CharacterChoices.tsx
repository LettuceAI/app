import { Avatar, ChoiceCard, Skeleton } from "@lettuceai/crisp";
import { plainText } from "@/shared/formatting/plainText";

export interface CharacterChoice {
  id: string;
  name: string;
  description: string | null;
  avatar: { url: string } | null;
}

const grid = "grid grid-cols-1 gap-2 @3xl:grid-cols-2 @6xl:grid-cols-3";

export function CharacterChoicesSkeleton() {
  return <div className={grid}>
    {Array.from({ length: 6 }, (_, card) => <div key={card} className="flex items-center gap-3 rounded-2xl border border-line bg-surface-1 p-3">
      <Skeleton shape="block" className="h-10 w-10 shrink-0" />
      <div className="min-w-0 flex-1 space-y-1.5"><Skeleton className="h-4 w-28" /><Skeleton className="h-3.5 w-4/5" /></div>
    </div>)}
  </div>;
}

export function CharacterChoices({ choices, selected, locked = [], disabled = false, onPick }: {
  choices: readonly CharacterChoice[];
  selected: readonly string[];
  locked?: readonly string[];
  disabled?: boolean;
  onPick: (id: string) => void;
}) {
  return <div className={grid}>
    {choices.map((character) => <ChoiceCard
      key={character.id}
      selected={selected.includes(character.id)}
      indicator="checkbox"
      disabled={disabled || locked.includes(character.id)}
      icon={<Avatar className="h-full w-full rounded-xl border-0" src={character.avatar?.url ?? null} name={character.name} size="md" />}
      title={<span className="block truncate">{character.name}</span>}
      description={character.description ? <span className="line-clamp-1">{plainText(character.description)}</span> : undefined}
      className="p-3"
      onClick={() => onPick(character.id)}
    />)}
  </div>;
}
