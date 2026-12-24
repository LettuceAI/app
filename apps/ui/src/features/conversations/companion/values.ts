import type { CompanionRelationshipDefaults, FeelingChange, RelationshipChange } from "@/api/generated/bindings";

export const axes = ["closeness", "trust", "affection", "tension", "stability"] as const;
export type Axis = (typeof axes)[number];
export const feelingIds = ["joy", "warmth", "affection", "sadness", "anger", "fear"] as const;

/** Relationship values are stored from -1 to 1 and shown in points of a thousand. */
export const relationshipPoints = 1000;

export function points(value: number): number {
  return Math.round(value * relationshipPoints);
}

export function signed(value: number, locale: string): string {
  return new Intl.NumberFormat(locale, { signDisplay: "exceptZero", maximumFractionDigits: 0 }).format(points(value));
}

/** Where a bond axis stands; tension has no negative side and carries no sign. */
export function axisLevel(axis: Axis, value: number, locale: string): string {
  return axis === "tension" ? new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }).format(points(value)) : signed(value, locale);
}

/** A change of a feeling, which already counts in points of a hundred. */
export function signedLevel(value: number, locale: string): string {
  return new Intl.NumberFormat(locale, { signDisplay: "exceptZero", maximumFractionDigits: 0 }).format(Math.round(value));
}

/** How full a feeling is, in points of a hundred. */
export function level(value: number, locale: string): string {
  return new Intl.NumberFormat(locale, { maximumFractionDigits: 0 }).format(Math.round(value));
}

/** A label's steps for one feeling, which can be half a step. */
export function signedStep(value: number, locale: string): string {
  return new Intl.NumberFormat(locale, { signDisplay: "exceptZero", maximumFractionDigits: 1 }).format(value);
}

export function changedFeelings(feelings: FeelingChange) {
  return numericEntries(feelings).filter(([, value]) => Math.round(value) !== 0);
}

export function numericEntries<T extends Record<string, number | null>>(values: T): [keyof T & string, number][] {
  return Object.entries(values).flatMap(([key, value]) => value !== null && Number.isFinite(value) ? [[key as keyof T & string, value] as [keyof T & string, number]] : []);
}

export function dataLabel(value: string): string {
  const words = value.replace(/^emotion:/, "").replaceAll("_", " ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}

export function referenceFor(axis: Axis, defaults: CompanionRelationshipDefaults): number | null {
  return axis === "stability" ? null : defaults[axis];
}

export function changedAxes(relationship: RelationshipChange) {
  return numericEntries(relationship).filter(([, value]) => points(value) !== 0);
}

export const stanceAxes = ["closeness", "trust", "affection", "tension"] as const;

export function closenessBand(value: number): "low" | "mid" | "high" {
  return value < -1 / 3 ? "low" : value > 1 / 3 ? "high" : "mid";
}

/** Whether an effect changed anything a person can see: a bond axis or a feeling. */
export function changesSomething(effect: { relationship: RelationshipChange | null; feelings: FeelingChange }): boolean {
  return (effect.relationship !== null && changedAxes(effect.relationship).length > 0) || changedFeelings(effect.feelings).length > 0;
}
