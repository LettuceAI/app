import { Fragment, useState, type ReactNode } from "react";
import { useRouteContext } from "@tanstack/react-router";
import { ListGroup, ListRowButton, MenuItem, MenuLabel, MenuSeparator, PointMenu, Sheet, type Point } from "@lettuceai/crisp";
import { useFullMenuOnRightClick } from "@/shared/hooks/useFullMenuOnRightClick";

export interface MenuAction {
  id: string;
  icon?: ReactNode;
  title: string;
  description?: ReactNode;
  tone?: "accent";
  danger?: boolean;
  chevron?: boolean;
  disabled?: boolean;
  keepOpen?: boolean;
  run: () => void;
}

export interface MenuActionGroup {
  label?: string;
  actions: readonly MenuAction[];
}

export interface ActionMenuProps {
  open: boolean;
  point: Point | undefined;
  onClose: () => void;
  groups: readonly MenuActionGroup[];
  title: ReactNode;
  description?: ReactNode;
  leading?: ReactNode;
  dismissible?: boolean;
  children?: ReactNode;
}

export function ActionMenu({ open, point, onClose, groups, title, description, leading, dismissible = true, children }: ActionMenuProps) {
  const api = useRouteContext({ from: "__root__", select: (context) => context.api });
  const { enabled: sheetOnly } = useFullMenuOnRightClick(api);
  const [last, setLast] = useState(point);
  if (open && point !== last) setLast(point);
  const at = sheetOnly ? undefined : open ? point : last;
  const filled = groups.filter((group) => group.actions.length > 0);
  const select = (action: MenuAction) => {
    if (!action.keepOpen) onClose();
    action.run();
  };
  return (
    <>
      <PointMenu point={open && at ? at : null} onClose={onClose}>
        {filled.map((group, index) => (
          <Fragment key={group.actions[0]!.id}>
            {index > 0 && <MenuSeparator />}
            {group.label && <MenuLabel>{group.label}</MenuLabel>}
            {group.actions.map((action) => (
              <MenuItem key={action.id} icon={action.icon} danger={action.danger ?? false} disabled={action.disabled ?? false} onSelect={() => select(action)}>
                {action.title}
              </MenuItem>
            ))}
          </Fragment>
        ))}
      </PointMenu>
      <Sheet open={open && !at} onClose={onClose} dismissible={dismissible} size="sm" title={title} description={description} leftAction={leading}>
        <div className="space-y-4 pb-1">
          {children}
          {filled.map((group) => (
            <ListGroup key={group.actions[0]!.id} label={group.label}>
              {group.actions.map((action) => (
                <ListRowButton
                  key={action.id}
                  icon={action.icon}
                  title={action.danger ? <span className="text-danger">{action.title}</span> : action.title}
                  description={action.description}
                  {...(action.danger ? { tone: "danger" as const } : action.tone ? { tone: action.tone } : {})}
                  chevron={action.chevron ?? false}
                  disabled={action.disabled ?? false}
                  onClick={() => select(action)}
                />
              ))}
            </ListGroup>
          ))}
        </div>
      </Sheet>
    </>
  );
}
