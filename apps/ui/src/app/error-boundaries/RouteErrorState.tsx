import { useLocation, useRouter, useCanGoBack, type ErrorComponentProps } from "@tanstack/react-router";
import { ArrowLeft } from "lucide-react";
import { useTranslation } from "react-i18next";
import { icon, IconButton } from "@lettuceai/crisp";
import { FailureState } from "@/shared/ui/FailureState";
import { isPrimaryPage } from "../shell/navigation";

export function RouteErrorState({ error, reset }: ErrorComponentProps) {
  const { t } = useTranslation("conversations");
  const router = useRouter();
  const canGoBack = useCanGoBack();
  const pathname = useLocation({ select: (location) => location.pathname });
  const back = () => {
    if (canGoBack) router.history.back();
    else void router.navigate({ to: "/", replace: true });
  };
  return (
    <div className="h-full pt-[var(--safe-top)]">
      {!isPrimaryPage(pathname) && (
        <div className="px-4 pt-3 @xl:px-6">
          <IconButton label={t("header.back")} shape="round" onClick={back}>
            <ArrowLeft size={icon.lg} />
          </IconButton>
        </div>
      )}
      <FailureState error={error} onRetry={reset} />
    </div>
  );
}
