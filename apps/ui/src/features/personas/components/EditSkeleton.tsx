import { BookOpen } from "lucide-react";
import { useLocation } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { cn, icon, ListGroup, ListRow, Page, Skeleton } from "@lettuceai/crisp";
import { usePageLayout } from "@/shared/hooks/usePageLayout";
import { FieldSkeleton, FormSkeleton, IdentitySkeleton } from "@/shared/ui/skeletons";
import { PersonaActions } from "./PersonaActions";

const idle = () => {};

export function EditSkeleton({ onBack }: { onBack: () => void }) {
  const { t } = useTranslation("personas");
  const { t: common } = useTranslation();
  const { phone } = usePageLayout();
  const name = useLocation({ select: (location) => location.state.entityName });
  return <Page
    title={name || t("edit.title")}
    onBack={onBack}
    backLabel={t("edit.backToLibrary")}
    padding="none"
    contentClassName={cn("pb-10 pt-5", phone ? "px-4" : "px-6")}
    actions={<PersonaActions busy onExport={idle} onDelete={idle} />}
  >
    <FormSkeleton
      start={<>
        <IdentitySkeleton>
          <FieldSkeleton label={t("identity.name")} required hint={t("identity.nameHint")} />
          <FieldSkeleton label={t("identity.nickname")} hint={t("identity.nicknameHint")} />
        </IdentitySkeleton>
        <FieldSkeleton label={t("about.description")} required rows={8} hint={t("about.descriptionHint", { char: "{{char}}", user: "{{user}}" })} />
      </>}
      end={<>
        <FieldSkeleton label={t("about.intro")} rows={3} hint={t("about.introHint")} />
        <ListGroup><ListRow title={t("identity.default")} description={t("identity.defaultBody")} trailing={<Skeleton className="h-6 w-10 rounded-full" />} /></ListGroup>
        <ListGroup><ListRow icon={<BookOpen size={icon.lg} />} title={t("extras.lorebooks")} description={<Skeleton className="h-4 w-20" />} /></ListGroup>
        <FieldSkeleton label={common("designReferences.note")} rows={4} hint={common("designReferences.noteHint")} />
      </>}
    />
  </Page>;
}
