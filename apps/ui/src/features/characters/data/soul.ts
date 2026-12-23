import type { CompanionRegulationStyle, CompanionRelationshipDefaults, CompanionSoulConfigView, CompanionSoulDraft, CompanionSoulIdentity } from "@/api/generated/bindings";
import { hasSceneContent, sceneText, type SceneDraft } from "./form";

export type SoulTextKey = { [K in keyof CompanionSoulIdentity]: CompanionSoulIdentity[K] extends string ? K : never }[keyof CompanionSoulIdentity];

export const soulTextKeys: readonly SoulTextKey[] = ["essence", "traits", "backstory", "appearance", "goals", "likes", "voice", "relational_style", "vulnerabilities", "fears", "habits", "boundaries"];

const noticeableChange = 0.02;

export const regulationKeys = ["emotion_regulation", "emotionality", "conflict_behavior", "openness"] as const satisfies readonly (keyof CompanionRegulationStyle)[];
export type RegulationKey = (typeof regulationKeys)[number];

export const regulationOptions: { [K in RegulationKey]: readonly CompanionRegulationStyle[K][] } = {
  emotion_regulation: ["fast", "medium", "slow"],
  emotionality: ["even", "standard", "spirited"],
  conflict_behavior: ["stand_ground", "standard", "diplomatic"],
  openness: ["standard", "vocal"],
};

export const relationshipKeys = ["closeness", "trust", "affection", "tension"] as const satisfies readonly (keyof CompanionRelationshipDefaults)[];
export type RelationshipKey = (typeof relationshipKeys)[number];

/** Relationship values are stored from -1 to 1 and shown in points of a thousand. */
export const relationshipPoints = 1000;

export interface TextChange {
  key: SoulTextKey;
  now: string;
  proposed: string;
}

export type SettingChange =
  | { group: "regulation"; key: RegulationKey; now: string; proposed: string }
  | { group: "relationship"; key: RelationshipKey; now: number; proposed: number };

export interface SoulChanges {
  texts: TextChange[];
  settings: SettingChange[];
  facts: number;
  factsChanged: boolean;
}

export function soulDraftOf(config: CompanionSoulConfigView): CompanionSoulDraft {
  return { soul: config.soul, authored_facts: config.authored_facts, relationship_defaults: config.relationship_defaults };
}

export function openingContext(scenes: SceneDraft[]): string | null {
  const text = scenes
    .filter((scene) => hasSceneContent(scene) && sceneText(scene).trim())
    .slice(0, 3)
    .map((scene, index) => {
      const direction = scene.direction?.trim();
      const body = `Scene ${index + 1}\n${sceneText(scene).trim()}`;
      return direction ? `${body}\nDirection: ${direction}` : body;
    })
    .join("\n\n");
  return text || null;
}

function regulationChanges(now: CompanionRegulationStyle, proposed: CompanionRegulationStyle): SettingChange[] {
  return regulationKeys.flatMap((key): SettingChange[] => now[key] === proposed[key] ? [] : [{ group: "regulation", key, now: now[key], proposed: proposed[key] }]);
}

function relationshipChanges(now: CompanionRelationshipDefaults, proposed: CompanionRelationshipDefaults): SettingChange[] {
  return relationshipKeys.flatMap((key): SettingChange[] => {
    const before = now[key] ?? 0;
    const value = proposed[key];
    return value !== null && Math.abs(value - before) >= noticeableChange ? [{ group: "relationship", key, now: before, proposed: value }] : [];
  });
}

export function soulChanges(config: CompanionSoulConfigView, proposal: CompanionSoulDraft): SoulChanges {
  const texts = soulTextKeys.flatMap((key): TextChange[] => {
    const now = config.soul[key];
    const proposed = proposal.soul[key];
    return now.trim() !== proposed.trim() ? [{ key, now, proposed }] : [];
  });
  const settings = [
    ...regulationChanges(config.soul.regulation_style, proposal.soul.regulation_style),
    ...relationshipChanges(config.relationship_defaults, proposal.relationship_defaults),
  ];
  return { texts, settings, facts: proposal.authored_facts.length, factsChanged: JSON.stringify(proposal.authored_facts) !== JSON.stringify(config.authored_facts) };
}

export interface SoulSelection {
  texts: Partial<Record<SoulTextKey, string>>;
  settings: boolean;
  facts: boolean;
}

function mergedDefaults(now: CompanionRelationshipDefaults, proposed: CompanionRelationshipDefaults): CompanionRelationshipDefaults {
  const merged = { ...now };
  for (const key of relationshipKeys) if (proposed[key] !== null) merged[key] = proposed[key];
  return merged;
}

export function applySoulSelection(config: CompanionSoulConfigView, proposal: CompanionSoulDraft, selection: SoulSelection): CompanionSoulConfigView {
  const soul = { ...config.soul, ...selection.texts };
  if (selection.settings) soul.regulation_style = proposal.soul.regulation_style;
  return {
    ...config,
    soul,
    relationship_defaults: selection.settings ? mergedDefaults(config.relationship_defaults, proposal.relationship_defaults) : config.relationship_defaults,
    authored_facts: selection.facts ? proposal.authored_facts : config.authored_facts,
  };
}
