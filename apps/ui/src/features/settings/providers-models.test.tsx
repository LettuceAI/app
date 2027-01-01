import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  ModelSaveRequest,
  ModelView,
  ProviderAccountSaveRequest,
  ProviderAccountView,
  ProviderDescriptorContract,
  SettingsView,
} from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { minimalModelConfig } from "@/entities/model";
import { createTestI18n } from "@/shared/testing/i18n";

vi.mock("@/api/window-controls", () => ({
  createWindowController: vi.fn().mockResolvedValue(null),
}));
const account: ProviderAccountView = {
  id: "account",
  provider_kind: "openrouter",
  protocol: "open_ai_compatible",
  label: "My OpenRouter",
  base_url: null,
  enabled: false,
  streaming_enabled: false,
  allow_invalid_tls: true,
  api_key_set: true,
  config: { proxy: "preserve" },
  revision: 7,
  created_at: 0,
  updated_at: 0,
};
const descriptor: ProviderDescriptorContract = {
  kind: "openrouter",
  display_name: "OpenRouter",
  protocol: "open_ai_compatible",
  aliases: [],
  default_endpoint: "https://openrouter.ai/api/v1",
  endpoint_editable: true,
  api_key: "required",
  auth_header: "authorization",
  streaming: true,
  tools: true,
  structured_output: true,
  signed_tool_replay: false,
  reasoning_with_tools: false,
  lists_models: true,
  verifies_key: true,
  reasoning: "none",
  prompt_caching: "none",
  prompt_cache_retentions: [],
  parameters: {
    temperature: true,
    top_p: true,
    max_output_tokens: true,
    context_length: true,
    frequency_penalty: true,
    presence_penalty: true,
    top_k: true,
    reasoning_budget: true,
  },
  extra_body_keys: [],
};
const model: ModelView = {
  id: "model",
  provider_account_id: account.id,
  display_name: "My model",
  external_model_id: "vendor/chat",
  kind: "chat",
  input_scopes: ["text", "image"],
  output_scopes: ["text"],
  config: {
    ...minimalModelConfig,
    chat_parameters: { temperature: 0.8, top_p: 0.93 },
    llama_cpp: { threads: 4 },
    feature_parameters: { preserve: true },
  },
  revision: 9,
  created_at: 0,
  updated_at: 0,
};
async function mount(section: "providers" | "models", calls: MockCallHandlers = {}) {
  const transport = createMockTransport({
    calls: {
      appStatus: () => ({
        status: "ok",
        data: {
          ...mockAppStatus,
          platform: "android",
          ui_state: { onboarding: { completed: true } },
        },
      }),
      providerCatalog: () => ({ status: "ok", data: { providers: [descriptor] } }),
      providerAccountsList: () => ({ status: "ok", data: [account] }),
      modelGet: () => ({ status: "ok", data: model }),
      modelUsage: () => ({ status: "ok", data: { characters: [], groups: [], roles: [] } }),
      audioProvidersList: () => ({ status: "ok", data: [] }),
      modelsList: () => ({
        status: "ok",
        data: { models: [model], default_model_id: null, revision: 21 },
      }),
      ...calls,
    },
  });
  const runtime = await createAppRuntime({
    transport,
    history: createMemoryHistory({ initialEntries: [`/settings/${section}`] }),
    i18n: await createTestI18n("en"),
  });
  await act(async () => {
    render(<App runtime={runtime} />);
  });
  return { runtime, transport };
}
async function confirmDelete() {
  const dialog = (await screen.findAllByRole("dialog")).at(-1) as HTMLElement;
  const button = within(dialog).getByRole("button", { name: "Delete permanently" });
  await waitFor(() => expect(button.hasAttribute("disabled")).toBe(false));
  fireEvent.click(button);
}
async function click(name: string | RegExp) {
  const button = await screen.findByRole("button", { name });
  await waitFor(() => expect(button.hasAttribute("disabled")).toBe(false));
  fireEvent.click(button);
}
async function submitButton() {
  return within(await screen.findByRole("dialog")).findByRole("button", { name: "Add provider" });
}
afterEach(() => {
  cleanup();
});

describe("provider settings", () => {
  it("clears the previous connection when changing provider type", async () => {
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [
        { ...descriptor, kind: "ollama", display_name: "Ollama", protocol: "ollama", api_key: "optional", default_endpoint: "http://localhost:11434", verifies_key: false },
        { ...descriptor, kind: "groq", display_name: "Groq", endpoint_editable: false },
      ] } }),
    });
    await click("Add");
    fireEvent.change(screen.getByLabelText("Base URL"), { target: { value: "https://previous.test" } });
    fireEvent.change(screen.getByLabelText("API key (optional)"), { target: { value: "previous" } });
    fireEvent.click(screen.getByRole("button", { name: "Provider type" }));
    fireEvent.click(await screen.findByRole("radio", { name: /Groq/ }));
    expect(screen.getByLabelText<HTMLInputElement>("Base URL").value).toBe("");
    expect(screen.getByLabelText<HTMLInputElement>("API key").value).toBe("");
    expect((await submitButton()).hasAttribute("disabled")).toBe(true);
  });

  it("does not verify the saved audio provider after its configuration changes", async () => {
    const verify = vi.fn<NonNullable<MockCallHandlers["audioProviderVerify"]>>(() => ({ status: "ok", data: true }));
    await mount("providers", {
      audioProvidersList: () => ({ status: "ok", data: [{
        id: "voice", label: "Cloud voice", has_api_key: true, revision: 1,
        configuration: { type: "gemini", project_id: "first", location: "us-central1" },
      }] }),
      audioProviderVerify: verify,
    });
    await click(/Cloud voice/);
    await click("Verify connection");
    await screen.findByRole("button", { name: "Connection verified" });
    fireEvent.change(screen.getByLabelText("Project ID"), { target: { value: "second" } });
    expect(screen.getByRole("button", { name: "Verify connection" }).hasAttribute("disabled")).toBe(true);
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "replacement" } });
    await click("Verify connection");
    await waitFor(() => expect(verify).toHaveBeenLastCalledWith({
      type: "draft", draft: { configuration: { type: "gemini", project_id: "second", location: "us-central1" }, api_key: "replacement" },
    }));
  });

  it("ignores a verification result that arrives after the API key changes", async () => {
    let release!: () => void;
    const pending = new Promise<void>((resolve) => { release = resolve; });
    const verify = vi.fn<NonNullable<MockCallHandlers["providerVerify"]>>(async () => {
      await pending;
      return { status: "ok", data: { valid: true, status: 200 } };
    });
    await mount("providers", { providerVerify: verify });
    await click("Add");
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "first" } });
    await click("Verify connection");
    await waitFor(() => expect(verify).toHaveBeenCalledOnce());
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "second" } });
    release();
    await waitFor(() => expect(screen.getByRole("button", { name: "Verify connection" }).hasAttribute("disabled")).toBe(false));
    expect(screen.queryByText("Connection verified")).toBeNull();
  });

  it("adds a first key to an existing local speech provider with its edits", async () => {
    const voice = {
      id: "voice", label: "My speech server", has_api_key: false, revision: 3,
      configuration: { type: "fish_speech" as const, base_url: "http://localhost:8080", request_path: null },
    };
    const update = vi.fn<NonNullable<MockCallHandlers["audioProviderUpdate"]>>(() => ({ status: "ok", data: voice }));
    await mount("providers", {
      audioProvidersList: () => ({ status: "ok", data: [voice] }),
      audioProviderUpdate: update,
    });
    await click(/My speech server/);
    fireEvent.change(screen.getByLabelText(/API key/), { target: { value: "first-key" } });
    await click("Save");
    await waitFor(() => expect(update).toHaveBeenCalledWith(expect.objectContaining({
      provider_id: voice.id, expected_revision: 3, initial_api_key: "first-key",
    })));
  });

  it("accepts an optional Ollama key and shows that it is saved when reopened", async () => {
    const ollama = { ...account, provider_kind: "ollama", protocol: "ollama" as const, label: "My Ollama", api_key_set: true, config: { kind: "ollama", sprout: null } };
    let accounts: ProviderAccountView[] = [];
    const save = vi.fn<NonNullable<MockCallHandlers["providerAccountSave"]>>(() => {
      accounts = [ollama];
      return { status: "ok", data: ollama };
    });
    const verify = vi.fn<NonNullable<MockCallHandlers["providerVerify"]>>(() => ({ status: "ok", data: { valid: true, status: 200 } }));
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [{ ...descriptor, kind: "ollama", display_name: "Ollama", protocol: "ollama", api_key: "optional", default_endpoint: "http://localhost:11434", verifies_key: false }] } }),
      providerAccountsList: () => ({ status: "ok", data: accounts }),
      providerAccountSave: save,
      providerVerify: verify,
    });
    await click("Add");
    expect((await submitButton()).hasAttribute("disabled")).toBe(false);
    fireEvent.change(screen.getByLabelText("Base URL"), { target: { value: "https://ollama.com/api" } });
    fireEvent.change(screen.getByLabelText("API key (optional)"), { target: { value: " ollama-key " } });
    await click("Verify connection");
    await waitFor(() => expect(verify).toHaveBeenCalledWith({
      type: "draft",
      draft: { provider_kind: "ollama", base_url: "https://ollama.com/api", api_key: "ollama-key", config: { kind: "ollama", sprout: null } },
    }));
    fireEvent.click(await submitButton());
    await waitFor(() => expect(save).toHaveBeenCalledOnce());
    expect(save).toHaveBeenLastCalledWith(expect.objectContaining({ api_key: "ollama-key", clear_api_key: false }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "New provider" })).toBeNull());

    await click(/My Ollama/);
    const keyInput = screen.getByLabelText<HTMLInputElement>("API key (optional)");
    expect(keyInput.value).toBe("");
    expect(keyInput.placeholder).toBe("••••••••");
    expect(screen.getByText("Leave empty to keep the saved key.")).toBeTruthy();
    await click("Verify connection");
    await waitFor(() => expect(verify).toHaveBeenCalledWith({ type: "saved", account_id: ollama.id }));
    await click("Save");
    await waitFor(() => expect(save).toHaveBeenCalledTimes(2));
    expect(save).toHaveBeenLastCalledWith(expect.objectContaining({ api_key: null, clear_api_key: false }));
  });

  it("configures Sprout separately from the Ollama server and can remove its saved key", async () => {
    const ollama: ProviderAccountView = {
      ...account,
      id: "ollama",
      provider_kind: "ollama",
      protocol: "ollama",
      label: "My Ollama",
      config: { kind: "ollama", sprout: null },
      sprout_api_key_set: false,
    };
    let current = ollama;
    const save = vi.fn<NonNullable<MockCallHandlers["providerAccountSave"]>>((request) => {
      current = {
        ...current,
        config: request.account.config,
        sprout_api_key_set: request.sprout_credential?.type === "set",
        revision: current.revision + 1,
      };
      return { status: "ok", data: current };
    });
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [{ ...descriptor, kind: "ollama", display_name: "Ollama", protocol: "ollama", api_key: "optional", verifies_key: false }] } }),
      providerAccountsList: () => ({ status: "ok", data: [current] }),
      providerAccountSave: save,
    });
    const toggle = "Use Sprout for Runnability";
    const keyLabel = "Sprout API key (optional)";
    await click(/My Ollama/);
    expect(screen.queryByLabelText("Sprout URL")).toBeNull();
    fireEvent.click(screen.getByRole("switch", { name: toggle }));
    expect(screen.getByRole("button", { name: "Save" }).hasAttribute("disabled")).toBe(true);
    fireEvent.change(screen.getByLabelText("Sprout URL"), { target: { value: "http://sprout.local:8477" } });
    fireEvent.change(screen.getByLabelText(keyLabel), { target: { value: " sprout-key " } });
    await click("Save");
    await waitFor(() => expect(save).toHaveBeenCalledOnce());
    expect(save.mock.calls[0]?.[0]).toMatchObject({
      api_key: null,
      sprout_credential: { type: "set", api_key: "sprout-key" },
      account: { config: { kind: "ollama", sprout: { enabled: true, url: "http://sprout.local:8477" } } },
    });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Edit provider" })).toBeNull());

    await click(/My Ollama/);
    expect(screen.getByLabelText<HTMLInputElement>("Sprout URL").value).toBe("http://sprout.local:8477");
    const key = screen.getByLabelText<HTMLInputElement>(keyLabel);
    expect(key.value).toBe("");
    expect(key.placeholder).toBe("••••••••");
    fireEvent.click(screen.getByRole("checkbox", { name: "Remove the saved Sprout key" }));
    await click("Save");
    await waitFor(() => expect(save).toHaveBeenCalledTimes(2));
    expect(save.mock.calls[1]?.[0]).toMatchObject({
      api_key: null,
      clear_api_key: false,
      sprout_credential: { type: "clear" },
    });
  });

  it.each(["comfyui", "automatic1111"])("adds %s without a required key and preserves its workflows on edit", async (kind) => {
    const imageDescriptor: ProviderDescriptorContract = { ...descriptor, kind, display_name: kind === "comfyui" ? "ComfyUI (Self-hosted)" : "Automatic1111 (Self-hosted)", protocol: "stable_diffusion", api_key: "optional", default_endpoint: kind === "comfyui" ? "http://127.0.0.1:8188" : "http://127.0.0.1:7860", streaming: false, tools: false };
    const workflow = '{"3":{"class_type":"KSampler","inputs":{"seed":%SEED%,"batch_size":%BATCH_SIZE%,"text":"%PROMPT%"}}}';
    const edited = '{"4":{"class_type":"LoadImage","inputs":{"image":"%IMAGE%"}}}';
    let saved: ProviderAccountSaveRequest | undefined;
    const imageAccount = { ...account, provider_kind: kind, protocol: "stable_diffusion" as const, label: imageDescriptor.display_name, api_key_set: false, config: kind === "comfyui" ? { kind, txt2img_workflow: workflow, img2img_workflow: edited } : { kind: "standard" } };
    const verify = vi.fn<NonNullable<MockCallHandlers["providerVerify"]>>(() => ({ status: "ok", data: { valid: true, status: 200 } }));
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [imageDescriptor] } }),
      providerAccountsList: () => ({ status: "ok", data: [] }),
      providerVerify: verify,
      providerAccountSave: (request) => { saved = request; return { status: "ok", data: imageAccount }; },
    });
    await click("Add");
    expect(screen.queryByRole("switch", { name: "Stream responses" })).toBeNull();
    const add = (await submitButton());
    if (kind === "comfyui") {
      expect(add.hasAttribute("disabled")).toBe(true);
      fireEvent.change(screen.getByLabelText("Text-to-image workflow (API JSON)"), { target: { value: '{"nodes":[],"links":[]}' } });
      expect(add.hasAttribute("disabled")).toBe(true);
      expect(screen.getByText(/Use an API-format JSON/)).toBeTruthy();
      fireEvent.change(screen.getByLabelText("Text-to-image workflow (API JSON)"), { target: { value: workflow } });
      fireEvent.change(screen.getByLabelText("Image-to-image workflow (API JSON, optional)"), { target: { value: edited } });
    }
    await click("Verify connection");
    await waitFor(() => expect(verify).toHaveBeenCalledOnce());
    expect(verify.mock.calls[0]?.[0]).toMatchObject({ type: "draft", draft: { provider_kind: kind, api_key: null } });
    fireEvent.click(await submitButton());
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved).toMatchObject({ account: { provider_kind: kind, streaming_enabled: false }, api_key: null });
    if (kind === "comfyui") expect(saved?.account.config).toEqual({ kind, txt2img_workflow: workflow, img2img_workflow: edited });
    cleanup();
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [imageDescriptor] } }),
      providerAccountsList: () => ({ status: "ok", data: [imageAccount] }),
      providerAccountSave: (request) => { saved = request; return { status: "ok", data: imageAccount }; },
    });
    await click(new RegExp(imageDescriptor.display_name.split(" (")[0]!));
    fireEvent.change(screen.getByLabelText("Label"), { target: { value: "Renamed image server" } });
    await click("Save");
    await waitFor(() => expect(saved?.account.label).toBe("Renamed image server"));
    expect(saved?.account.config).toEqual(imageAccount.config);
  });

  it("preserves the saved secret and unedited account fields", async () => {
    let saved: ProviderAccountSaveRequest | undefined;
    await mount("providers", {
      providerAccountSave: (request) => {
        saved = request;
        return { status: "ok", data: account };
      },
    });
    await click(/My OpenRouter/);
    fireEvent.change(screen.getByLabelText("Label"), { target: { value: "Renamed" } });
    await click("Save");
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved).toMatchObject({
      account: {
        id: account.id,
        label: "Renamed",
        config: account.config,
        enabled: false,
        allow_invalid_tls: true,
        streaming_enabled: false,
      },
      api_key: null,
      clear_api_key: false,
      expected_revision: 7,
    });
  });

  it("creates a separate account even when the provider kind already exists", async () => {
    let saved: ProviderAccountSaveRequest | undefined;
    await mount("providers", {
      providerAccountSave: (request) => {
        saved = request;
        return { status: "ok", data: account };
      },
    });
    await click("Add");
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "secret" } });
    fireEvent.click(await submitButton());
    await waitFor(() => expect(saved?.account.id).toBe(null));
    expect(saved?.expected_revision).toBe(null);
    expect(saved?.api_key).toBe("secret");
  });

  it("keeps an in-use provider visible and never cascades model deletion", async () => {
    const remove = vi.fn<NonNullable<MockCallHandlers["providerAccountDelete"]>>(() => ({
      status: "error",
      error: { code: "in_use", message: "private diagnostics", details: null },
    }));
    await mount("providers", { providerAccountDelete: remove });
    await click(/My OpenRouter/);
    await click("Delete");
    await confirmDelete();
    await waitFor(() => expect(remove).toHaveBeenCalled());
    expect(remove.mock.calls[0]?.[0]).toMatchObject({ delete_models: false, expected_revision: 7 });
    expect(await screen.findByRole("dialog")).toBeTruthy();
    expect(screen.queryByText("private diagnostics")).toBeNull();
  });

  it("creates an audio provider through the audio API", async () => {
    const create = vi.fn<NonNullable<MockCallHandlers["audioProviderCreate"]>>(() => ({
      status: "ok",
      data: {
        id: "voice",
        label: "ElevenLabs",
        configuration: { type: "elevenlabs" },
        has_api_key: true,
        revision: 1,
      },
    }));
    await mount("providers", { audioProviderCreate: create });
    await click("Add");
    fireEvent.click(screen.getByRole("button", { name: "Provider type" }));
    fireEvent.click(await screen.findByRole("radio", { name: /ElevenLabs/ }));
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "audio-secret" } });
    fireEvent.click(await submitButton());
    await waitFor(() => expect(create).toHaveBeenCalled());
    expect(create.mock.calls[0]?.[0]).toMatchObject({
      draft: { configuration: { type: "elevenlabs" }, api_key: "audio-secret" },
    });
  });

  describe("with Google AI Studio and the Google Cloud voices", () => {
    const gemini: ProviderDescriptorContract = { ...descriptor, kind: "gemini", display_name: "Google AI Studio (Gemini)", protocol: "gemini" };
    const geminiAccount: ProviderAccountView = { ...account, provider_kind: "gemini", protocol: "gemini", label: "My Gemini", config: {} };
    const providerCatalog: NonNullable<MockCallHandlers["providerCatalog"]> = () => ({ status: "ok", data: { providers: [descriptor, gemini] } });
    const saveAccount = () => vi.fn<NonNullable<MockCallHandlers["providerAccountSave"]>>(() => ({ status: "ok", data: geminiAccount }));
    const createVoice = () => vi.fn<NonNullable<MockCallHandlers["audioProviderCreate"]>>(() => ({
      status: "ok",
      data: { id: "voice", label: "Cloud", configuration: { type: "gemini", project_id: "project", location: "us-central1" }, has_api_key: true, revision: 1 },
    }));

    it("adds an AI Studio key as a provider account", async () => {
      const save = saveAccount();
      const create = createVoice();
      await mount("providers", { providerCatalog, providerAccountSave: save, audioProviderCreate: create });
      await click("Add");
      fireEvent.click(screen.getByRole("button", { name: "Provider type" }));
      fireEvent.click(await screen.findByRole("radio", { name: /Google AI Studio/ }));
      expect(screen.queryByLabelText("Project ID")).toBeNull();
      fireEvent.change(screen.getByLabelText("API key"), { target: { value: "studio-key" } });
      fireEvent.click(await submitButton());
      await waitFor(() => expect(save).toHaveBeenCalled());
      expect(save.mock.calls[0]?.[0]).toMatchObject({ account: { provider_kind: "gemini", label: "Google AI Studio (Gemini)" }, api_key: "studio-key" });
      expect(create).not.toHaveBeenCalled();
    });

    it("renames a saved AI Studio account", async () => {
      const save = saveAccount();
      const create = createVoice();
      await mount("providers", { providerCatalog, providerAccountsList: () => ({ status: "ok", data: [geminiAccount] }), providerAccountSave: save, audioProviderCreate: create });
      await click(/My Gemini/);
      fireEvent.change(await screen.findByLabelText("Label"), { target: { value: "Renamed" } });
      await click("Save");
      await waitFor(() => expect(save).toHaveBeenCalled());
      expect(save.mock.calls[0]?.[0]).toMatchObject({ account: { id: "account", provider_kind: "gemini", label: "Renamed" }, expected_revision: 7 });
      expect(create).not.toHaveBeenCalled();
    });

    it("adds the Google Cloud voices as an audio provider", async () => {
      const save = saveAccount();
      const create = createVoice();
      await mount("providers", { providerCatalog, providerAccountSave: save, audioProviderCreate: create });
      await click("Add");
      fireEvent.click(screen.getByRole("button", { name: "Provider type" }));
      fireEvent.click(await screen.findByRole("radio", { name: /Google Cloud TTS/ }));
      fireEvent.change(screen.getByLabelText("API key"), { target: { value: "cloud-key" } });
      fireEvent.click(await submitButton());
      await waitFor(() => expect(create).toHaveBeenCalled());
      expect(create.mock.calls[0]?.[0]).toMatchObject({ draft: { configuration: { type: "gemini" }, api_key: "cloud-key" } });
      expect(save).not.toHaveBeenCalled();
    });
  });

  it("hides delete and verify connection for the Kokoro audio provider", async () => {
    await mount("providers", {
      audioProvidersList: () => ({
        status: "ok",
        data: [
          {
            id: "kokoro-1",
            label: "Local Kokoro",
            configuration: { type: "kokoro", variant: null },
            has_api_key: false,
            revision: 1,
          },
        ],
      }),
    });
    await click(/Local Kokoro/);
    expect(await screen.findByRole("dialog")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Verify connection" })).toBeNull();
  });
});

describe("model settings", () => {
  it("automatically loads the selected provider catalog when adding a model", async () => {
    const providerModels = vi.fn<NonNullable<MockCallHandlers["providerModels"]>>(() => ({
      status: "ok",
      data: [],
    }));
    await mount("models", { providerModels });
    expect(providerModels).not.toHaveBeenCalled();
    await click("Add");
    await waitFor(() => expect(providerModels).toHaveBeenCalledWith({ account_id: account.id }));
    expect(screen.queryByRole("button", { name: "Load provider models" })).toBeNull();
  });

  it("does not request a provider catalog without an account", async () => {
    const providerModels = vi.fn<NonNullable<MockCallHandlers["providerModels"]>>(() => ({
      status: "ok",
      data: [],
    }));
    await mount("models", {
      providerAccountsList: () => ({ status: "ok", data: [] }),
      providerModels,
    });
    await click("Add");
    expect(providerModels).not.toHaveBeenCalled();
  });

  it("preserves scopes and unrelated configuration when editing", async () => {
    let saved: ModelSaveRequest | undefined;
    await mount("models", {
      modelSave: (request) => {
        saved = request;
        return { status: "ok", data: model };
      },
    });
    await click(/My model/);
    await screen.findByLabelText("Name");
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Renamed model" } });
    await click("Save");
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved?.model.config).toMatchObject(model.config);
    expect(saved?.model.input_scopes).toEqual(["text", "image"]);
    expect(saved?.model.display_name).toBe("Renamed model");
    expect(saved?.expected_revision).toBe(9);
  });

  it("sets the default using the selection revision and refreshes its badge", async () => {
    let selected: string | null = null;
    const setDefault = vi.fn<NonNullable<MockCallHandlers["modelDefaultSet"]>>((request) => {
      selected = request.model_id;
      return { status: "ok", data: { model_id: selected, revision: 22 } };
    });
    await mount("models", {
      modelsList: () => ({
        status: "ok",
        data: { models: [model], default_model_id: selected, revision: 21 },
      }),
      modelDefaultSet: setDefault,
    });
    fireEvent.contextMenu(await screen.findByRole("button", { name: /My model/ }));
    await click(/Set as default/);
    await waitFor(() => expect(setDefault).toHaveBeenCalled());
    expect(setDefault.mock.calls[0]?.[0]).toMatchObject({
      model_id: model.id,
      expected_revision: 21,
    });
    expect(await screen.findByText("Default")).toBeTruthy();
  });

  it("does not export when the native save picker is cancelled", async () => {
    const exportModel = vi.fn<NonNullable<MockCallHandlers["modelExport"]>>(() => ({
      status: "ok",
      data: { uri: "file", suggested_name: "model.uec", warnings: [] },
    }));
    const pick = vi.fn<NonNullable<MockCallHandlers["filesPickSave"]>>(() => ({
      status: "ok",
      data: { target: null },
    }));
    await mount("models", {
      appStatus: () => ({ status: "ok", data: { ...mockAppStatus, platform: "windows", ui_state: { onboarding: { completed: true } } } }),
      filesPickSave: pick, modelExport: exportModel,
    });
    fireEvent.contextMenu(await screen.findByRole("button", { name: /My model/ }));
    await click(/Export/);
    await waitFor(() => expect(pick).toHaveBeenCalled());
    expect(pick.mock.calls[0]?.[0].suggested_name).toBe("My model.uec");
    expect(exportModel).not.toHaveBeenCalled();
  });

  it("exports a model to the selected Android document", async () => {
    const target = { uri: "content://picked/model.uec" };
    const write = vi.fn<NonNullable<MockCallHandlers["modelExport"]>>(() => ({
      status: "ok", data: { uri: target.uri, suggested_name: "model.uec", warnings: [] },
    }));
    const pick = vi.fn<NonNullable<MockCallHandlers["filesPickSave"]>>(() => ({ status: "ok", data: { target } }));
    await mount("models", { filesPickSave: pick, modelExport: write });
    fireEvent.contextMenu(await screen.findByRole("button", { name: /My model/ }));
    await click(/Export/);
    await waitFor(() => expect(write).toHaveBeenCalledExactlyOnceWith({ id: model.id, target }));
    expect(pick).toHaveBeenCalledExactlyOnceWith({ suggested_name: "My model.uec", kind: "any" });
  });

  it("searches model names, IDs and providers across views, including collapsed groups", async () => {
    await mount("models", {
      modelsList: () => ({
        status: "ok",
        data: {
          models: [
            model,
            {
              ...model,
              id: "other",
              display_name: "Other model",
              external_model_id: "vendor/other",
            },
          ],
          default_model_id: null,
          revision: 21,
        },
      }),
    });
    const search = await screen.findByRole("searchbox", { name: "Search models or providers" });
    fireEvent.change(search, { target: { value: "  MY MODEL  " } });
    expect(screen.getByRole("button", { name: /My model/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Other model/ })).toBeNull();
    fireEvent.change(search, { target: { value: "vendor/other" } });
    expect(screen.getByRole("button", { name: /Other model/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /My model/ })).toBeNull();
    fireEvent.change(search, { target: { value: "" } });
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "By provider" }));
    await click(account.label);
    fireEvent.change(search, { target: { value: "openrouter" } });
    expect(screen.getByRole("button", { name: /My model/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: /Other model/ })).toBeTruthy();
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "Provider columns" }));
    expect(screen.getByRole("button", { name: /My model/ })).toBeTruthy();
    fireEvent.change(search, { target: { value: "missing" } });
    expect(screen.getByRole("status").textContent).toBe("No matching models found.");
    fireEvent.change(search, { target: { value: "" } });
    expect(screen.getByRole("button", { name: account.label }).getAttribute("aria-expanded")).toBe(
      "false",
    );
  });

  it.each([
    ["By provider", "provider"],
    ["Provider columns", "providerColumns"],
    ["All models", "all"],
  ])(
    "writes the %s view to the device UI state and restores it after remount",
    async (label, value) => {
      let uiState: Record<string, unknown> = {
        onboarding: { completed: true },
        modelsListView: "provider",
      };
      const update = vi.fn<NonNullable<MockCallHandlers["appUiStateUpdate"]>>((request) => {
        uiState = { ...uiState, ...request.patch };
        return { status: "ok", data: { state: uiState } };
      });
      const overrides: MockCallHandlers = {
        appStatus: () => ({
          status: "ok",
          data: { ...mockAppStatus, platform: "android", ui_state: uiState },
        }),
        appUiStateUpdate: update,
      };
      await mount("models", overrides);
      await click("Model list view");
      fireEvent.click(await screen.findByRole("menuitem", { name: label }));
      await waitFor(() =>
        expect(update).toHaveBeenCalledWith({ patch: { modelsListView: value } }),
      );
      expect(window.localStorage.getItem("models-list-view")).toBeNull();
      cleanup();
      await mount("models", overrides);
      expect(
        (await screen.findByRole("button", { name: "Model list view" })).getAttribute("title"),
      ).toBe(label);
    },
  );

  it("falls back to All models for an invalid saved view", async () => {
    await mount("models", {
      appStatus: () => ({
        status: "ok",
        data: {
          ...mockAppStatus,
          platform: "android",
          ui_state: { onboarding: { completed: true }, modelsListView: "invalid" },
        },
      }),
    });
    expect(
      (await screen.findByRole("button", { name: "Model list view" })).getAttribute("title"),
    ).toBe("All models");
  });

  it("deletes a model only after the confirmation is accepted", async () => {
    const remove = vi.fn<NonNullable<MockCallHandlers["modelDelete"]>>(() => ({
      status: "ok",
      data: { revision: 22 } as never,
    }));
    await mount("models", { modelDelete: remove });
    fireEvent.contextMenu(await screen.findByRole("button", { name: /My model/ }));
    await click(/Characters using it fall back/);
    expect(remove).not.toHaveBeenCalled();
    await click("Cancel");
    await waitFor(() =>
      expect(
        screen.queryByText("Delete this model permanently? References to it will be cleared."),
      ).toBeNull(),
    );
    expect(remove).not.toHaveBeenCalled();
    fireEvent.contextMenu(await screen.findByRole("button", { name: /My model/ }));
    await click(/Characters using it fall back/);
    await click("Delete permanently");
    await waitFor(() => expect(remove).toHaveBeenCalled());
    expect(remove.mock.calls[0]?.[0]).toMatchObject({ model_id: model.id, expected_revision: 9 });
  });

  it("collapses providers independently and keeps their state across grouped views", async () => {
    const second = { ...account, id: "second", label: "Second provider" };
    await mount("models", {
      providerAccountsList: () => ({ status: "ok", data: [account, second] }),
      modelsList: () => ({
        status: "ok",
        data: {
          models: [
            model,
            {
              ...model,
              id: "second-model",
              provider_account_id: second.id,
              display_name: "Second model",
            },
          ],
          default_model_id: null,
          revision: 21,
        },
      }),
    });
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "By provider" }));
    await click(account.label);
    expect(screen.getByRole("button", { name: account.label }).getAttribute("aria-expanded")).toBe(
      "false",
    );
    expect(screen.queryByRole("button", { name: /My model/ })).toBeNull();
    expect(screen.getByRole("button", { name: /Second model/ })).toBeTruthy();
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "Provider columns" }));
    expect(screen.queryByRole("button", { name: /My model/ })).toBeNull();
    await click(account.label);
    expect(screen.getByRole("button", { name: account.label }).getAttribute("aria-expanded")).toBe(
      "true",
    );
    expect(screen.getByRole("button", { name: /My model/ })).toBeTruthy();
    await click(second.label);
    expect(screen.queryByRole("button", { name: /Second model/ })).toBeNull();
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "All models" }));
    expect(screen.getByRole("button", { name: /Second model/ })).toBeTruthy();
  });

  it("groups by provider and reacts to backend model changes", async () => {
    let models = [model];
    const { transport } = await mount("models", {
      modelsList: () => ({ status: "ok", data: { models, default_model_id: null, revision: 21 } }),
    });
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "By provider" }));
    expect(await screen.findByRole("heading", { name: account.label })).toBeTruthy();
    await click("Model list view");
    fireEvent.click(await screen.findByRole("menuitem", { name: "Provider columns" }));
    expect(await screen.findByRole("heading", { name: account.label })).toBeTruthy();
    expect(screen.getByRole("button", { name: /My model/ })).toBeTruthy();
    models = [];
    await act(async () => transport.emitAppEvent({ type: "models_changed" }));
    expect(await screen.findByText("No models yet")).toBeTruthy();
  });
});

describe("local model tools", () => {
  it("shows only the Hugging Face browser on mobile, and only with an Ollama provider", async () => {
    await mount("models");
    await screen.findByText("Your models");
    expect(screen.queryByRole("button", { name: /Runtime defaults/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /LoRA library/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /Get models/ })).toBeNull();
    cleanup();
    await mount("models", {
      providerAccountsList: () => ({
        status: "ok",
        data: [account, { ...account, id: "ollama", label: "Ollama", provider_kind: "ollama" }],
      }),
    });
    expect(await screen.findByRole("button", { name: /Get models/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Runtime defaults/ })).toBeNull();
  });

  it("saves runtime defaults with the settings revision", async () => {
    const settings = {
      global: { llama_default_context_length: 4096, llama_default_kv_cache_type: "q8_0" },
      sampler_defaults: {
        chat_parameters: { temperature: 0.7 },
        llama_cpp: { threads: 6, batch_size: null, sampler: { min_p: 0.1, repeat_penalty: null } },
        stable_diffusion: {},
      },
      revision: 17,
    } as unknown as SettingsView;
    const save = vi.fn<NonNullable<MockCallHandlers["settingsUpdate"]>>(() => ({
      status: "ok",
      data: { ...settings, revision: 18 },
    }));
    const saveDefaults = vi.fn<NonNullable<MockCallHandlers["settingsSamplerDefaultsUpdate"]>>(() => ({
      status: "ok",
      data: { ...settings, revision: 19 },
    }));
    await mount("models", {
      appStatus: () => ({
        status: "ok",
        data: { ...mockAppStatus, ui_state: { onboarding: { completed: true } } },
      }),
      settingsGet: () => ({ status: "ok", data: settings }),
      settingsUpdate: save,
      settingsSamplerDefaultsUpdate: saveDefaults,
      llamaDevices: () => ({ status: "ok", data: { devices: [] } }),
      localModelsDirGet: () => ({ status: "ok", data: { path: "/models", default_path: "/models", is_custom: false, model_count: 0 } }),
      jobsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
      hfAuthStatus: () => ({ status: "ok", data: { type: "missing" } }),
      civitaiAuthStatus: () => ({ status: "ok", data: { saved: false, valid: false, error_kind: null } }),
    });
    await click("Runtime");
    fireEvent.change(await screen.findByLabelText("Context length"), { target: { value: "8192" } });
    fireEvent.change(screen.getByLabelText("Batch size"), { target: { value: "1024" } });
    await click("Save");
    await waitFor(() => expect(saveDefaults).toHaveBeenCalled());
    expect(save.mock.calls[0]?.[0]).toEqual({
      expected_revision: 17,
      patch: { section: "local_runtime", context_length: 8192, kv_cache_type: "q8_0" },
    });
    expect(saveDefaults.mock.calls[0]?.[0]).toEqual({
      expected_revision: 18,
      value: {
        chat_parameters: { temperature: 0.7 },
        llama_cpp: {
          threads: 6,
          batch_size: 1024,
          ubatch_size: null,
          multi_gpu_enabled: null,
          gpu_device_ids: null,
          gpu_distribution_mode: null,
          priority_vram_limit_bytes: null,
          kv_placement: null,
          main_gpu: null,
          sampler: { min_p: 0.1, repeat_penalty: null, n_pen_range: null },
        },
        stable_diffusion: {},
      },
    });
  });

  it("imports a LoRA from a native file selection and refreshes the library", async () => {
    let installed = false;
    const lora = {
      path: "/models/style.safetensors",
      filename: "style.safetensors",
      bytes_on_disk: 1024,
      keywords: [],
      keyword_source: "none" as const,
      architecture: null,
      architecture_source: "none" as const,
      compatibility: "unknown" as const,
    };
    const add = vi.fn<NonNullable<MockCallHandlers["lorasImport"]>>(() => {
      installed = true;
      return { status: "ok", data: lora };
    });
    await mount("models", {
      appStatus: () => ({
        status: "ok",
        data: { ...mockAppStatus, ui_state: { onboarding: { completed: true } } },
      }),
      lorasList: () => ({ status: "ok", data: { loras: installed ? [lora] : [] } }),
      filesPickOpen: () => ({
        status: "ok",
        data: { sources: [{ uri: "content://chosen-adapter" }] },
      }),
      lorasImport: add,
    });
    await click("LoRAs");
    expect(await screen.findByRole("heading", { name: "LoRA library" })).toBeTruthy();
    const [importFile] = await screen.findAllByRole("button", { name: "Import file" });
    fireEvent.click(importFile!);
    expect(await screen.findByText("style.safetensors")).toBeTruthy();
    expect(add.mock.calls[0]?.[0]).toEqual({ source: { uri: "content://chosen-adapter" } });
  });

  it("imports several model files at once and reports the ones it skipped", async () => {
    const modelPreview = (name: string) => ({
      kind: "model_file",
      name,
      digest: `digest-${name}`,
      content: {
        kind: "model",
        model_kind: "chat",
        model_file_required: false,
        name: `vendor/${name}`,
        provider_id: "openrouter",
        provider_label: "My OpenRouter",
        display_name: name,
        input_scopes: ["text"],
        output_scopes: ["text"],
        settings: {},
      },
      uec3: null,
      images: [],
      warnings: [],
    });
    let imported = false;
    const commit = vi.fn<NonNullable<MockCallHandlers["importCommit"]>>(() => {
      imported = true;
      return { status: "ok", data: { kind: "imported", file_kind: "model_file", id: "imported", warnings: [] } };
    });
    await mount("models", {
      modelsList: () => ({
        status: "ok",
        data: {
          models: imported ? [model, { ...model, id: "imported", display_name: "Fresh model" }] : [model],
          default_model_id: null,
          revision: 21,
        },
      }),
      filesPickOpen: (request) => {
        expect(request).toEqual({ kinds: ["json"], multiple: true });
        return {
          status: "ok",
          data: {
            sources: [
              { uri: "/exports/Fresh%20model.uec" },
              { uri: "/exports/orphan.uec" },
              { uri: "/exports/aria.json" },
            ],
          },
        };
      },
      importPreview: ({ source }) =>
        source.uri.endsWith("orphan.uec")
          ? {
              status: "error",
              error: { code: "not_found", message: "no provider account", details: { type: "invalid_field", field: "provider_id" } },
            }
          : source.uri.endsWith("aria.json")
            ? { status: "ok", data: { ...modelPreview("Aria"), kind: "character_card", content: { kind: "persona" } } as never }
            : { status: "ok", data: modelPreview("Fresh model") as never },
      importCommit: commit,
    });
    await screen.findByText("Your models");
    await click(/^Import( models)?$/);
    expect(await screen.findByText("Imported 1 of 3 models")).toBeTruthy();
    expect(screen.getByText("orphan.uec: Add its provider first, then import it again")).toBeTruthy();
    expect(screen.getByText("aria.json: Not a model file")).toBeTruthy();
    expect(commit).toHaveBeenCalledOnce();
    expect(commit.mock.calls[0]?.[0]).toMatchObject({ source: { uri: "/exports/Fresh%20model.uec" }, digest: "digest-Fresh model", options: {} });
    expect(await screen.findByText("Fresh model")).toBeTruthy();
  });

  it("downloads the selected GGUF at its listed revision and requests model registration", async () => {
    const download = vi.fn<NonNullable<MockCallHandlers["hfDownload"]>>(() => ({
      status: "ok",
      data: { job_id: "download" },
    }));
    await mount("models", {
      appStatus: () => ({
        status: "ok",
        data: { ...mockAppStatus, ui_state: { onboarding: { completed: true } } },
      }),
      jobsList: () => ({ status: "ok", data: { items: [], next_cursor: null } }),
      hfSearch: () => ({
        status: "ok",
        data: {
          models: [
            {
              model_id: "author/model",
              author: "author",
              likes: 0,
              downloads: 10,
              tags: [],
              pipeline_tag: null,
              last_modified: null,
              trending_score: null,
            },
          ],
        },
      }),
      hfModelFiles: () => ({
        status: "ok",
        data: {
          model_id: "author/model",
          revision: "commit123",
          author: "author",
          likes: 0,
          downloads: 10,
          tags: [],
          architecture: null,
          context_length: null,
          parameter_count: null,
          last_modified: null,
          files: [
            {
              filename: "model.gguf",
              display_name: null,
              parts: [],
              size: 1024,
              quantization: "Q4_K_M",
              is_mmproj: false,
              is_mtp: false,
              is_dflash: false,
              imatrix: false,
            },
          ],
        },
      }),
      hfBrowserLinks: () => ({
        status: "ok",
        data: { repository_base: "https://huggingface.co", ollama_prefix: "hf.co/" },
      }),
      hfAuthStatus: () => ({ status: "ok", data: { type: "missing" } }),
      hfReadme: () => ({ status: "ok", data: { markdown: "Model information" } }),
      hfAvatars: () => ({ status: "ok", data: { avatars: [] } }),
      localModelsList: () => ({ status: "ok", data: { files: [] } }),
      hfRecommendation: () => ({
        status: "ok",
        data: {
          preview: null,
          hardware_available: false,
          metadata_available: false,
          available_ram: 0,
          available_vram: 0,
          supports_gpu_offload: false,
          unified_memory: false,
          total_available: 0,
          kv_base_per_token: null,
          kv_context_cap: null,
          model_max_context: 0,
          arch: null,
          files: [],
          best: null,
          gpu_layer_count: null,
          kv_types: [],
          plan: null,
        },
      }),
      hfDownload: download,
    });
    await click(/Get models/);
    await click(/model.*author/);
    await click("Choose a file");
    fireEvent.click(await screen.findByRole("radio", { name: /Q4_K_M/ }));
    await click("Download Q4_K_M");
    await waitFor(() => expect(download).toHaveBeenCalled());
    expect(download.mock.calls[0]?.[0]).toMatchObject({
      repo: "author/model",
      revision: "commit123",
      file: "model.gguf",
      setup: { create_model: true },
    });
  });
});

describe("custom provider editor", () => {
  const customDescriptor = {
    ...descriptor,
    kind: "custom",
    display_name: "Custom OpenAI",
    api_key: "optional" as const,
    default_endpoint: null,
  };
  it("saves custom endpoints, authentication, model mapping, roles and TLS through the account API", async () => {
    let saved: ProviderAccountSaveRequest | undefined;
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [customDescriptor] } }),
      providerAccountSave: (request) => {
        saved = request;
        return { status: "ok", data: account };
      },
    });
    await click("Add");
    fireEvent.change(screen.getByLabelText("Base URL"), {
      target: { value: "https://custom.test" },
    });
    fireEvent.change(screen.getByLabelText("Authentication"), { target: { value: "query" } });
    fireEvent.change(screen.getByLabelText("Authentication query parameter"), {
      target: { value: "token" },
    });
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "secret" } });
    fireEvent.change(screen.getByLabelText("Chat endpoint"), { target: { value: "/chat" } });
    fireEvent.click(screen.getByRole("switch", { name: "Fetch models" }));
    fireEvent.change(screen.getByLabelText("Models endpoint"), { target: { value: "/catalog" } });
    fireEvent.change(screen.getByLabelText("Model list JSON path"), {
      target: { value: "result.items" },
    });
    fireEvent.change(screen.getByLabelText("System role"), { target: { value: "developer" } });
    fireEvent.click(screen.getByRole("switch", { name: "Allow invalid TLS certificates" }));
    fireEvent.click(screen.getByRole("switch", { name: "Sync reasoning state" }));
    fireEvent.click(await submitButton());
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved).toMatchObject({
      api_key: "secret",
      account: {
        base_url: "https://custom.test",
        allow_invalid_tls: true,
        config: {
          kind: "custom",
          chat_path: "/chat",
          models_path: "/catalog",
          auth: { query: { name: "token" } },
          model_list: { list_path: "result.items" },
          roles: { system: "developer" },
          send_chat_template_kwargs: true,
        },
      },
    });
  });

  it("shows one streaming switch for a custom provider and writes it to both stream settings", async () => {
    let saved: ProviderAccountSaveRequest | undefined;
    await mount("providers", {
      providerCatalog: () => ({ status: "ok", data: { providers: [customDescriptor] } }),
      providerAccountSave: (request) => {
        saved = request;
        return { status: "ok", data: account };
      },
    });
    await click("Add");
    expect(screen.queryByRole("switch", { name: "Stream responses" })).toBeNull();
    fireEvent.change(screen.getByLabelText("Base URL"), {
      target: { value: "https://custom.test" },
    });
    fireEvent.change(screen.getByLabelText("API key"), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("switch", { name: "Supports streaming" }));
    fireEvent.click(await submitButton());
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved?.account.streaming_enabled).toBe(false);
    expect(saved?.account.config).toMatchObject({ streaming: false });
  });

  it("supports custom Anthropic without authentication and requires a models endpoint when discovery is enabled", async () => {
    let saved: ProviderAccountSaveRequest | undefined;
    await mount("providers", {
      providerCatalog: () => ({
        status: "ok",
        data: {
          providers: [
            { ...customDescriptor, kind: "custom-anthropic", display_name: "Custom Anthropic" },
          ],
        },
      }),
      providerAccountSave: (request) => {
        saved = request;
        return { status: "ok", data: account };
      },
    });
    await click("Add");
    expect((screen.getByLabelText("Chat endpoint") as HTMLInputElement).value).toBe("/v1/messages");
    expect(screen.queryByLabelText("Tool choice mode")).toBeNull();
    fireEvent.change(screen.getByLabelText("Authentication"), { target: { value: "none" } });
    expect(screen.queryByLabelText("API key")).toBeNull();
    fireEvent.change(screen.getByLabelText("Base URL"), {
      target: { value: "http://localhost:8080" },
    });
    fireEvent.click(screen.getByRole("switch", { name: "Fetch models" }));
    fireEvent.change(screen.getByLabelText("Models endpoint"), { target: { value: "" } });
    expect((await submitButton()).hasAttribute("disabled")).toBe(
      true,
    );
    fireEvent.click(screen.getByRole("switch", { name: "Fetch models" }));
    fireEvent.click(await submitButton());
    await waitFor(() => expect(saved).toBeDefined());
    expect(saved).toMatchObject({
      api_key: null,
      account: { config: { auth: "none", models_path: null, chat_path: "/v1/messages" } },
    });
  });
});
