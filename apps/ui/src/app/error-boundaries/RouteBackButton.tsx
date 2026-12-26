import { useCanGoBack, useLocation, useRouter } from "@tanstack/react-router";
import { ArrowLeft } from "lucide-react";
import { useTranslation } from "react-i18next";
import { icon, IconButton } from "@lettuceai/crisp";
import { isPrimaryPage } from "../shell/navigation";

export function RouteBackButton() {
  const { t } = useTranslation("conversations");
  const router = useRouter();
  const canGoBack = useCanGoBack();
  const pathname = useLocation({ select: (location) => location.pathname });
  if (isPrimaryPage(pathname)) return null;
  const back = () => {
    if (canGoBack) router.history.back();
    else void router.navigate({ to: "/", replace: true });
  };
  return (
    <div className="px-4 pt-3 @xl:px-6">
      <IconButton label={t("header.back")} shape="round" onClick={back}>
        <ArrowLeft size={icon.lg} />
      </IconButton>
    </div>
  );
}
