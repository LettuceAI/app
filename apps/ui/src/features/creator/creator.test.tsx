import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { toast } from "@lettuceai/crisp";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CharacterSummary, CreatorDeleteRequest, CreatorEditRequest, CreatorRegenerateRequest, CreatorSendRequest, CreatorRevisionRequest, CreatorStartRequest, CreatorView, SettingsView } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers, type MockStreamHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));
beforeEach(() => {
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600);
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(1000);
});
afterEach(() => { toast.dismiss(); cleanup(); vi.restoreAllMocks(); });
const ok = <T,>(data: T) => ({ status: "ok" as const, data });
const failure = () => ({ status: "error" as const, error: { code: "unavailable" as const, message: "private diagnostic", details: null } });
const initial = (): CreatorView => {
  const draft = { name: "Mira", definition: "A lighthouse keeper.", scenes: [], avatar: null };
  const proposal = { id: "first", parent_id: null, ordinal: 0, source: "start" as const, draft, created_at: 1 };
  return {
    summary: { id: "work", kind: "character", name: "Mira", target_id: null, applied_id: null, updated_at: 1 },
    revision: 1, proposal, history: [proposal], turns: [], latest_turn_id: null, active_job_id: null, reviewed: false, resume_proposal_id: null, target_changed: false, model_profile_id: null, images: [],
  };
};

async function setup(overrides: MockCallHandlers = {}, phone = false, path = "/creator/work", streams: MockStreamHandlers = {}) {
  let work = initial();
  const edits: CreatorEditRequest[] = [];
  const reviews: CreatorRevisionRequest[] = [];
  const applies: CreatorRevisionRequest[] = [];
  const transport = createMockTransport({ streams, calls: {
    appStatus: () => ok({ ...mockAppStatus, platform: phone ? "android" : "other", ui_state: { onboarding: { completed: true } } }),
    settingsGet: () => ok({ revision: 1, default_model_profile_id: null, global: { dynamic_memory: { enabled: false }, creation_helper: { model_profile_id: null, streaming: true, enabled_tools: null, tool_fallback: "native" } } } as unknown as SettingsView),
    modelsList: () => ok({ models: [], default_model_id: null, revision: 1 }),
    libraryCounts: () => ok({ characters: 0, personas: 0, lorebooks: 0, images: 0, audio: 0 }),
    charactersList: () => ok({ items: [], next_cursor: null }),
    personasList: () => ok({ items: [], next_cursor: null, default_persona: { persona_id: null, revision: 1, created_at: 1, updated_at: 1 } }),
    conversationsList: () => ok({ items: [], next_cursor: null }),
    conversationsLatestByCharacter: () => ok({ items: [], next_cursor: null }),
    creatorsList: () => ok({ items: [work.summary], next_cursor: null }),
    creatorGet: () => ok(structuredClone(work)),
    creatorEdit: (request) => {
      edits.push(request);
      const proposal = { id: `edit-${work.revision + 1}`, parent_id: work.proposal.id, ordinal: work.proposal.ordinal + 1, source: "edit" as const, draft: request.draft, created_at: 2 };
      work = { ...work, revision: work.revision + 1, proposal, history: [...work.history, proposal], reviewed: false };
      return ok(work);
    },
    creatorReview: (request) => {
      reviews.push(request);
      work = { ...work, revision: work.revision + 1, reviewed: true, proposal: { ...work.proposal, id: "reviewed", parent_id: work.proposal.id, source: "review" } };
      return ok(work);
    },
    creatorApply: (request) => {
      applies.push(request);
      work = { ...work, summary: { ...work.summary, applied_id: "saved-character" } };
      return ok(work);
    },
    ...overrides,
  } });
  const history = createMemoryHistory({ initialEntries: [path] });
  const runtime = await createAppRuntime({ transport, history, i18n: await createTestI18n("en") });
  await act(async () => { render(<App runtime={runtime} />); });
  if (path !== "/creator") await screen.findByDisplayValue("Mira");
  return { runtime, history, edits, reviews, applies };
}

describe("Smart creator", () => {
  it.each(["Save changes", "Create new character"])("resumes the same session and waits for %s at review", async (choice) => {
    let work = initial();
    work.summary.applied_id = "original";
    work.reviewed = true;
    const writes: string[] = [];
    const save = (id: string) => {
      writes.push(id);
      work = { ...work, summary: { ...work.summary, applied_id: id } };
      return ok(work);
    };
    await setup({
      creatorGet: () => ok(structuredClone(work)),
      creatorResume: (request) => {
        expect(request).toMatchObject({ workflow_id: "work", proposal_id: work.proposal.id, expected_revision: work.revision });
        const proposal = { ...work.proposal, id: writes.length ? "again" : "resumed", parent_id: work.proposal.id, ordinal: work.history.length, source: "edit" as const };
        work = {
          ...work, revision: 2, proposal, reviewed: false, resume_proposal_id: proposal.id,
          history: [...work.history, proposal], summary: { ...work.summary, applied_id: null, target_id: "original" },
        };
        return ok(work);
      },
      creatorReview: (request) => {
        expect(request.proposal_id).toBe("resumed");
        work = { ...work, reviewed: true, revision: 3, proposal: { ...work.proposal, id: "reviewed" } };
        return ok(work);
      },
      creatorApply: () => save("original"),
      creatorSaveCopy: () => save("copy"),
    });
    fireEvent.click(screen.getByRole("button", { name: "Resume" }));
    const review = await screen.findByRole("button", { name: "Review and save" });
    await waitFor(() => expect((review as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(review);
    const sheet = await screen.findByRole("dialog", { name: "Review and save" });
    expect(within(sheet).getByText(/Update “Mira”/)).toBeTruthy();
    expect(writes).toEqual([]);
    if (choice !== "Save changes") fireEvent.click(within(sheet).getByRole("button", { name: /^Create new character.*stays as it is/ }));
    fireEvent.click(within(sheet).getByRole("button", { name: choice }));
    await waitFor(() => expect(writes).toEqual([choice === "Save changes" ? "original" : "copy"]));
    const resume = await screen.findByRole("button", { name: "Resume" });
    fireEvent.click(resume);
    const again = await screen.findByRole("button", { name: "Review and save" });
    await waitFor(() => expect((again as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(again);
    const next = await screen.findByRole("dialog", { name: "Review and save" });
    expect(within(next).getByRole("button", { name: "Save changes" })).toBeTruthy();
  });

  it("keeps the copy option when the linked character changes during a resumed session", async () => {
    const work = initial();
    work.summary.target_id = "original";
    work.resume_proposal_id = work.proposal.id;
    work.target_changed = true;
    await setup({ creatorGet: () => ok(work) }, true);
    fireEvent.click(screen.getByRole("button", { name: "Review and save" }));
    const sheet = await screen.findByRole("dialog", { name: "Review and save" });
    expect((within(sheet).getByRole("button", { name: /^Update “Mira”/ }) as HTMLButtonElement).disabled).toBe(true);
    expect((within(sheet).getByRole("button", { name: "Create new character" }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("confirms deletion of a session and refreshes the list", async () => {
    const work = initial();
    work.latest_turn_id = "last";
    const deleted: CreatorDeleteRequest[] = [];
    const { runtime } = await setup({
      creatorGet: () => ok(work),
      creatorsList: () => ok({ items: deleted.length ? [] : [work.summary], next_cursor: null }),
      creatorDelete: (request) => { deleted.push(request); return ok(null); },
    }, true, "/creator");
    runtime.queryClient.setQueryData(["creator", "compose", "work"], "unsent");
    const openMenu = async () => {
      fireEvent.click(await screen.findByRole("button", { name: "More for Mira" }));
      fireEvent.click(await screen.findByRole("menuitem", { name: "Delete" }));
    };
    await openMenu();
    const cancel = await screen.findByRole("button", { name: "Cancel" });
    fireEvent.click(cancel);
    expect(deleted).toHaveLength(0);
    await waitFor(() => expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull());
    await openMenu();
    fireEvent.click(await screen.findByRole("button", { name: "Delete" }));
    await screen.findByText("No drafts yet");
    expect(deleted[0]).toMatchObject({ workflow_id: "work", expected_revision: 1, proposal_id: "first", latest_turn_id: "last", applied_id: null });
    expect(runtime.queryClient.getQueryData(["creator", "compose", "work"])).toBeUndefined();
  });

  it("refreshes the list after starting an empty session", async () => {
    let started = false;
    const { runtime, history } = await setup({
      creatorsList: () => ok({ items: started ? [initial().summary] : [], next_cursor: null }),
      creatorStart: () => { started = true; return ok(initial()); },
    }, false, "/creator");
    await screen.findByText("No drafts yet");
    fireEvent.click(screen.getByRole("button", { name: /Start with an empty draft/ }));
    await waitFor(() => expect(history.location.pathname).toBe("/creator/work"));
    await act(async () => { await runtime.router.navigate({ to: "/creator" }); });
    await screen.findByText("Mira");
  });

  it("keeps the idea and its kind together across navigation", async () => {
    const { runtime } = await setup({}, false, "/creator");
    fireEvent.click(await screen.findByRole("radio", { name: "Persona" }));
    fireEvent.change(screen.getByRole("textbox", { name: "What would you like to make?" }), { target: { value: "A cartographer" } });
    await act(async () => { await runtime.router.navigate({ to: "/creator/$workflowId", params: { workflowId: "work" } }); });
    await screen.findByDisplayValue("Mira");
    await act(async () => { await runtime.router.navigate({ to: "/creator" }); });
    await screen.findByDisplayValue("A cartographer");
    expect(screen.getByRole("radio", { name: "Persona", checked: true })).toBeTruthy();
  });

  it("starts a session from an idea and sends it as the first message", async () => {
    const started: unknown[] = [];
    const sent: unknown[] = [];
    const { history } = await setup({
      creatorStart: (request) => { started.push(request); return ok(initial()); },
      creatorSend: (request) => { sent.push(request); return failure(); },
    }, false, "/creator");
    const begin = await screen.findByRole("button", { name: "Start" });
    expect((begin as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("radio", { name: "Persona" }));
    fireEvent.change(screen.getByRole("textbox", { name: "What would you like to make?" }), { target: { value: "  A tired cartographer " } });
    fireEvent.click(begin);
    await waitFor(() => expect(history.location.pathname).toBe("/creator/work"));
    expect(started[0]).toMatchObject({ kind: "persona", target_id: null });
    expect(sent[0]).toMatchObject({ workflow_id: "work", expected_revision: 1, message: "A tired cartographer" });
    expect(await screen.findByDisplayValue("A tired cartographer")).toBeTruthy();
  });

  it("starts from a saved character and resumes a saved session from its menu", async () => {
    const work = initial();
    work.summary.applied_id = "original";
    const started: unknown[] = [];
    const resumed: unknown[] = [];
    const { runtime, history } = await setup({
      creatorsList: () => ok({ items: [work.summary], next_cursor: null }),
      creatorGet: () => ok(work),
      creatorStart: (request) => { started.push(request); return ok(work); },
      creatorResume: (request) => { resumed.push(request); return ok({ ...work, summary: { ...work.summary, applied_id: null, target_id: "original" } }); },
      charactersList: () => ok({ items: [{ id: "ada", name: "Ada", description: "A clerk", avatar: null, banner: null, card_style: "circle", gradient: { type: "none" }, created_at: 1, updated_at: 1 }], next_cursor: null } as never),
    }, false, "/creator");
    fireEvent.click(await screen.findByRole("button", { name: /^Improve an existing character/ }));
    fireEvent.click(await within(await screen.findByRole("dialog")).findByRole("button", { name: /Ada/ }));
    await waitFor(() => expect(started[0]).toMatchObject({ kind: "character", target_id: "ada" }));
    await waitFor(() => expect(history.location.pathname).toBe("/creator/work"));
    await act(async () => { await runtime.router.navigate({ to: "/creator" }); });
    fireEvent.click(await screen.findByRole("button", { name: "More for Mira" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: "Resume" }));
    await waitFor(() => expect(resumed[0]).toMatchObject({ workflow_id: "work", expected_revision: 1, proposal_id: "first" }));
    await waitFor(() => expect(history.location.pathname).toBe("/creator/work"));
  });

  it("saves hand edits before review and keeps them when saving fails", async () => {
    let attempts = 0;
    const app = await setup({ creatorEdit: () => { attempts += 1; return failure(); } });
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Mira Finch" } });
    fireEvent.click(screen.getByRole("button", { name: "Review and save" }));
    await waitFor(() => expect(attempts).toBe(1));
    expect(screen.queryByRole("dialog", { name: "Review and save" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Save draft changes" }));
    await waitFor(() => expect(attempts).toBe(2));
    await waitFor(() => expect((screen.getByRole("button", { name: "Save draft changes" }) as HTMLButtonElement).disabled).toBe(false));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Mira Finch");
    expect(app.applies).toHaveLength(0);
    expect(screen.queryByText("private diagnostic")).toBeNull();
  });

  it("reviews explicitly and applies exactly the reviewed proposal", async () => {
    const app = await setup();
    fireEvent.click(screen.getByRole("button", { name: "Review and save" }));
    const sheet = await screen.findByRole("dialog", { name: "Review and save" });
    expect(app.reviews).toHaveLength(0);
    expect(app.applies).toHaveLength(0);
    fireEvent.click(within(sheet).getByRole("button", { name: "Create" }));
    await waitFor(() => expect(app.applies).toHaveLength(1));
    expect(app.reviews[0]).toMatchObject({ expected_revision: 1, proposal_id: "first" });
    expect(app.applies[0]).toMatchObject({ expected_revision: 2, proposal_id: "reviewed" });
    await screen.findByText("This version is saved.");
  });

  it("shows streamed reasoning before the first reply text", async () => {
    const work = initial();
    work.active_job_id = "job";
    work.turns.push({
      id: "turn", message: "Make her older", reply: "", reasoning: "", status: "pending", job_id: "job", base_proposal_id: "first",
      result_proposal_id: null, regenerated: false, regenerable: false, references: [], images: [], tools: [], steps: [],
    });
    await setup({ creatorGet: () => ok(work) }, false, "/creator/work", {
      jobWatch: (_args, emit) => {
        emit({ type: "text_delta", text: null, reasoning: "Checking " });
        emit({ type: "text_delta", text: null, reasoning: "the age." });
        return new Promise(() => undefined);
      },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Thought process" }));
    expect(await screen.findByText("Checking the age.")).toBeTruthy();
  });

  it("shows saved reasoning and the status of each tool call", async () => {
    const work = initial();
    const turn = {
      id: "turn", message: "Make her older", reply: "Done.", reasoning: "Checking the age.", status: "succeeded" as const, job_id: "job", base_proposal_id: "first",
      result_proposal_id: null, regenerated: false, regenerable: true, references: [], images: [],
      tools: [{ name: "write_definition", status: "succeeded" as const, image: null }, { name: "set_name", status: "failed" as const, image: null }],
      steps: [{ kind: "text" as const, text: "Done." }, { kind: "tool" as const, index: 0 }, { kind: "tool" as const, index: 1 }],
    };
    await setup({ creatorGet: () => ok({ ...work, turns: [turn] }) });
    const steps = await screen.findByRole("list", { name: "Draft changes" });
    fireEvent.click(screen.getByRole("button", { name: "Thought process" }));
    expect(await screen.findByText("Checking the age.")).toBeTruthy();
    expect(within(steps).getByText("Update the definition")).toBeTruthy();
    expect(within(steps).getByLabelText("Done")).toBeTruthy();
    expect(within(steps).getByText("Set the name")).toBeTruthy();
    expect(within(steps).getByLabelText("Failed")).toBeTruthy();
  });

  it("keeps phone draft edits while switching views and renders scene fields", async () => {
    await setup({}, true);
    fireEvent.click(screen.getByRole("tab", { name: "Draft" }));
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "Mira Finch" } });
    fireEvent.click(screen.getByRole("button", { name: "Write the first scene" }));
    expect(screen.getByLabelText("Opening message")).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Opening message"), { target: { value: "The lamp flickers." } });
    fireEvent.click(screen.getByRole("tab", { name: "Chat" }));
    fireEvent.click(screen.getByRole("tab", { name: "Draft" }));
    expect((screen.getByLabelText("Name") as HTMLInputElement).value).toBe("Mira Finch");
    expect((screen.getByLabelText("Opening message") as HTMLTextAreaElement).value).toBe("The lamp flickers.");
  });

  it("retries a failed reply by regenerating it instead of sending the message again", async () => {
    const work = initial();
    const turn = {
      id: "turn", message: "Make her older", reply: "", reasoning: "", status: "failed" as const, job_id: "job", base_proposal_id: "first",
      result_proposal_id: null, regenerated: false, regenerable: true, references: [], images: [], tools: [], steps: [],
    };
    const regenerations: CreatorRegenerateRequest[] = [];
    const sends: unknown[] = [];
    await setup({
      creatorGet: () => ok({ ...work, turns: [turn] }),
      creatorRegenerate: (request) => { regenerations.push(request); return ok({ job_id: "retry" }); },
      creatorSend: (request) => { sends.push(request); return ok({ job_id: "send" }); },
    });
    fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    await waitFor(() => expect(regenerations).toHaveLength(1));
    expect(regenerations[0]).toMatchObject({ turn_id: "turn", expected_revision: 1 });
    expect(sends).toHaveLength(0);
  });

  it("carries the draft over to the latest version when the saved item changed", async () => {
    const work = { ...initial(), target_changed: true, summary: { ...initial().summary, target_id: "character" } };
    const starts: CreatorStartRequest[] = [];
    const app = await setup({
      creatorGet: () => ok(work),
      creatorStart: (request) => { starts.push(request); return ok({ ...work, target_changed: false, summary: { ...work.summary, id: "carried" } }); },
    });
    expect((screen.getByRole("button", { name: "Review and save" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Continue on the latest version" }));
    await waitFor(() => expect(starts).toHaveLength(1));
    expect(starts[0]).toMatchObject({ kind: "character", target_id: "character", draft: work.proposal.draft });
    await waitFor(() => expect(app.history.location.pathname).toBe("/creator/carried"));
  });

  it("labels versions by where they came from and leaves review copies out", async () => {
    const work = initial();
    const edit = { id: "edit", parent_id: "first", ordinal: 1, source: "edit" as const, draft: { ...work.proposal.draft, definition: "An old lighthouse keeper." }, created_at: 2 };
    const review = { ...edit, id: "review", parent_id: "edit", ordinal: 2, source: "review" as const };
    await setup({ creatorGet: () => ok({ ...work, proposal: review, history: [work.proposal, edit, review], reviewed: true }) }, false, "/creator/work?panel=history");
    const sheet = await screen.findByRole("dialog", { name: "Draft history" });
    expect(within(sheet).getByText("Version 2")).toBeTruthy();
    expect(within(sheet).queryByText("Version 3")).toBeNull();
    expect(within(sheet).getByText(/Your edit/)).toBeTruthy();
    expect(within(sheet).getByText("Current")).toBeTruthy();
  });

  it("sends the attached characters with the message and shows them on the turn", async () => {
    const cassian: CharacterSummary = {
      id: "c1", name: "Cassian", description: "King of Welan", avatar: null, banner: null,
      card_style: "circle", gradient: { type: "none" }, revision: 7, created_at: 1, updated_at: 1,
    };
    const sends: CreatorSendRequest[] = [];
    await setup({
      charactersList: () => ok({ items: [cassian], next_cursor: null }),
      settingsGet: () => ok({ revision: 1, default_model_profile_id: "model", global: { dynamic_memory: { enabled: false }, creation_helper: { model_profile_id: null, streaming: true, enabled_tools: null, tool_fallback: "native" } } } as unknown as SettingsView),
      creatorSend: (request) => { sends.push(request); return ok({ job_id: "job" }); },
    });
    fireEvent.click(screen.getAllByRole("button", { name: /attach/i })[0]!);
    fireEvent.click(await screen.findByRole("button", { name: /^Character/ }));
    const picker = await screen.findByRole("dialog", { name: "Attach characters" });
    fireEvent.click(await within(picker).findByRole("checkbox", { name: /Cassian/ }));
    fireEvent.click(within(picker).getByRole("button", { name: "Done" }));
    fireEvent.change(screen.getByPlaceholderText("Describe what you want to create or change"), { target: { value: "Make his brother" } });
    fireEvent.keyDown(screen.getByPlaceholderText("Describe what you want to create or change"), { key: "Enter" });
    await waitFor(() => expect(sends).toHaveLength(1));
    expect(sends[0]).toMatchObject({ message: "Make his brother", references: [{ kind: "character", id: "c1" }], images: [] });
  });

  it("shows a generated image and attaches it to the next message for an edit", async () => {
    const work = initial();
    const asset = { asset_id: "image", url: "asset://image", preview_url: null };
    const turn = {
      id: "turn", message: "Make a portrait", reply: "Here she is.", reasoning: "", status: "succeeded" as const, job_id: "job", base_proposal_id: "first",
      result_proposal_id: null, regenerated: false, regenerable: true, references: [], images: [],
      tools: [{ name: "generate_image", status: "succeeded" as const, image: { asset, job_id: "image-job", failed: false } }],
      steps: [{ kind: "text" as const, text: "Here she is." }, { kind: "tool" as const, index: 0 }],
    };
    const sends: CreatorSendRequest[] = [];
    await setup({
      creatorGet: () => ok({ ...work, turns: [turn], images: [{ asset, origin: "generated" as const, turn_id: "turn" }] }),
      settingsGet: () => ok({ revision: 1, default_model_profile_id: "model", global: { dynamic_memory: { enabled: false }, creation_helper: { model_profile_id: null, streaming: true, enabled_tools: null, tool_fallback: "native" } } } as unknown as SettingsView),
      creatorSend: (request) => { sends.push(request); return ok({ job_id: "job-2" }); },
    });
    const steps = await screen.findByRole("list", { name: "Draft changes" });
    expect(within(steps).getByText("Generate an image")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Use as avatar" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Edit" }));
    const input = screen.getByPlaceholderText("Describe what you want to create or change");
    fireEvent.change(input, { target: { value: "Give her a red scarf" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(sends).toHaveLength(1));
    expect(sends[0]).toMatchObject({ message: "Give her a red scarf", images: ["image"] });
  });

  it("saves the draft from the scene drawer", async () => {
    const app = await setup();
    fireEvent.click(screen.getByRole("button", { name: "Write the first scene" }));
    const drawer = await screen.findByRole("dialog", { name: "Scene 1" });
    fireEvent.change(within(drawer).getByLabelText("Opening message"), { target: { value: "The lamp flickers." } });
    fireEvent.click(within(drawer).getByRole("button", { name: "Save draft changes" }));
    await waitFor(() => expect(app.edits).toHaveLength(1));
    expect(app.edits[0]!.draft.scenes[0]).toMatchObject({ content: "The lamp flickers." });
  });

  it("closes the avatar crop when it is cancelled from a generated image", async () => {
    const work = initial();
    const asset = { asset_id: "image", url: "asset://image", preview_url: null };
    const turn = {
      id: "turn", message: "Make a portrait", reply: "Here she is.", reasoning: "", status: "succeeded" as const, job_id: "job", base_proposal_id: "first",
      result_proposal_id: null, regenerated: false, regenerable: true, references: [], images: [],
      tools: [{ name: "generate_image", status: "succeeded" as const, image: { asset, job_id: "image-job", failed: false } }],
      steps: [{ kind: "tool" as const, index: 0 }],
    };
    const app = await setup({ creatorGet: () => ok({ ...work, turns: [turn], images: [{ asset, origin: "generated" as const, turn_id: "turn" }] }) });
    fireEvent.click(await screen.findByRole("button", { name: "Use as avatar" }));
    await waitFor(() => expect(app.history.location.search).toContain("avatarCrop"));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(app.history.location.search).not.toContain("avatarCrop"));
  });
});
