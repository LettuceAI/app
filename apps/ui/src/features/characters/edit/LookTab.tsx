import { useTranslation } from "react-i18next";
import { ListGroup } from "@lettuceai/crisp";
import { SceneLora } from "@/entities/image-input/SceneLora";
import { DesignReferences } from "@/shared/ui/DesignReferences";
import { AvatarLibraryButton } from "@/entities/image-input";
import { CardStyleRows } from "../components/CardStyleRows";
import { draftSetters } from "../components/draft-setters";
import { BannerAvatarHint, CardPreview, ImageField } from "../components/ImageFields";
import { useImagePicker } from "../components/use-image-picker";
import type { StepProps } from "../components/step-props";
import { withImage, withReferences } from "../data/form";

export function LookTab({ api, form, update }: StepProps) {
  const { t } = useTranslation("characters");
  const { picking, choose, chooseFromLibrary, libraryPicker, repositionBanner, cropEditor } = useImagePicker(api, update, form);
  const { setProfile } = draftSetters(update);
  const { images } = form;
  const image = (slot: "banner" | "background", title: string, hint: string) => <ImageField {...(slot === "banner" ? { onReposition: () => void repositionBanner(), actions: <AvatarLibraryButton banner disabled={picking} onClick={() => chooseFromLibrary("banner")} /> } : {})} title={title} hint={hint} image={images[slot]} busy={picking} onChoose={() => void choose(slot)} onRemove={() => update((current) => withImage(current, slot, null))} />;
  return <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-2 @4xl:gap-x-10">
    {cropEditor}
    {libraryPicker}
    <div className="min-w-0 space-y-6">
      <CardPreview api={api} form={form} />
      <ListGroup>
        <CardStyleRows api={api} form={form} update={update} inline />
      </ListGroup>
      <BannerAvatarHint form={form} />
      {form.draft.presentation.card_style === "banner" && image("banner", t("identity.banner"), t("identity.bannerBody"))}
    </div>
    <div className="min-w-0 space-y-6">
      {image("background", t("identity.background"), t("identity.backgroundBody"))}
      <div className="@container">
        <DesignReferences
          api={api}
          note={form.draft.profile.design_description ?? ""}
          onNoteChange={(design_description) => setProfile({ design_description })}
          references={form.references}
          onReferencesChange={(change) => update((current) => withReferences(current, change(current.references)))}
        />
        <SceneLora api={api} value={form.draft.image_recommendation} onChange={(image_recommendation) => update((current) => ({ ...current, draft: { ...current.draft, image_recommendation } }))} />
      </div>
    </div>
  </div>;
}
