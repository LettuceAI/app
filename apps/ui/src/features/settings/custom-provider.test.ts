import { describe, expect, it } from "vitest";
import { customProviderConfig, customProviderDraft, parseImageExtraBody } from "./custom-provider";

describe("custom provider config mapping", () => {
  it("round trips custom image routes, JSON edits, response paths and extra parameters", () => {
    const image = { generation_path: "/render", edit_path: null, edit_format: "json_data_urls", list_path: "result.pictures", url_path: null, b64_path: "payload.bytes", extra_body: { quality: "high", output_format: "webp" } };
    const draft = customProviderDraft("custom", { image });
    expect(customProviderConfig(draft).image).toEqual(image);
    expect(customProviderConfig({ ...draft, imageConfigured: false }).image).toBeUndefined();
    expect(parseImageExtraBody("[]")).toBeNull();
    expect(parseImageExtraBody("invalid")).toBeNull();
    expect(parseImageExtraBody('{"quality":"high"}')).toEqual({ quality: "high" });
  });
  it("shows image routes as custom only when they differ from the defaults the account always stores", () => {
    const defaults = { generation_path: "/v1/images/generations", edit_path: "/v1/images/edits", edit_format: "multipart", list_path: "data", url_path: "url", b64_path: "b64_json", extra_body: {} };
    expect(customProviderDraft("custom", { image: defaults }).imageConfigured).toBe(false);
    expect(customProviderDraft("custom", { image: { ...defaults, edit_path: null } }).imageConfigured).toBe(true);
    expect(customProviderDraft("custom", { image: { ...defaults, extra_body: { quality: "high" } } }).imageConfigured).toBe(true);
  });
  it("keeps custom Anthropic defaults separate from the OpenAI format", () => {
    expect(customProviderConfig(customProviderDraft("custom"))).toMatchObject({ kind: "custom", chat_path: "/v1/chat/completions", auth: "bearer" });
    expect(customProviderConfig(customProviderDraft("custom-anthropic"))).toMatchObject({ kind: "custom", chat_path: "/v1/messages", auth: { header: { name: "x-api-key" } } });
  });

  it("round trips every stored field including null optional paths and roles", () => {
    const stored = {
      kind: "custom", chat_path: "/chat", models_path: "/models",
      model_list: { list_path: "response.models", id_path: "model.id", display_name_path: null, description_path: "summary", context_length_path: "limits.context" },
      auth: { query: { name: "token" } }, roles: { system: "developer", user: null, assistant: "model" },
      streaming: false, merge_same_role_messages: false, send_chat_template_kwargs: true, tool_choice_mode: "passthrough",
    };
    expect(customProviderConfig(customProviderDraft("custom", stored))).toEqual(stored);
  });

  it("disables model discovery without discarding its response mapping", () => {
    const draft = customProviderDraft("custom", { models_path: "/models", model_list: { list_path: "result.items", id_path: "slug" } });
    expect(customProviderConfig({ ...draft, fetchModels: false, auth: "none" })).toMatchObject({ models_path: null, model_list: { list_path: "result.items", id_path: "slug" }, auth: "none" });
    expect(customProviderConfig({ ...draft, auth: "header", headerName: " X-Token " })).toMatchObject({ auth: { header: { name: "X-Token" } } });
  });
});
