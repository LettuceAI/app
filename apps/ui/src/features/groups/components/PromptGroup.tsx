import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { ListGroup, ListRowButton, Skeleton } from "@lettuceai/crisp";
import { PromptPickerSheet, promptsQuery } from "@/entities/prompt";
import type { StepProps } from "./MembersStep";

const kind = "group_chat_roleplay";

export function PromptGroup({ api, form, update }: StepProps) {
  const { t } = useTranslation("groups");
  const { t: characters } = useTranslation("characters");
  const [open, setOpen] = useState(false);
  const navigate = useNavigate();
  const prompts = useQuery(promptsQuery(api, kind));
  const value = form.draft.group_roleplay_prompt_id ?? null;
  if (form.draft.companion_mode) return null;
  const name = value === null ? t("setup.promptDefault") : prompts.data?.find((prompt) => prompt.id === value)?.name ?? characters("details.promptMissing");
  return <>
    <ListGroup>
      <ListRowButton title={t("setup.prompt")} description={prompts.isPending ? <Skeleton className="mt-1 h-3.5 w-32" /> : prompts.isError ? characters("details.promptUnavailable") : name}
        aria-busy={prompts.isPending} disabled={prompts.isPending} chevron onClick={() => setOpen(true)} />
    </ListGroup>
    <PromptPickerSheet
      kind={kind}
      title={t("setup.prompt")}
      open={open}
      value={value}
      prompts={prompts}
      defaultChoice={{ title: t("setup.promptDefault"), description: t("setup.promptDefaultBody") }}
      onChoose={(group_roleplay_prompt_id) => {
        update((current) => ({ ...current, draft: { ...current.draft, group_roleplay_prompt_id } }));
        setOpen(false);
      }}
      onClose={() => setOpen(false)}
      onManage={() => {
        setOpen(false);
        void navigate({ to: "/settings/$section", params: { section: "prompts" }, search: {} });
      }}
    />
  </>;
}
