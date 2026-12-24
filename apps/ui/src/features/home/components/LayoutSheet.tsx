import { useTranslation } from "react-i18next";
import { ListChoiceGroup, ListChoiceRow, Sheet } from "@lettuceai/crisp";
import { phoneLayouts, type PhoneLayout } from "../data/layout";
import { layoutIcons } from "./layout-icons";

export function LayoutSheet({ open, value, onClose, onChange }: { open: boolean; value: PhoneLayout; onClose: () => void; onChange: (layout: PhoneLayout) => void }) {
  const { t } = useTranslation("home");
  return (
    <Sheet open={open} onClose={onClose} size="sm" title={t("layout.title")} description={t("layout.body")}>
      <ListChoiceGroup aria-label={t("layout.title")} className="mb-1">
        {phoneLayouts.map((option) => (
          <ListChoiceRow
            key={option}
            selected={option === value}
            icon={layoutIcons[option]}
            title={t(`layout.${option}.title`)}
            description={t(`layout.${option}.body`)}
            onClick={() => {
              onChange(option);
              onClose();
            }}
          />
        ))}
      </ListChoiceGroup>
    </Sheet>
  );
}
