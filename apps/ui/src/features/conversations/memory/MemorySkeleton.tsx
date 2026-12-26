import { ListGroup, ListRow, Skeleton } from "@lettuceai/crisp";
import { Loading } from "@/shared/ui/skeletons";

export function MemorySkeleton({ aside = true }: { aside?: boolean }) {
  const list = (
    <div className="space-y-4">
      <div className="flex items-center gap-2">
        <Skeleton shape="block" className="control-md min-w-0 flex-1" />
        <Skeleton shape="block" className="control-md w-20" />
      </div>
      <div className="flex gap-2 pb-1">
        {["w-12", "w-24", "w-24"].map((width, chip) => <Skeleton key={chip} className={`h-8 rounded-full ${width}`} />)}
      </div>
      <ListGroup label={<Skeleton className="h-4 w-44" />}>
        {["w-3/4", "w-2/3", "w-4/5", "w-3/5", "w-3/4"].map((width, row) => (
          <ListRow key={row} title={<Skeleton className={`h-5 ${width}`} />} description={<Skeleton className="h-4 w-28" />} />
        ))}
      </ListGroup>
    </div>
  );
  return (
    <Loading className="@container px-4 pb-10 pt-4 @xl:px-6">
      {aside ? (
        <div className="grid grid-cols-1 gap-6 @4xl:grid-cols-[minmax(0,1fr)_21rem]">
          <div className="order-1 space-y-4 @4xl:order-2">
            <Skeleton shape="block" className="h-28 w-full" />
            <Skeleton shape="block" className="h-24 w-full" />
          </div>
          <div className="order-2 min-w-0 @4xl:order-1">{list}</div>
        </div>
      ) : list}
    </Loading>
  );
}
