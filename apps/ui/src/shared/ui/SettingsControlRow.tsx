import type { ReactNode } from "react";
import { RotateCcw } from "lucide-react";
import { cn, icon, IconButton, ListRow } from "@lettuceai/crisp";

/** Whether a setting has its own value here, and how to give it up. */
export interface SettingOwn {
  set: boolean;
  label?: string;
  resetLabel: string;
  reset: () => void;
}

/**
 * A setting with a title and one control. On a phone the control takes the full width of a
 * second line; elsewhere it sits at the end of the title line. With `own`, the end of the row
 * always keeps room for the reset button, so changing the setting moves nothing.
 */
export function SettingsControlRow({
  phone,
  icon: rowIcon,
  title,
  description,
  control,
  tone,
  own,
}: {
  phone: boolean;
  icon?: ReactNode;
  title: ReactNode;
  description?: ReactNode;
  control: ReactNode;
  tone?: "warning";
  own?: SettingOwn;
}) {
  const heading = (
    <span className="whitespace-normal">
      {title}{" "}
      {own?.set && own.label && <span className="sr-only">{own.label}</span>}
    </span>
  );
  const reset = own?.set && (
    <IconButton label={own.resetLabel} size="sm" className={cn("absolute right-1.5 text-accent", phone ? "top-3" : "top-1/2 -translate-y-1/2")} onClick={own.reset}>
      <RotateCcw size={icon.sm} />
    </IconButton>
  );
  const shared = { icon: rowIcon, title: heading, description, className: cn(own && "pr-11"), ...(tone ? { tone } : {}) };
  return (
    <div className="relative">
      <ListRow {...shared} {...(phone ? {} : { trailing: control })} />
      {reset}
      {phone && <div className={cn("-mt-1 px-4 pb-3", rowIcon && "pl-16")}>{control}</div>}
    </div>
  );
}
