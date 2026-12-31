import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ListGroup, Page } from "@lettuceai/crisp";
import type { MessageUsageView, PromptSnapshot, TimelineMessage } from "@/api/generated/bindings";
import { formatDateTime } from "../data/messages";
import type { DebugPageProps } from "./DebugMessages";

interface Fact {
  label: string;
  value: string | number | boolean | null | undefined;
  mono?: boolean;
}

function Facts({ label, facts }: { label: string; facts: readonly Fact[] }) {
  const { t, i18n } = useTranslation("message-debug");
  const show = (value: Fact["value"]) =>
    value === null || value === undefined || value === ""
      ? <span className="text-fg-4">{t("details.notSet")}</span>
      : typeof value === "boolean"
        ? t(value ? "details.yes" : "details.no")
        : typeof value === "number"
          ? value.toLocaleString(i18n.language, { maximumFractionDigits: 6 })
          : value;
  return (
    <ListGroup label={label}>
      <dl className="divide-y divide-line">
        {facts.map((fact) => (
          <div key={fact.label} className="flex items-baseline justify-between gap-6 px-4 py-2 text-sm">
            <dt className="shrink-0 text-fg-3">{fact.label}</dt>
            <dd className={`min-w-0 select-text text-right tabular-nums text-fg wrap-anywhere ${fact.mono ? "font-mono text-xs" : ""}`}>{show(fact.value)}</dd>
          </div>
        ))}
      </dl>
    </ListGroup>
  );
}

export function DebugDetails({ page, tabs, problem, snapshot, message, messageId, usage }: { page: DebugPageProps; tabs: ReactNode; problem: ReactNode; snapshot: PromptSnapshot | null; message: TimelineMessage | null; messageId: string; usage: MessageUsageView | null }) {
  const { t, i18n } = useTranslation("message-debug");
  return (
    <Page {...page} filters={tabs}>
      {problem ?? (
        <div className="grid items-start gap-6 lg:grid-cols-2">
          <Facts
            label={t("details.reply")}
            facts={[
              { label: t("details.model"), value: snapshot?.model.display_name ?? usage?.model_name },
              { label: t("details.provider"), value: snapshot?.model.provider_kind, mono: true },
              { label: t("details.modelId"), value: snapshot?.model.external_model_id, mono: true },
              { label: t("details.operation"), value: snapshot?.operation, mono: true },
              { label: t("details.streaming"), value: snapshot?.streaming },
              { label: t("details.prompt"), value: snapshot?.prompt?.name },
              { label: t("details.lorebooks"), value: snapshot?.lorebooks.map((book) => book.name).join(", ") },
              { label: t("details.created"), value: message && formatDateTime(message.created_at, i18n.language) },
            ]}
          />
          <Facts
            label={t("details.context")}
            facts={[
              { label: t("details.inputTokens"), value: usage?.input_tokens },
              { label: t("details.outputTokens"), value: usage?.output_tokens },
              { label: t("details.totalTokens"), value: usage?.total_tokens },
              { label: t("details.estimatedTokens"), value: snapshot?.budget.estimated_input_tokens },
              { label: t("details.messagesSent"), value: snapshot?.budget.selected_messages },
              { label: t("details.messagesLeftOut"), value: snapshot?.budget.omitted_messages },
              { label: t("details.truncated"), value: snapshot?.budget.truncated },
              { label: t("details.inputBytes"), value: snapshot?.budget.input_bytes },
            ]}
          />
          {snapshot && (
            <Facts label={t("details.parameters")} facts={Object.entries(snapshot.parameters).map(([name, value]) => ({ label: name, value }))} />
          )}
          <Facts
            label={t("details.ids")}
            facts={[
              { label: "message_id", value: messageId, mono: true },
              { label: "turn_id", value: snapshot?.turn_id, mono: true },
              { label: "candidate_id", value: snapshot?.candidate_id, mono: true },
              { label: "prompt_id", value: snapshot?.prompt?.id, mono: true },
            ]}
          />
        </div>
      )}
    </Page>
  );
}
