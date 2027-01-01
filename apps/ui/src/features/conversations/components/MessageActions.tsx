import { Fragment, useContext, useState, type ReactNode } from "react";
import { ContextMenu, icon, IconButton, MenuItem, MenuSeparator, useLongPress } from "@lettuceai/crisp";
import type { TimelineMessage } from "@/api/generated/bindings";
import { useChatLook } from "@/entities/preferences";
import { MessageActionsContext, useMouse, useSections, type ActionId } from "./message-actions";
import { RecordedMenuInfo } from "./ReplyDetails";

export function QuickActions({ message }: { message: TimelineMessage }) {
  const look = useChatLook();
  const run = useContext(MessageActionsContext)?.run;
  const actions = useSections(message).flat();
  if (!run || !look.showMessageButtons) return null;
  return look.messageButtons.map((id) => {
    const action = actions.find((entry) => entry.id === id);
    return action ? (
      <IconButton key={id} size="sm" label={action.label} disabled={action.disabled ?? false} onClick={() => run[action.id](message)} {...(id === "delete" ? { className: "text-danger" } : {})}>
        <action.icon size={icon.sm} />
      </IconButton>
    ) : null;
  });
}

export function RegenerateButton({ message }: { message: TimelineMessage }) {
  const look = useChatLook();
  const run = useContext(MessageActionsContext)?.run;
  const action = useSections(message).flat().find((entry) => entry.id === "regenerate");
  const { handlers, guardClick } = useLongPress(() => run?.regenerateOptions(message));
  if (!run || !action || action.disabled || !look.showRegenerateButton) return null;
  return (
    <IconButton
      size="sm"
      shape="round"
      variant="overlay"
      label={action.label}
      className="absolute -bottom-5 left-[max(calc(100%-2.75rem),12rem)] h-6 min-h-0 w-9 min-w-0"
      {...handlers}
      onPointerDown={(event) => {
        event.stopPropagation();
        handlers.onPointerDown(event);
      }}
      onContextMenu={(event) => {
        event.stopPropagation();
        handlers.onContextMenu(event);
      }}
      onClick={guardClick(() => run.regenerate(message))}
    >
      <action.icon size={icon.sm} />
    </IconButton>
  );
}

/** With a mouse, right-click opens the chosen actions at the pointer. `open` is false when that menu is skipped or empty, and the full menu takes over. */
export function PointerMenu({ message, info, children }: { message: TimelineMessage; info?: ReactNode; children: (menu: { held: boolean; open: boolean }) => ReactNode }) {
  const look = useChatLook();
  const run = useContext(MessageActionsContext)?.run;
  const chosen = (id: ActionId) => id !== "debug" && look.messageMenuActions.includes(id);
  const available = useSections(message);
  const sections = (available.flat().some((action) => chosen(action.id)) ? available : [])
    .map((section) => section.filter((action) => action.id === "debug" || chosen(action.id)))
    .filter((section) => section.length > 0);
  const [held, setHeld] = useState(false);
  const fine = useMouse();
  if (!run || !fine || look.fullMenuOnRightClick || sections.length === 0) return children({ held: false, open: false });
  const facts = message.role === "assistant" && look.messageMenuInfo.length > 0;
  return (
    <ContextMenu
      onOpenChange={setHeld}
      menu={
        <>
          {facts && (info ?? <RecordedMenuInfo messageId={message.id} />)}
          {sections.map((section, index) => (
            <Fragment key={section[0]!.id}>
              {(index > 0 || facts) && <MenuSeparator />}
              {section.map((action) => (
                <MenuItem key={action.id} icon={<action.icon size={icon.md} />} onSelect={() => run[action.id](message)} {...(action.disabled ? { disabled: true } : {})} {...(action.id === "delete" ? { danger: true } : {})} {...(action.hint ? { shortcut: action.hint } : {})}>
                  {action.label}
                </MenuItem>
              ))}
            </Fragment>
          ))}
        </>
      }
    >
      {children({ held, open: true })}
    </ContextMenu>
  );
}
