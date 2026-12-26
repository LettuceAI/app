import { useMemo } from "react";
import { BookOpen, FileText, ListPlus, User } from "lucide-react";
import { useTranslation } from "react-i18next";
import { icon } from "@lettuceai/crisp";
import { createSteps } from "../data/form";

const icons = { identity: User, scenes: BookOpen, details: FileText, extras: ListPlus };

export function useCreateSteps() {
  const { t } = useTranslation("characters");
  return useMemo(() => createSteps.map((id) => { const Icon = icons[id]; return { id, label: t(`steps.${id}`), icon: <Icon size={icon.sm} /> }; }), [t]);
}
