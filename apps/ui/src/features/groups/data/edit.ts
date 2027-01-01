import type { GroupView_Serialize } from "@/api/generated/bindings";
import { appearanceFields } from "./appearance";
import type { GroupForm } from "./form";

export const editSections = ["group", "members", "scene", "chat", "appearance"] as const;
export type EditSection = typeof editSections[number];

export interface GroupBaseline {
  id: string;
  revision: number;
  form: GroupForm;
}

export const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

export function formFromGroup(view: GroupView_Serialize, lorebookIds: string[]): GroupForm {
  return {
    draft: view.draft,
    background: view.assets.find((asset) => asset.asset_id === view.draft.background_asset_id) ?? null,
    lorebookIds,
    sceneAssets: view.assets,
    sceneSource: view.draft.starting_scene ? "custom" : "none",
  };
}

export function rebaseGroup(draft: GroupForm, old: GroupForm, fresh: GroupForm, preferences: Record<string, unknown>): GroupForm {
  const next = { ...fresh.draft };
  for (const key of Object.keys(draft.draft) as (keyof GroupForm["draft"])[]) {
    if (key === "presentation" || key === "presentation_overrides") continue;
    if (!same(draft.draft[key], old.draft[key])) Object.assign(next, { [key]: draft.draft[key] });
  }
  if (!same(draft.draft.presentation, old.draft.presentation) || !same(draft.draft.presentation_overrides, old.draft.presentation_overrides)) {
    const before = appearanceFields(old.draft, preferences);
    const edited = appearanceFields(draft.draft, preferences);
    const merged = appearanceFields(fresh.draft, preferences);
    next.presentation = { ...fresh.draft.presentation };
    for (const field of before) if (!edited.has(field)) merged.delete(field);
    for (const key of Object.keys(draft.draft.presentation) as (keyof GroupForm["draft"]["presentation"])[]) {
      if (!edited.has(key) || (before.has(key) && same(draft.draft.presentation[key], old.draft.presentation[key]))) continue;
      Object.assign(next.presentation, { [key]: draft.draft.presentation[key] });
      merged.add(key);
    }
    next.presentation_overrides = [...merged].sort();
  }
  const sceneChanged = !same(draft.draft.starting_scene, old.draft.starting_scene) || draft.sceneSource !== old.sceneSource;
  return {
    draft: next,
    background: draft.draft.background_asset_id !== old.draft.background_asset_id ? draft.background : fresh.background,
    lorebookIds: same(draft.lorebookIds, old.lorebookIds) ? fresh.lorebookIds : draft.lorebookIds,
    sceneSource: sceneChanged ? draft.sceneSource : fresh.sceneSource,
    sceneAssets: sceneChanged ? [...(fresh.sceneAssets ?? []), ...(draft.sceneAssets ?? [])] : fresh.sceneAssets ?? [],
  };
}
