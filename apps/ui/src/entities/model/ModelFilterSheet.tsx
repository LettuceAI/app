import { useState } from "react";
import { Check, ChevronDown } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, cn, icon, Popover, PopoverContent, PopoverTrigger, SearchField, Segmented, Sheet, Switch } from "@lettuceai/crisp";
import { modelVendors } from "@/entities/provider";
import { activeFilterCount, defaultOrder, noFilters, type ModelFilters, type ModelSort, type SortOrder, type VendorCount } from "./remote-models";

export interface ModelFilterSheetProps {
  open: boolean;
  onClose: () => void;
  applied: ModelFilters;
  vendors: readonly VendorCount[];
  /** Offers the free-only switch; only meaningful when some model costs nothing. */
  freeAvailable: boolean;
  countFor: (filters: ModelFilters) => number;
  onApply: (filters: ModelFilters) => void;
}

const sorts = [
  ["name", "sortName"],
  ["price", "sortPrice"],
  ["context", "sortContext"],
] as const satisfies readonly (readonly [ModelSort, string])[];

const orders = {
  price: [
    ["ascending", "cheapestFirst"],
    ["descending", "priciestFirst"],
  ],
  context: [
    ["descending", "largestFirst"],
    ["ascending", "smallestFirst"],
  ],
} as const satisfies Record<Exclude<ModelSort, "name">, readonly (readonly [SortOrder, string])[]>;

const summaryNames = 2;
const summaryLogos = 3;

function VendorLogo({ vendor, className }: { vendor: string; className: string }) {
  const logo = modelVendors.find((candidate) => candidate.vendor === vendor)?.logo;
  return logo ? <img src={logo} alt="" className={className} /> : null;
}

export function ModelFilterSheet({ open, onClose, applied, vendors, freeAvailable, countFor, onApply }: ModelFilterSheetProps) {
  const { t, i18n } = useTranslation("onboarding");
  const [draft, setDraft] = useState<ModelFilters>(applied);
  const [picking, setPicking] = useState(false);
  const [query, setQuery] = useState("");
  const shown = countFor(draft);
  const count = new Intl.NumberFormat(i18n.language);
  const toggleVendor = (vendor: string) =>
    setDraft({
      ...draft,
      vendors: draft.vendors.includes(vendor) ? draft.vendors.filter((entry) => entry !== vendor) : [...draft.vendors, vendor],
    });
  const needle = query.trim().toLocaleLowerCase();
  const matches = vendors.filter(({ vendor }) => vendor.toLocaleLowerCase().includes(needle));
  const picked = vendors.filter(({ vendor }) => draft.vendors.includes(vendor)).map(({ vendor }) => vendor);
  const summary =
    picked.length === 0
      ? t("model.filters.anyVendor")
      : picked.length > summaryNames
        ? `${picked.slice(0, summaryNames).join(", ")} +${count.format(picked.length - summaryNames)}`
        : picked.join(", ");

  return (
    <Sheet
      open={open}
      onClose={onClose}
      title={t("model.filters.title")}
      footer={
        <div className="flex gap-2">
          <Button variant="ghost" size="lg" disabled={activeFilterCount(draft) === 0} onClick={() => setDraft(noFilters)}>
            {t("model.filters.clear")}
          </Button>
          <Button variant="primary" size="lg" className="min-w-0 flex-1" onClick={() => onApply(draft)}>
            {t("model.filters.show", { count: shown })}
          </Button>
        </div>
      }
    >
      <div className="space-y-6">
        {vendors.length > 1 && (
          <section>
            <h3 className="mb-3 text-sm font-medium text-fg-2">{t("model.filters.madeBy")}</h3>
            <Popover
              open={picking}
              onOpenChange={(next) => {
                setPicking(next);
                if (!next) setQuery("");
              }}
            >
              <PopoverTrigger>
                <button
                  type="button"
                  className="flex h-11 w-full items-center gap-3 rounded-xl border border-line-2 bg-fill px-3 text-left transition-colors motion-instant hover:bg-fill-2"
                >
                  {picked.length > 0 && (
                    <span className="flex shrink-0 -space-x-1.5">
                      {picked.slice(0, summaryLogos).map((vendor) => (
                        <span key={vendor} className="flex h-6 w-6 items-center justify-center rounded-full border border-line-2 bg-surface-2">
                          <VendorLogo vendor={vendor} className="h-3.5 w-3.5 object-contain" />
                        </span>
                      ))}
                    </span>
                  )}
                  <span className={cn("min-w-0 flex-1 truncate text-base", picked.length > 0 ? "text-fg" : "text-fg-3")}>{summary}</span>
                  <ChevronDown size={icon.md} className={cn("shrink-0 text-fg-3 transition-transform motion-instant", picking && "rotate-180")} />
                </button>
              </PopoverTrigger>
              <PopoverContent matchWidth className="p-0">
                <div className="border-b border-line p-1.5">
                  <SearchField size="sm" value={query} onChange={setQuery} placeholder={t("model.filters.searchVendors")} />
                </div>
                <div role="listbox" aria-multiselectable className="scrollbar-thin max-h-72 overflow-y-auto p-1">
                  {matches.length === 0 && <p className="px-2.5 py-6 text-center text-sm text-fg-3">{t("model.filters.noVendors")}</p>}
                  {matches.map(({ vendor, count: models }) => {
                    const selected = draft.vendors.includes(vendor);
                    return (
                      <div
                        key={vendor}
                        role="option"
                        aria-selected={selected}
                        onClick={() => toggleVendor(vendor)}
                        className="flex cursor-pointer items-center gap-2.5 rounded-lg px-2.5 py-2 hover:bg-fill-2"
                      >
                        <span className="flex h-4 w-4 shrink-0 items-center justify-center">
                          <VendorLogo vendor={vendor} className="h-4 w-4 object-contain" />
                        </span>
                        <span className="min-w-0 flex-1 truncate text-base text-fg">{vendor}</span>
                        <span className="shrink-0 text-sm tabular-nums text-fg-3">{count.format(models)}</span>
                        <Check size={16} className={cn("shrink-0 text-accent", !selected && "invisible")} />
                      </div>
                    );
                  })}
                </div>
              </PopoverContent>
            </Popover>
          </section>
        )}
        {freeAvailable && (
          <section>
            <h3 className="mb-1 text-sm font-medium text-fg-2">{t("model.filters.price")}</h3>
            <SwitchRow title={t("model.picker.onlyFree")} body={t("model.filters.freeBody")} checked={draft.freeOnly} onChange={(value) => setDraft({ ...draft, freeOnly: value })} />
          </section>
        )}
        <section>
          <h3 className="mb-1 text-sm font-medium text-fg-2">{t("model.filters.capabilities")}</h3>
          <SwitchRow title={t("model.filters.imagesTitle")} body={t("model.filters.imagesBody")} checked={draft.imagesOnly} onChange={(value) => setDraft({ ...draft, imagesOnly: value })} />
          <SwitchRow title={t("model.filters.audioTitle")} body={t("model.filters.audioBody")} checked={draft.audioOnly} onChange={(value) => setDraft({ ...draft, audioOnly: value })} />
        </section>
        <section>
          <h3 className="mb-3 text-sm font-medium text-fg-2">{t("model.filters.sortBy")}</h3>
          <Segmented<ModelSort>
            size="sm"
            block
            aria-label={t("model.filters.sortBy")}
            value={draft.sort}
            onChange={(sort) => setDraft({ ...draft, sort, order: defaultOrder[sort] })}
            options={sorts.map(([value, label]) => ({ value, label: t(`model.filters.${label}`) }))}
          />
          {draft.sort !== "name" && (
            <Segmented<SortOrder>
              size="sm"
              block
              className="mt-2"
              aria-label={t("model.filters.order")}
              value={draft.order}
              onChange={(order) => setDraft({ ...draft, order })}
              options={orders[draft.sort].map(([value, label]) => ({ value, label: t(`model.filters.${label}`) }))}
            />
          )}
        </section>
      </div>
    </Sheet>
  );
}

function SwitchRow({ title, body, checked, onChange }: { title: string; body: string; checked: boolean; onChange: (value: boolean) => void }) {
  return (
    <label className="flex cursor-pointer items-center justify-between gap-3 py-2">
      <span>
        <span className="block text-base text-fg">{title}</span>
        <span className="block text-sm text-fg-3">{body}</span>
      </span>
      <Switch checked={checked} onChange={onChange} aria-label={title} />
    </label>
  );
}
