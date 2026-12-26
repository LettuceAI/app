import { useLocation } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { cn, Page, Skeleton } from "@lettuceai/crisp";
import { usePageLayout } from "@/shared/hooks/usePageLayout";
import { FieldSkeleton, FormSkeleton, GroupsSkeleton, IdentitySkeleton, TabsSkeleton } from "@/shared/ui/skeletons";
import { editTabs, type EditTab } from "../data/edit";
import { CharacterActions } from "./CharacterActions";

const idle = () => {};

function ProfileSkeleton() {
  const { t } = useTranslation("characters");
  return <FormSkeleton
    start={<>
      <IdentitySkeleton>
        <FieldSkeleton label={t("identity.name")} required hint={t("identity.nameHint")} />
        <FieldSkeleton label={t("extras.nickname")} hint={t("extras.nicknameHint")} />
      </IdentitySkeleton>
      <FieldSkeleton label={t("details.definition")} required rows={8} className="@4xl:min-h-96" hint={t("details.definitionHint", { char: "{{char}}", user: "{{user}}" })} />
    </>}
    end={<>
      <FieldSkeleton label={t("identity.mode")} hint={<Skeleton className="h-5 w-64 max-w-full" />} />
      <FieldSkeleton label={t("details.description")} rows={3} hint={t("details.descriptionHint")} />
      <FieldSkeleton label={t("extras.creator")} />
      <FieldSkeleton label={t("extras.tags")} />
      <FieldSkeleton label={t("extras.creatorNotes")} rows={6} />
    </>}
  />;
}

export function EditSkeleton({ tab, onBack }: { tab: EditTab; onBack: () => void }) {
  const { t } = useTranslation("characters");
  const { phone } = usePageLayout();
  const name = useLocation({ select: (location) => location.state.entityName });
  return <Page
    title={name || t("edit.title")}
    onBack={onBack}
    backLabel={t("edit.back")}
    padding="none"
    contentClassName={cn("pb-10 pt-5", phone ? "px-4" : "px-6")}
    actions={<CharacterActions phone={phone} archived={false} busy onStartChat={idle} onExport={idle} onDuplicate={idle} onToggleArchive={idle} />}
    filters={<TabsSkeleton value={tab} tabs={editTabs.map((id) => ({ id, label: t(`edit.tabs.${id}`), counted: id === "scenes" }))} />}
  >
    {tab === "profile" ? <ProfileSkeleton /> : <GroupsSkeleton groups={[2, 4, 3]} />}
  </Page>;
}
