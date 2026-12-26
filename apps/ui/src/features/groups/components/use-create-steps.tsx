import { useMemo } from "react";
import { BookOpen, ListPlus, SlidersHorizontal, Users } from "lucide-react";
import { useTranslation } from "react-i18next";
import { icon } from "@lettuceai/crisp";
import { createSteps } from "../data/form";

const icons = { members: Users, setup: SlidersHorizontal, scene: BookOpen, extras: ListPlus };

export function useCreateSteps() {
  const { t } = useTranslation("groups");
  return useMemo(() => createSteps.map((id) => { const Icon = icons[id]; return { id, label: t(`steps.${id}`), icon: <Icon size={icon.sm} /> }; }), [t]);
}
