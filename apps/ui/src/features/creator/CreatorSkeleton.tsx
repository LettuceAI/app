import { useTranslation } from "react-i18next";
import { AppBar, Resizable, Skeleton } from "@lettuceai/crisp";
import { ChatSkeleton, FieldSkeleton, IdentitySkeleton, Loading, TabsSkeleton } from "@/shared/ui/skeletons";

export function CreatorSkeleton({ phone, tab, onBack }: { phone: boolean; tab: "chat" | "draft"; onBack: () => void }) {
  const { t } = useTranslation("creator");
  const chat = <div className="flex h-full min-h-0 flex-col">
    <ChatSkeleton />
    <div className="shrink-0 px-3 pb-[calc(var(--safe-bottom)+10px)] pt-2 @xl:px-6"><Skeleton shape="block" className="h-12 w-full" /></div>
  </div>;
  const draft = <Loading className="space-y-5 px-4 py-5 @xl:px-6">
    <IdentitySkeleton><FieldSkeleton label={t("name")} /></IdentitySkeleton>
    <FieldSkeleton label={t("definition")} rows={8} />
  </Loading>;
  return <div className="@container flex h-full min-h-0 flex-col overflow-clip">
    <AppBar
      title={<Skeleton className="h-7 w-40" />}
      onBack={onBack}
      filters={phone ? <TabsSkeleton value={tab} tabs={[{ id: "chat", label: t("chat") }, { id: "draft", label: t("draft") }]} /> : undefined}
    />
    {phone ? <div className="min-h-0 flex-1">{tab === "chat" ? chat : draft}</div> : (
      <Resizable side="right" defaultSize={560} minSize={380} maxSize={960} storageKey="creator-draft-width" panel={draft} className="min-h-0 flex-1">{chat}</Resizable>
    )}
  </div>;
}
