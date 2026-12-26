import { ArrowRight, FileUp } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ActionBar, Button, CharacterCardSkeleton, cn, icon, ListGroup, ListRow, Page, Skeleton, Stepper } from "@lettuceai/crisp";
import { usePageLayout } from "@/shared/hooks/usePageLayout";
import { EditorRow } from "@/shared/ui/EditorRow";
import { FieldSkeleton, FormSkeleton, IdentitySkeleton } from "@/shared/ui/skeletons";
import { useCreateSteps } from "./use-create-steps";

export function CreateSkeleton({ onBack }: { onBack: () => void }) {
  const { t } = useTranslation("characters");
  const { phone } = usePageLayout();
  const steps = useCreateSteps();
  return <Page
    title={t("create.title")}
    onBack={onBack}
    backLabel={t("create.back")}
    padding="none"
    contentClassName={cn("space-y-6 pb-10 pt-1", phone ? "px-4" : "px-6")}
    footer={<ActionBar pinned={phone} className={phone ? "" : "px-6 pb-6 pt-2"} primary={
      <Button variant="primary" block={phone} disabled trailing={<ArrowRight size={icon.md} />}>{t("create.continueTo", { step: steps[1]!.label.toLocaleLowerCase() })}</Button>
    } />}
  >
    <div className="@container"><Stepper steps={steps} current={0} /></div>
    <FormSkeleton
      start={<>
        <IdentitySkeleton>
          <FieldSkeleton label={t("identity.name")} required hint={t("identity.nameHint")} />
          <FieldSkeleton label={t("identity.mode")} hint={<Skeleton className="h-10 w-full" />} />
        </IdentitySkeleton>
        <CharacterCardSkeleton />
        <ListGroup>
          <EditorRow label={t("identity.cardStyle")} hint={t("identity.cardStyleBody")}><Skeleton shape="block" className="control-md w-full" /></EditorRow>
          <EditorRow label={t("identity.gradient")} hint={t("identity.gradientBody")}><Skeleton shape="block" className="control-md w-full" /></EditorRow>
        </ListGroup>
      </>}
      end={<>
        <FieldSkeleton label={t("identity.background")} hint={t("identity.backgroundBody")} className="h-36 @2xl:h-52" />
        <ListGroup><ListRow icon={<FileUp size={icon.lg} />} title={t("identity.import")} description={t("identity.importBody")} trailing={<Skeleton shape="block" className="control-sm w-24" />} /></ListGroup>
      </>}
    />
  </Page>;
}
