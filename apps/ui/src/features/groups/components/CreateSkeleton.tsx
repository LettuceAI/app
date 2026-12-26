import { ArrowRight, FileUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ActionBar, Button, cn, icon, ListGroup, ListRow, Page, Skeleton, Stepper } from "@lettuceai/crisp";
import { CharacterChoicesSkeleton } from "@/entities/character/CharacterChoices";
import { usePageLayout } from "@/shared/hooks/usePageLayout";
import { Loading } from "@/shared/ui/skeletons";
import { useCreateSteps } from "./use-create-steps";

export function CreateSkeleton({ onBack }: { onBack: () => void }) {
  const { t } = useTranslation("groups");
  const { phone } = usePageLayout();
  const steps = useCreateSteps();
  return <Page
    title={t("create.title")}
    onBack={onBack}
    backLabel={t("create.back")}
    padding="none"
    contentClassName={cn("space-y-6 pb-10 pt-1", phone ? "px-4" : "px-6")}
    footer={<ActionBar pinned={phone} className={phone ? "" : "px-6 pb-6 pt-2"} leading={<span className="text-sm text-fg-3">{t("create.pickTwo")}</span>} primary={
      <Button variant="primary" block={phone} disabled trailing={<ArrowRight size={icon.md} />}>{t("create.continueTo", { step: steps[1]!.label.toLocaleLowerCase() })}</Button>
    } />}
  >
    <div className="@container"><Stepper steps={steps} current={0} /></div>
    <Loading className="@container min-w-0 space-y-4">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-3">
        <Skeleton shape="block" className="control-sm min-w-0 flex-1 basis-64" />
        <Skeleton className="h-4 w-32" />
      </div>
      <CharacterChoicesSkeleton />
      <ListGroup><ListRow icon={<FileUp size={icon.lg} />} title={t("members.import")} description={t("members.importBody")} trailing={<Skeleton shape="block" className="control-sm w-24" />} /></ListGroup>
    </Loading>
  </Page>;
}
