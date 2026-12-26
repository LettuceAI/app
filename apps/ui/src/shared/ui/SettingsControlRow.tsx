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
 * second line; elsewhere it sits at the end of the title line. With `own`, the title
 * always keeps room for the reset button after it, so changing the setting moves nothing.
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
      {own && (
        <span className="relative inline-block h-4 w-8 align-text-bottom">
          {own.set && (
            <IconButton label={own.resetLabel} size="sm" className="absolute left-0 top-1/2 -translate-y-1/2 text-accent" onClick={own.reset}>
              <RotateCcw size={icon.sm} />
            </IconButton>
          )}
        </span>
      )}
    </span>
  );
  const shared = { icon: rowIcon, title: heading, description, className: cn(own && "[&_.truncate]:overflow-visible"), ...(tone ? { tone } : {}) };
  return (
    <div>
      <ListRow {...shared} {...(phone ? {} : { trailing: control })} />
      {phone && <div className={cn("-mt-1 px-4 pb-3", rowIcon && "pl-16")}>{control}</div>}
    </div>
  );
}
