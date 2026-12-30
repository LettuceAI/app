import type { ApiClient } from "@/api/client";
import type { LogViewFilter } from "@/api/generated/bindings";

const REACH = 8;
const errorOf = (line: string) => /\berror=(.+)$/.exec(line)?.[1] ?? null;

/** What stopped a job, as the app logged it, starting with the cause. The job itself only carries a code. */
export async function jobFailureDetails(api: ApiClient, jobId: string): Promise<string | null> {
  try {
    const { files } = await api.call("logsList");
    const name = files[0];
    if (!name) return null;
    const filter: LogViewFilter = { levels: ["warn", "error"], hidden_components: [], from: null, to: null, query: jobId, case_sensitive: false, whole_word: false, regex: false, only_matches: false, isolation: null };
    const { matches } = await api.call("logQuery", { name, filter, offset: 0, limit: 1 });
    const last = matches.at(-1);
    if (!last) return null;
    const { lines } = await api.call("logQuery", { name, filter, offset: Math.max(0, last.position - REACH), limit: REACH + 1 });
    const end = lines.findLastIndex((line) => line.raw.includes(jobId) && errorOf(line.raw) !== null);
    if (end < 0) return null;
    const reasons: string[] = [];
    for (let index = end; index >= 0; index -= 1) {
      const reason = errorOf(lines[index]!.raw);
      if (reason === null) break;
      if (!reasons.includes(reason)) reasons.unshift(reason);
    }
    return reasons.join("\n");
  } catch {
    return null;
  }
}
