import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Input } from "@lettuceai/crisp";

/** A number field that keeps what is typed locally and hands it over when focus leaves or a short pause follows. */
export function CommitNumber({ value, min, max, step, precision = 0, onCommit }: { value: number; min: number; max: number; step?: number; precision?: number; onCommit: (value: number) => Promise<unknown> | void }) {
  const [draft, setDraft] = useState<string | null>(null);
  const draftRef = useRef<string | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const flush = () => {
    if (timer.current) clearTimeout(timer.current);
    timer.current = null;
    const raw = draftRef.current;
    draftRef.current = null;
    const parsed = raw === null || raw.trim() === "" ? Number.NaN : Number(raw);
    if (!Number.isFinite(parsed)) {
      setDraft(null);
      return;
    }
    const next = Number(Math.min(max, Math.max(min, parsed)).toFixed(precision));
    if (next === value) {
      setDraft(null);
      return;
    }
    void Promise.resolve(onCommit(next)).finally(() => setDraft(null));
  };
  const latest = useRef(flush);
  useLayoutEffect(() => {
    latest.current = flush;
  });
  useEffect(() => () => latest.current(), []);
  return (
    <div className="w-28 shrink-0">
      <Input
        type="number"
        inputMode={precision > 0 ? "decimal" : "numeric"}
        min={min}
        max={max}
        step={step ?? (precision > 0 ? 10 ** -precision : 1)}
        value={draft ?? value.toFixed(precision)}
        className="text-right tabular-nums [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
        onBlur={flush}
        onChange={(event) => {
          draftRef.current = event.target.value;
          setDraft(event.target.value);
          if (timer.current) clearTimeout(timer.current);
          timer.current = setTimeout(() => latest.current(), 800);
        }}
      />
    </div>
  );
}
