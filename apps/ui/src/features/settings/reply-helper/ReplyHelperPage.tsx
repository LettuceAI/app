import { useCallback, useRef } from "react";
import { useQuery } from "@tanstack/react-query";
import { useLocation, useNavigate, useRouter, useSearch } from "@tanstack/react-router";
import {
  Cpu,
  FileText,
  Globe,
  History,
  MessageCircle,
  PenLine,
  Theater,
  Zap,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  Badge,
  icon,
  ListChoiceGroup,
  ListChoiceRow,
  ListGroup,
  ListRow,
  ListRowButton,
  Page,
  Skeleton,
  Switch,
  Text,
} from "@lettuceai/crisp";
import type { SettingsHelpMeReplySettings } from "@/api/generated/bindings";
import { queryKeys } from "@/api/query-keys";
import { meetsRequirement, ModelChoiceSheet, modelChoices, type ModelRequirement } from "@/entities/model";
import { PromptPickerSheet, promptsQuery } from "@/entities/prompt";
import { modelsQuery } from "@/features/conversations";
import { FailureState } from "@/shared/ui/FailureState";
import { SettingsColumns } from "@/shared/ui/SettingsColumns";
import { SettingsColumnsSkeleton } from "@/shared/ui/skeletons";
import { useClosingValue } from "@/shared/hooks/useClosingValue";
import { useSettingsApi, useSettingsLayout } from "../data";
import { useSettingsWrite } from "../use-settings-write";
import { ReplyHelperNumber } from "./ReplyHelperNumber";

type Style = SettingsHelpMeReplySettings["style"];
type ReplyPicker = "model" | "roleplay" | "conversational";
const modelRequirement: ModelRequirement = { kind: "chat", input: ["text"], output: ["text"] };
const styles = ["roleplay", "conversational"] as const;
const fields = {
  roleplay: "roleplay_prompt_id",
  conversational: "conversational_prompt_id",
} as const;
const kinds = {
  roleplay: "reply_helper_roleplay",
  conversational: "reply_helper_conversational",
} as const;

export function ReplyHelperPage() {
  const { t } = useTranslation("settings");
  const api = useSettingsApi();
  const { phone, back } = useSettingsLayout();
  const mainRef = useRef<HTMLElement>(null);
  const navigate = useNavigate();
  const router = useRouter();
  const picker = useSearch({
    from: "/settings/$section",
    select: (search) => search.replyPicker ?? null,
  });
  const shownPrompt = useClosingValue(picker !== "model" ? picker : null).shown;
  const pushed = useLocation({ select: (location) => location.state.replyPickerPushed });
  const settings = useQuery({
    queryKey: queryKeys.settings.detail(),
    queryFn: () => api.call("settingsGet"),
  });
  const value = settings.data?.global.help_me_reply;
  const enabled = value?.enabled ?? false;
  const models = useQuery({ ...modelsQuery(api), enabled });
  const accounts = useQuery({
    queryKey: queryKeys.providers.accounts(),
    queryFn: () => api.call("providerAccountsList"),
    enabled,
  });
  const roleplay = useQuery({ ...promptsQuery(api, kinds.roleplay), enabled });
  const conversational = useQuery({ ...promptsQuery(api, kinds.conversational), enabled });
  const prompts = { roleplay, conversational };
  const write = useSettingsWrite(api);
  const change = useCallback(
    (patch: Partial<SettingsHelpMeReplySettings>) =>
      write((latest) => ({
        section: "help_me_reply",
        value: { ...latest.global.help_me_reply, ...patch },
      })),
    [write],
  );
  const choices = modelChoices(models.data?.models ?? [], accounts.data ?? []).filter((choice) =>
    meetsRequirement(choice, modelRequirement),
  );
  const modelFailure = [models, accounts].find((query) => query.isError);
  const modelLoading = models.isPending || accounts.isPending;
  const selectedModel = choices.find((choice) => choice.model.id === value?.model_profile_id);
  const defaultModel = choices.find(
    (choice) => choice.model.id === settings.data?.default_model_profile_id,
  );
  const defaultName =
    settings.data?.default_model_profile_id === null
      ? t("replyHelper.noDefault")
      : defaultModel?.account.enabled
        ? defaultModel.model.display_name
        : t("replyHelper.defaultUnavailable");
  const modelDescription =
    value?.model_profile_id === null
      ? t("replyHelper.defaultModel", { name: defaultName })
      : !selectedModel
        ? t("replyHelper.modelUnavailable")
        : !selectedModel.account.enabled
          ? t("replyHelper.modelDisabled")
          : t("replyHelper.modelIdentity", {
              provider: selectedModel.account.label,
              name: selectedModel.model.display_name,
            });
  const close = () => {
    if (pushed) router.history.back();
    else
      void navigate({
        to: "/settings/$section",
        params: { section: "replyHelper" },
        search: {},
        replace: true,
        resetScroll: false,
      });
  };
  const open = (next: ReplyPicker) =>
    void navigate({
      to: "/settings/$section",
      params: { section: "replyHelper" },
      search: { replyPicker: next },
      state: { replyPickerPushed: true },
      resetScroll: false,
    });
  const choose = (id: string | null) => {
    if (!picker || picker === "model") return;
    void change({ [fields[picker]]: id });
    close();
  };
  const chooseModel = (id: string | null) => {
    void change({ model_profile_id: id });
  };
  const promptRow = (style: Style) => {
    const query = prompts[style];
    const id = value?.[fields[style]] ?? null;
    const selected = query.data?.find((prompt) => prompt.id === id);
    const description = query.isPending ? (
      <Skeleton className="h-4 w-32" />
    ) : id === null ? (
      t("replyHelper.builtIn")
    ) : (
      (selected?.name ?? t("replyHelper.promptUnavailable"))
    );
    return (
      <ListRowButton
        key={style}
        icon={<FileText size={icon.lg} />}
        title={t(
          style === "roleplay" ? "replyHelper.roleplayPrompt" : "replyHelper.conversationalPrompt",
        )}
        description={description}
        trailing={
          value?.style === style ? (
            <Badge tone="accent" dot>
              {t("replyHelper.inUse")}
            </Badge>
          ) : undefined
        }
        onClick={() => open(style)}
      />
    );
  };
  return (
    <>
      <Page
        mainRef={mainRef}
        title={t("sections.replyHelper.title")}
        meta={phone ? undefined : t("replyHelper.meta")}
        {...back}
        contentClassName="space-y-7"
      >
        {settings.isError && (
          <FailureState error={settings.error} onRetry={() => void settings.refetch()} />
        )}
        {!value ? (
          settings.isError ? null : (
            <SettingsColumnsSkeleton lead label={t("replyHelper.loading")} start={[2, 2]} end={[1, 2]} />
          )
        ) : (
          <>
            <ListGroup>
              <ListRow
                icon={<PenLine size={icon.lg} />}
                title={t("sections.replyHelper.title")}
                description={t("replyHelper.enabledBody")}
                trailing={
                  <Switch
                    checked={value.enabled}
                    onChange={(next) => void change({ enabled: next })}
                    aria-label={t("sections.replyHelper.title")}
                  />
                }
              />
            </ListGroup>
            {value.enabled && (
              <>
                <SettingsColumns
                  start={
                    <>
                      <section className="space-y-2">
                        <ListChoiceGroup label={t("replyHelper.style")}>
                          {styles.map((style) => (
                            <ListChoiceRow
                              key={style}
                              selected={style === value.style}
                              icon={
                                style === "roleplay" ? (
                                  <Theater size={icon.lg} />
                                ) : (
                                  <MessageCircle size={icon.lg} />
                                )
                              }
                              title={t(`replyHelper.${style}`)}
                              description={t(`replyHelper.${style}Hint`)}
                              onClick={() => void change({ style })}
                            />
                          ))}
                        </ListChoiceGroup>
                        <Text variant="hint" className="px-1">
                          {t("replyHelper.example", { text: t(`replyHelper.${value.style}Example`) })}
                        </Text>
                      </section>
                      <ListGroup label={t("replyHelper.modelGroup")}>
                        <ListRowButton
                          icon={
                            selectedModel?.account.provider_kind === "llamacpp" ||
                            (value.model_profile_id === null &&
                              defaultModel?.account.provider_kind === "llamacpp") ? (
                              <Cpu size={icon.lg} />
                            ) : (
                              <Globe size={icon.lg} />
                            )
                          }
                          title={t("replyHelper.model")}
                          description={
                            modelLoading && !modelFailure ? (
                              <Skeleton className="h-4 w-40" />
                            ) : (
                              modelDescription
                            )
                          }
                          disabled={choices.length === 0}
                          onClick={() => open("model")}
                        />
                        <ListRow
                          icon={<Zap size={icon.lg} />}
                          title={t("replyHelper.streaming")}
                          description={t("replyHelper.streamingBody")}
                          trailing={
                            <Switch
                              checked={value.streaming}
                              onChange={(next) => void change({ streaming: next })}
                              aria-label={t("replyHelper.streaming")}
                            />
                          }
                        />
                      </ListGroup>
                      {modelFailure && (
                        <FailureState
                          error={modelFailure.error}
                          onRetry={() => void modelFailure.refetch()}
                        />
                      )}
                    </>
                  }
                  end={
                    <>
                      <ListGroup label={t("replyHelper.lengthGroup")}>
                        <ListRow
                          icon={<History size={icon.lg} />}
                          title={t("replyHelper.history")}
                          description={t(
                            value.history_count === 0
                              ? "replyHelper.historyDefault"
                              : "replyHelper.historyBody",
                          )}
                          trailing={
                            <ReplyHelperNumber
                              value={value.history_count}
                              label={t("replyHelper.history")}
                              min={0}
                              onCommit={(next) => change({ history_count: next })}
                            />
                          }
                        />
                      </ListGroup>
                      <section className="space-y-2">
                        <ListGroup label={t("replyHelper.prompts")}>{styles.map(promptRow)}</ListGroup>
                        <Text variant="hint" className="px-1">{t("replyHelper.promptsHint")}</Text>
                        {styles.map(
                          (style) =>
                            prompts[style].isError && (
                              <FailureState
                                key={style}
                                error={prompts[style].error}
                                onRetry={() => void prompts[style].refetch()}
                              />
                            ),
                        )}
                      </section>
                    </>
                  }
                />
                <Text variant="hint" className="px-1">{t("replyHelper.globalHint")}</Text>
              </>
            )}
          </>
        )}
      </Page>
      <ModelChoiceSheet
        api={api}
        open={picker === "model" && enabled}
        onClose={close}
        title={t("replyHelper.model")}
        value={value?.model_profile_id ?? null}
        requirement={modelRequirement}
        nullChoice={{ title: t("replyHelper.appDefault"), description: defaultName }}
        onChange={chooseModel}
        onAddModel={() => void navigate({ to: "/settings/models/new", replace: true })}
      />
      <PromptPickerSheet
        open={picker !== null && picker !== "model" && enabled}
        kind={shownPrompt ? kinds[shownPrompt] : kinds.roleplay}
        title={t(
          shownPrompt === "conversational"
            ? "replyHelper.conversationalPrompt"
            : "replyHelper.roleplayPrompt",
        )}
        prompts={shownPrompt ? prompts[shownPrompt] : roleplay}
        value={shownPrompt ? (value?.[fields[shownPrompt]] ?? null) : null}
        onChoose={choose}
        onClose={close}
        onManage={() =>
          void navigate({
            to: "/settings/$section",
            params: { section: "prompts" },
            search: {},
            replace: true,
          })
        }
        manageDescription={t("replyHelper.managePromptsBody")}
      />
    </>
  );
}
