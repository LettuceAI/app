import type { ReactNode } from "react";
import { cn, ListGroup, ListRow, Skeleton, useCrispStrings } from "@lettuceai/crisp";
import { SettingsColumns } from "./SettingsColumns";

interface SkeletonProps {
  label?: string | undefined;
  className?: string;
}

function Loading({ label, className, children }: SkeletonProps & { children: ReactNode }) {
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

export function ChatSkeleton({ className, label }: SkeletonProps) {
  return (
    <Loading label={label} className={cn("space-y-6 px-4 pt-6 @xl:px-6", className)}>
      {["h-24 w-3/4", "ml-auto h-12 w-1/2", "h-32 w-4/5", "ml-auto h-16 w-3/5"].map((size) => (
        <Skeleton key={size} className={size} />
      ))}
    </Loading>
  );
}

export function EditorSkeleton({ className, label }: SkeletonProps) {
  return (
    <Loading label={label} className={cn("@container", className)}>
      <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-2 @4xl:gap-x-10">
        <div className="space-y-6">
          <Skeleton shape="circle" className="h-28 w-28" />
          <Skeleton className="h-16 w-full" />
          <Skeleton className="h-16 w-full" />
        </div>
        <div className="space-y-6">
          <Skeleton className="h-32 w-full" />
          <Skeleton className="h-16 w-full" />
        </div>
      </div>
    </Loading>
  );
}
