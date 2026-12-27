import { useRef } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";
import { composeKey, creatorKeys } from "./data";

export interface CreatorStart {
  kind: CreatorKind;
  targetId?: string | undefined;
  /** Sent as the first message; if that fails it waits in the session's composer. */
  message?: string | undefined;
  replace?: boolean;
}

export function useCreatorStart(api: ApiClient) {
  const { t: common } = useTranslation();
  const navigate = useNavigate();
  const client = useQueryClient();
  const key = useRef(crypto.randomUUID());
  const report = (error: unknown) => toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`));
  const start = useMutation({
    mutationFn: async ({ kind, targetId, message }: CreatorStart) => {
      const work = await api.call("creatorStart", { kind, target_id: targetId ?? null, draft: null, client_operation_id: key.current });
      key.current = crypto.randomUUID();
      if (message) {
        try {
          await api.call("creatorSend", {
            workflow_id: work.summary.id, expected_revision: work.revision, message, references: [], images: [], model_profile_id: null, client_operation_id: crypto.randomUUID(),
          });
        } catch (error) {
          client.setQueryData(composeKey(work.summary.id), message);
          report(error);
        }
      }
      if (message) void client.invalidateQueries({ queryKey: creatorKeys.detail(work.summary.id) });
      else client.setQueryData(creatorKeys.detail(work.summary.id), work);
      void client.invalidateQueries({ queryKey: creatorKeys.lists });
      return work;
    },
    onSuccess: (work, { replace = false }) => void navigate({ to: "/creator/$workflowId", params: { workflowId: work.summary.id }, replace }),
    onError: report,
  });
  return { start: start.mutate, pending: start.isPending };
}
