import type { ReactNode } from "react";

export function SettingsColumns({ start, end }: { start: ReactNode; end: ReactNode }) {
  return (
    <div className="grid grid-cols-1 items-start gap-7 @4xl:grid-cols-2 @4xl:gap-x-10">
      <div className="min-w-0 space-y-7">{start}</div>
      <div className="min-w-0 space-y-7">{end}</div>
    </div>
  );
}
