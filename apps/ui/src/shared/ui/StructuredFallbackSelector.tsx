import { useTranslation } from "react-i18next";
import { ListChoiceGroup, ListChoiceRow, Text } from "@lettuceai/crisp";

type Format = "json" | "xml";

export function StructuredFallbackSelector({
  value,
  onChange,
}: {
  value: Format;
  onChange: (value: Format) => void;
}) {
  const { t } = useTranslation("common");
  return (
    <section className="space-y-2">
      <ListChoiceGroup label={t("structuredFallback.title")}>
        {(["json", "xml"] as const).map((format) => (
          <ListChoiceRow
            key={format}
            selected={format === value}
            title={t(`structuredFallback.formats.${format}.title`)}
            description={t(`structuredFallback.formats.${format}.body`)}
            onClick={() => onChange(format)}
          />
        ))}
      </ListChoiceGroup>
      <Text variant="hint" className="px-1">
        {t("structuredFallback.hint")}
      </Text>
    </section>
  );
}
