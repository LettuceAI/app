import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { Settings } from "lucide-react";
import { icon, IconButton, Page } from "@lettuceai/crisp";
import { useApi } from "@/api/use-api";
import { SettingsColumns } from "@/shared/ui/SettingsColumns";
import { CreatorSessions } from "./CreatorSessions";
import { CreatorStartPanel } from "./CreatorStartPanel";

export function CreatorListPage() {
  const api = useApi();
  const navigate = useNavigate();
  const { t } = useTranslation("creator");
  return (
    <Page
      title={t("title")}
      onBack={() => void navigate({ to: "/library" })}
      actions={
        <IconButton label={t("settings")} variant="ghost" onClick={() => void navigate({ to: "/settings/$section", params: { section: "smartCreator" } })}>
          <Settings size={icon.lg} />
        </IconButton>
      }
    >
      <SettingsColumns start={<CreatorStartPanel api={api} />} end={<CreatorSessions api={api} />} />
    </Page>
  );
}
