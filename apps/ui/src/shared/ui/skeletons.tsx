import type { ReactNode } from "react";
import { cn, Field, ListGroup, ListRow, Skeleton, Tab, TabList, Tabs, useCrispStrings } from "@lettuceai/crisp";
import { SettingsColumns } from "./SettingsColumns";
import { useSelectedTabInView } from "./use-selected-tab-in-view";

interface SkeletonProps {
  label?: string | undefined;
  className?: string;
}

export function Loading({ label, className, children }: SkeletonProps & { children: ReactNode }) {
  const { strings } = useCrispStrings();
  return (
    <div role="status" aria-label={label ?? strings.loadingState} className={className}>
      {children}
    </div>
  );
}

const range = (count: number) => Array.from({ length: count }, (_, index) => index);

export function RowsSkeleton({ rows = 4, icon = true, ...rest }: SkeletonProps & { rows?: number; icon?: boolean }) {
  return (
    <Loading {...rest}>
      <ListGroup>
        {range(rows).map((row) => (
          <ListRow
            key={row}
            icon={icon ? <Skeleton className="h-5 w-5" /> : undefined}
            title={<Skeleton className="h-5 w-36 max-w-full" />}
            description={<Skeleton className="h-4 w-52 max-w-full" />}
          />
        ))}
      </ListGroup>
    </Loading>
  );
}

function SettingsRow() {
  return (
    <ListRow
      title={<Skeleton className="h-5 w-32 max-w-full" />}
      description={<Skeleton className="h-4 w-48 max-w-full" />}
      trailing={<Skeleton className="h-7 w-14" />}
    />
  );
}

function groupsOf(groups: number[]) {
  return groups.map((rows, group) => (
    <ListGroup key={group} label={<Skeleton className="h-4 w-28" />}>
      {range(rows).map((row) => (
        <SettingsRow key={row} />
      ))}
    </ListGroup>
  ));
}

export function GroupsSkeleton({ groups = [3, 4], className, label }: SkeletonProps & { groups?: number[] }) {
  return (
    <Loading label={label} className={cn("space-y-7", className)}>
      {groupsOf(groups)}
    </Loading>
  );
}

export function SettingsColumnsSkeleton({ lead = false, start, end, ...rest }: SkeletonProps & { lead?: boolean; start: number[]; end: number[] }) {
  return (
    <Loading {...rest} className="space-y-7">
      {lead && (
        <ListGroup>
          <SettingsRow />
        </ListGroup>
      )}
      <SettingsColumns start={groupsOf(start)} end={groupsOf(end)} />
    </Loading>
  );
}

export function CardsSkeleton({ cards = 6, className, label }: SkeletonProps & { cards?: number }) {
  return (
    <Loading label={label} className={cn("grid grid-cols-1 gap-3 @2xl:grid-cols-2", className)}>
      {range(cards).map((card) => (
        <Skeleton key={card} className="h-28 w-full" />
      ))}
    </Loading>
  );
}

export function TextSkeleton({ className, label }: SkeletonProps) {
  return (
    <Loading label={label} className={cn("space-y-3", className)}>
      {["w-1/3", "w-full", "w-11/12", "w-full", "w-2/3"].map((width, line) => (
        <Skeleton key={line} className={cn("h-4", width)} />
      ))}
    </Loading>
  );
}

const chatRows = [
  { mine: false, lines: ["w-64", "w-40"] },
  { mine: true, lines: ["w-52"] },
  { mine: false, lines: ["w-80", "w-72", "w-44"] },
  { mine: true, lines: ["w-60", "w-32"] },
  { mine: false, lines: ["w-72", "w-80", "w-56"] },
];

export function ChatSkeleton({ className, label }: SkeletonProps) {
  return (
    <Loading label={label} className={cn("flex min-h-0 flex-1 flex-col gap-5 overflow-hidden px-3 pt-6 @xl:px-6", className)}>
      {chatRows.map(({ mine, lines }, row) => (
        <div key={row} className={cn("flex items-start gap-2", mine && "flex-row-reverse")}>
          <Skeleton shape="circle" className="mt-0.5 h-8 w-8 shrink-0" />
          <div className="max-w-[min(calc(100%-4rem),36rem)] space-y-2.5 rounded-xl bg-fill px-4 py-3.5">
            {lines.map((width, line) => <Skeleton key={line} className={cn("max-w-full", width)} />)}
          </div>
        </div>
      ))}
    </Loading>
  );
}

/** A form field whose value is still loading. `rows` stands for a text area of that many lines. */
export function FieldSkeleton({ rows, className, ...field }: { label: string; hint?: ReactNode; required?: boolean; rows?: number; className?: string }) {
  return (
    <Field {...field}>
      <Skeleton
        shape="block"
        className={cn("w-full text-base", rows === undefined && "control-md", className)}
        {...(rows === undefined ? {} : { height: `calc(${rows * 1.625}em + 1.25rem + 2px)` })}
      />
    </Field>
  );
}

export function IdentitySkeleton({ children }: { children: ReactNode }) {
  return (
    <div className="flex flex-col items-center gap-5 @xl:flex-row @xl:items-start">
      <div className="flex shrink-0 flex-col items-center gap-2">
        <Skeleton shape="circle" className="h-28 w-28" />
        <Skeleton shape="block" className="control-sm w-32" />
        <Skeleton shape="block" className="control-sm w-32" />
      </div>
      <div className="w-full min-w-0 space-y-4 @xl:flex-1">{children}</div>
    </div>
  );
}

export function FormSkeleton({ start, end, label }: SkeletonProps & { start: ReactNode; end: ReactNode }) {
  return (
    <Loading label={label} className="@container min-w-0">
      <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-2 @4xl:gap-x-10">
        <div className="min-w-0 space-y-6">{start}</div>
        <div className="min-w-0 space-y-6">{end}</div>
      </div>
    </Loading>
  );
}

export function TabsSkeleton({ tabs, value, listClassName }: { tabs: readonly { id: string; label: string; counted?: boolean }[]; value: string; listClassName?: string }) {
  const tabsRef = useSelectedTabInView(value);
  return (
    <div ref={tabsRef} inert>
      <Tabs value={value} onChange={() => {}}>
        <TabList {...(listClassName ? { className: listClassName } : {})}>
          {tabs.map(({ id, label, counted }) => (
            <Tab key={id} value={id}>
              {label}
              {counted && <Skeleton className="h-4.5 w-5 rounded-full" />}
            </Tab>
          ))}
        </TabList>
      </Tabs>
    </div>
  );
}
