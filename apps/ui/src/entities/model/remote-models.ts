import type { RemoteModelContract } from "@/api/generated/bindings";
import { defaultModelName, vendorOf } from "@/entities/provider";
import { rankMatches } from "./model-choice";

export type ModelSort = "name" | "price" | "context";
export type SortOrder = "ascending" | "descending";

/** The order a sort starts in when picked: cheapest price first, largest context first. */
export const defaultOrder: Record<ModelSort, SortOrder> = { name: "ascending", price: "ascending", context: "descending" };

export interface ModelFilters {
  vendors: readonly string[];
  freeOnly: boolean;
  imagesOnly: boolean;
  audioOnly: boolean;
  sort: ModelSort;
  order: SortOrder;
}

export const noFilters: ModelFilters = { vendors: [], freeOnly: false, imagesOnly: false, audioOnly: false, sort: "name", order: "ascending" };

export function activeFilterCount(filters: ModelFilters): number {
  return filters.vendors.length + [filters.freeOnly, filters.imagesOnly, filters.audioOnly, filters.sort !== "name"].filter(Boolean).length;
}

export function modelName(model: RemoteModelContract): string {
  return model.display_name ?? model.id;
}

export function lastSegment(id: string): string {
  return id.split("/").at(-1) || id;
}

export function defaultDisplayName(model: RemoteModelContract): string {
  return defaultModelName(model.display_name, model.id);
}

export function isFree(model: RemoteModelContract): boolean {
  return model.input_price === 0 && model.output_price === 0;
}

export function acceptsImages(model: RemoteModelContract): boolean {
  return model.input_modalities?.includes("image") ?? false;
}

export function acceptsAudio(model: RemoteModelContract): boolean {
  return model.input_modalities?.includes("audio") ?? false;
}

export function pricePerMillion(price: number | null): number | null {
  return price === null || price < 0 ? null : price * 1_000_000;
}

export function priceOf(model: RemoteModelContract): { input: number; output: number } | null {
  const input = pricePerMillion(model.input_price);
  const output = pricePerMillion(model.output_price);
  return input === null || output === null ? null : { input, output };
}

export interface VendorCount {
  vendor: string;
  count: number;
}

/** The companies behind the models with how many each made, the one with the most models first. */
export function vendorCounts(models: readonly RemoteModelContract[]): VendorCount[] {
  const counts = new Map<string, number>();
  for (const model of models) {
    const vendor = vendorOf(model.id)?.vendor;
    if (vendor) counts.set(vendor, (counts.get(vendor) ?? 0) + 1);
  }
  return [...counts.entries()].map(([vendor, count]) => ({ vendor, count })).sort((a, b) => b.count - a.count || a.vendor.localeCompare(b.vendor));
}

function sortKey(model: RemoteModelContract, sort: ModelSort): number {
  if (sort === "price") {
    const prices = [pricePerMillion(model.input_price), pricePerMillion(model.output_price)].filter((price) => price !== null);
    return prices.length === 0 ? Number.POSITIVE_INFINITY : prices.reduce((sum, price) => sum + price, 0);
  }
  if (sort === "context") return model.context_length ?? 0;
  return 0;
}

export interface ModelQuery {
  text: string;
  filters: ModelFilters;
}

export function filterModels(models: readonly RemoteModelContract[], query: ModelQuery): RemoteModelContract[] {
  const { filters } = query;
  const searching = query.text.trim() !== "";
  const kept = rankMatches(models, query.text, (model) => [[modelName(model), 2], [model.id, 1]])
    .filter((model) => !filters.freeOnly || isFree(model))
    .filter((model) => !filters.imagesOnly || acceptsImages(model))
    .filter((model) => !filters.audioOnly || acceptsAudio(model))
    .filter((model) => filters.vendors.length === 0 || filters.vendors.includes(vendorOf(model.id)?.vendor ?? ""));
  if (searching && filters.sort === "name") return kept;
  return kept.toSorted((a, b) => {
    const left = sortKey(a, filters.sort);
    const right = sortKey(b, filters.sort);
    if (left === Number.POSITIVE_INFINITY || right === Number.POSITIVE_INFINITY) {
      if (left !== right) return left === Number.POSITIVE_INFINITY ? 1 : -1;
    } else if (left !== right) {
      return filters.order === "ascending" ? left - right : right - left;
    }
    return modelName(a).localeCompare(modelName(b));
  });
}
