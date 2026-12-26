import { useRef } from "react";
import { useMutation } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { toast } from "@lettuceai/crisp";
import { isApiFailure, type ApiClient } from "@/api/client";
import type { CreatorKind } from "@/api/generated/bindings";

export interface CreatorStart {
  kind: CreatorKind;
  targetId?: string | undefined;
  replace?: boolean;
}

export function useCreatorStart(api: ApiClient) {
  const { t: common } = useTranslation();
  const navigate = useNavigate();
  const key = useRef(crypto.randomUUID());
  const start = useMutation({
    mutationFn: ({ kind, targetId }: CreatorStart) => api.call("creatorStart", { kind, target_id: targetId ?? null, draft: null, client_operation_id: key.current }),
    onSuccess: (work, { replace = false }) => {
      key.current = crypto.randomUUID();
      void navigate({ to: "/creator/$workflowId", params: { workflowId: work.summary.id }, replace });
    },
    onError: (error) => toast.error(common(`errors.code.${isApiFailure(error) ? error.code : "internal"}`)),
  });
  return { start: start.mutate, pending: start.isPending };
}
