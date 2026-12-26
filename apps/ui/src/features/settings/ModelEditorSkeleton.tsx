import type { ReactNode } from "react";
import { useLocation } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { AppBar, ListGroup, Skeleton, useCompactLayout } from "@lettuceai/crisp";
import { EditorRow } from "@/shared/ui/EditorRow";
import { Loading } from "@/shared/ui/skeletons";
import { ModelEditorColumns } from "./ModelEditorColumns";

export function ModelEditorSkeleton({ isNew, onBack }: { isNew: boolean; onBack: () => void }) {
  const { t } = useTranslation("settings");
  const phone = useCompactLayout();
  const name = useLocation({ select: (location) => location.state.entityName });
  const control = <Skeleton shape="block" className="control-md w-full" />;
  const row = (label: string, hint?: ReactNode) => <EditorRow label={label} hint={hint}>{control}</EditorRow>;
  return <div className="h-full overflow-y-auto [scrollbar-gutter:stable]">
    <AppBar title={isNew ? t("models.new") : name ? <span className="flex items-center gap-3"><Skeleton className="h-5 w-5" />{name}</span> : <Skeleton className="h-7 w-44" />} onBack={onBack} backLabel={t("sections.models.title")} />
    <Loading className={phone ? "px-4 pb-28" : "flex gap-6 px-6 pb-28"}>
      {!phone && <div className="w-52 shrink-0 space-y-0.5">
        {Array.from({ length: 5 }, (_, item) => <div key={item} className={`space-y-1 rounded-lg px-3 py-2 ${item === 0 ? "bg-fill-2" : ""}`}>
          <Skeleton className="h-4 w-24" />
          <Skeleton className="h-3.5 w-36" />
        </div>)}
      </div>}
      <div className="@container min-w-0 max-w-2xl flex-1">
        <ModelEditorColumns primary={<>
          <ListGroup>
            {row(t("models.provider"))}
            {row(t("modelEditor.model"), <Skeleton className="h-3.5 w-40" />)}
            {row(t("modelEditor.name"), t("modelEditor.nameHint"))}
          </ListGroup>
          {(["inputs", "outputs"] as const).map((direction) => <ListGroup key={direction} label={t(`modelEditor.${direction}`)}>
            {(["text", "image", "audio"] as const).map((scope) => <EditorRow key={scope} label={t(`modelEditor.${scope}`)} hint={scope === "text" ? undefined : t(`modelEditor.scopeHints.${direction}.${scope}`)} inline><Skeleton className="h-6 w-10 rounded-full" /></EditorRow>)}
          </ListGroup>)}
        </>} />
      </div>
    </Loading>
  </div>;
}
