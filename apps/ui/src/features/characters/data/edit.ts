import type { AssetRef, CharacterView_Serialize, LibraryCharacterMediaSlot, LibraryLorebookBinding } from "@/api/generated/bindings";
import { appearanceFields, characterAppearance, withCharacterAppearance } from "@/features/groups";
import { draftToSave, enteredDraft, withBanner, withImage, withReferences, type CharacterForm } from "./form";

export type EditTab = "profile" | "scenes" | "chat" | "look" | "appearance" | "soul";

export const editTabs: readonly EditTab[] = ["profile", "soul", "scenes", "chat", "look", "appearance"];

export function lorebookIds(bindings: LibraryLorebookBinding[]): string[] {
  return [...bindings].sort((a, b) => a.ordinal - b.ordinal).map((binding) => binding.lorebook_id);
}

export function formFromView(view: CharacterView_Serialize, lorebooks: string[]): CharacterForm {
  const assets = new Map<string, AssetRef>(view.assets.map((asset) => [asset.asset_id, asset]));
  const images: Partial<Record<LibraryCharacterMediaSlot, AssetRef>> = {};
  const references: AssetRef[] = [];
  for (const link of [...view.draft.media].sort((a, b) => a.ordinal - b.ordinal)) {
    const asset = assets.get(link.asset_id);
    if (!asset) continue;
    if (link.slot === "design_reference") references.push(asset);
    else images[link.slot] = asset;
  }
  const sourceId = view.draft.presentation.banner_source_asset_id;
  return { draft: view.draft, images, references, lorebookIds: lorebooks, bannerSource: sourceId ? assets.get(sourceId) ?? null : null, sceneAssets: view.assets };
}

function characterPart(form: CharacterForm): string {
  const draft = { ...draftToSave(form), scenes: enteredDraft(form.draft).scenes };
  const media = [...draft.media].sort((a, b) => a.slot.localeCompare(b.slot) || a.ordinal - b.ordinal);
  return JSON.stringify({ ...draft, media });
}

export function characterChanged(draft: CharacterForm, baseline: CharacterForm): boolean {
  return characterPart(draft) !== characterPart(baseline);
}

export function lorebooksChanged(draft: CharacterForm, baseline: CharacterForm): boolean {
  return draft.lorebookIds.join("\n") !== baseline.lorebookIds.join("\n");
}

export function isDirty(draft: CharacterForm, baseline: CharacterForm): boolean {
  return characterChanged(draft, baseline) || lorebooksChanged(draft, baseline);
}

const same = (left: unknown, right: unknown) => JSON.stringify(left) === JSON.stringify(right);

function editedFields<T extends object>(draft: T, old: T, fresh: T): T {
  const next = { ...fresh };
  for (const key of Object.keys(draft) as (keyof T)[]) {
    if (!same(draft[key], old[key])) next[key] = draft[key];
  }
  return next;
}

export function rebaseCharacter(form: CharacterForm, old: CharacterForm, fresh: CharacterForm, preferences: Record<string, unknown>): CharacterForm {
  const draft = editedFields(form.draft, old.draft, fresh.draft);
  draft.profile = editedFields(form.draft.profile, old.draft.profile, fresh.draft.profile);
  draft.provenance = editedFields(form.draft.provenance, old.draft.provenance, fresh.draft.provenance);
  draft.defaults = editedFields(form.draft.defaults, old.draft.defaults, fresh.draft.defaults);
  draft.presentation = editedFields(form.draft.presentation, old.draft.presentation, fresh.draft.presentation);
  const before = characterAppearance(old.draft.presentation);
  const edited = characterAppearance(form.draft.presentation);
  if (!same(before, edited)) {
    const incoming = characterAppearance(fresh.draft.presentation);
    const fields = appearanceFields(incoming, preferences);
    const previous = appearanceFields(before, preferences);
    const local = appearanceFields(edited, preferences);
    const presentation = { ...incoming.presentation };
    for (const key of previous) if (!local.has(key)) fields.delete(key);
    for (const key of Object.keys(edited.presentation) as (keyof typeof presentation)[]) {
      if (!local.has(key) || (previous.has(key) && same(before.presentation[key], edited.presentation[key]))) continue;
      Object.assign(presentation, { [key]: edited.presentation[key] });
      fields.add(key);
    }
    draft.presentation = withCharacterAppearance(draft.presentation, { presentation, presentation_overrides: [...fields].sort() });
  }
  let next: CharacterForm = { ...fresh, draft: { ...draft, media: fresh.draft.media }, lorebookIds: lorebooksChanged(form, old) ? form.lorebookIds : fresh.lorebookIds };
  for (const slot of ["avatar_original", "banner", "background"] as const) {
    if (form.images[slot]?.asset_id === old.images[slot]?.asset_id) continue;
    const asset = form.images[slot];
    const crop = form.draft.presentation.banner_crop;
    next = slot === "banner" && asset && form.bannerSource && crop
      ? withBanner(next, { asset, source: form.bannerSource, crop })
      : withImage(next, slot, asset ?? null);
  }
  if (!same(form.references, old.references)) next = withReferences(next, form.references);
  if (!same(form.draft.scenes, old.draft.scenes)) next.sceneAssets = [...(fresh.sceneAssets ?? []), ...(form.sceneAssets ?? [])];
  return next;
}
