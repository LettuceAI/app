import { motion, type Variants } from "framer-motion";
import { useTranslation } from "react-i18next";
import { ListChecks } from "lucide-react";
import { cn, icon, ListGroup, ListRowButton } from "@lettuceai/crisp";
import { CHANGELOG } from "./changelog";
import type { Platform } from "./platform";

const changeCount = CHANGELOG.reduce((sum, area) => sum + area.items.length, 0);

const stage: Variants = {
  hidden: {},
  show: { transition: { staggerChildren: 0.15, delayChildren: 0.25 } },
  exit: { transition: { staggerChildren: 0.03 } },
};

const rise: Variants = {
  hidden: { opacity: 0, y: 16, filter: "blur(8px)" },
  show: { opacity: 1, y: 0, filter: "blur(0px)", transition: { duration: 0.8, ease: [0.22, 1, 0.36, 1] } },
  exit: { opacity: 0, y: -16, filter: "blur(6px)", transition: { duration: 0.3 } },
};

/** The last page: a word to start and the way to the list of every change. */
export function ReadyStage({ platform, onEverything }: { platform: Platform; onEverything: () => void }) {
  const { t } = useTranslation("welcome-back");
  const phone = platform === "phone";
  return (
    <motion.div variants={stage} initial="hidden" animate="show" exit="exit" className={cn("absolute inset-0 flex flex-col items-center justify-center overflow-hidden px-6", phone ? "gap-8 pb-28" : "gap-10 pb-20")}>
      <motion.h1 variants={rise} className={cn("text-balance text-center font-bold tracking-[-0.04em] text-fg", phone ? "text-[2.6rem] leading-[1.05]" : "text-7xl leading-[1.02]")}>
        {t("intro.ready.title")}
      </motion.h1>
      <motion.div variants={rise} className={cn("w-full", phone ? "max-w-[330px]" : "max-w-[420px]")}>
        <ListGroup>
          <ListRowButton icon={<ListChecks size={icon.lg} />} title={t("intro.readEveryChange")} description={t("changes.count", { count: changeCount })} onClick={onEverything} />
        </ListGroup>
      </motion.div>
    </motion.div>
  );
}
