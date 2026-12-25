import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { RotateCcw } from "lucide-react";
import { icon as iconSize, IconButton, ListRowButton } from "@lettuceai/crisp";
import type { SettingSource } from "@/api/generated/bindings";

export interface SettingRowProps {
  icon: ReactNode;
  title: string;
  value: ReactNode;
  source?: SettingSource;
  onOpen: () => void;
  onReset?: () => void;
  disabled?: boolean;
}

export function SettingRow({ icon, title, value, source, onOpen, onReset, disabled }: SettingRowProps) {
  const { t } = useTranslation("conversations");
  const own = source === "conversation";
  const resettable = own && onReset;
  return (
    <div className="relative">
      <ListRowButton
        icon={icon}
        title={title}
        description={
          <span className="flex items-baseline gap-2">
            <span className="min-w-0 truncate text-fg-2">{value}</span>
            {own && <span className="shrink-0 text-xs text-accent">{t(`settings.source.${source}`)}</span>}
          </span>
        }
        chevron={!resettable}
        trailing={resettable && <span className="block size-4" />}
        disabled={disabled ?? false}
        onClick={onOpen}
      />
      {resettable && (
        <IconButton label={`${t("settings.reset")}: ${title}`} size="sm" className="absolute right-2 top-1/2 -translate-y-1/2 text-accent" disabled={disabled ?? false} onClick={onReset}>
          <RotateCcw size={iconSize.sm} />
        </IconButton>
      )}
    </div>
  );
}

export function ControlRow({ title, description, control }: { title: string; description?: ReactNode; control: ReactNode }) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2 px-4 py-3">
      <div className="min-w-0 flex-1 basis-40">
        <span className="block text-base font-medium text-fg">{title}</span>
        {description && <span className="block text-sm text-fg-3">{description}</span>}
      </div>
      <div className="flex shrink-0 items-center gap-2">{control}</div>
    </div>
  );
}
