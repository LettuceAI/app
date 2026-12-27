import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createMemoryHistory } from "@tanstack/react-router";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { AssetRef, AvatarGenerateRequest, AvatarGenerationOptions, JobView, MediaLibraryItem } from "@/api/generated/bindings";
import { createMockTransport, mockAppStatus, type MockCallHandlers, type MockStreamHandlers } from "@/api/mock-transport";
import { App } from "@/app/bootstrap/App";
import { createAppRuntime } from "@/app/bootstrap/runtime";
import { createTestI18n } from "@/shared/testing/i18n";
import { confirmAvatarCrop, mockAvatarCrop, mockAvatarCropImages } from "@/shared/testing/avatar-crop";

vi.mock("@/api/window-controls", () => ({ createWindowController: vi.fn().mockResolvedValue(null) }));

const ok = <T,>(data: T) => ({ status: "ok" as const, data });
const asset = (id: string): AssetRef => ({ asset_id: id, url: `asset://${id}`, preview_url: null });
const model = { id: "image-model", name: "Image model", provider_kind: "openai", supports_editing: true };
const usable: AvatarGenerationOptions = { enabled: true, model };
const job = (id: string): JobView => ({
  id, kind: "image_generate", subject: { kind: "image_request", id }, subject_detail: null, state: "succeeded",
  progress: { current: 0, total: null, unit: null, label_code: null, bytes_per_second: null }, created_at: 1, updated_at: 1, failure: null,
  result: { type: "image_generation", images: [{ asset: asset(id), mime_type: "image/png", width: 512, height: 512, text: null }], rejected_outputs: 0 },
});

async function renderCreate(calls: MockCallHandlers = {}, streams: MockStreamHandlers = {}, options: AvatarGenerationOptions = usable, imageFailures = 0) {
  mockAvatarCropImages(imageFailures);
  const history = createMemoryHistory({ initialEntries: ["/", "/personas/new"], initialIndex: 1 });
  const runtime = await createAppRuntime({
    transport: createMockTransport({
      calls: {
        appStatus: () => ok({ ...mockAppStatus, ui_state: { onboarding: { completed: true } } }),
        personasList: () => ok({ items: [], next_cursor: null, default_persona: { persona_id: null, revision: 1, created_at: 1, updated_at: 1 } }),
        assetsCropAvatar: mockAvatarCrop,
        avatarGenerationOptions: () => ok(options),
        avatarGenerate: (request: AvatarGenerateRequest) => ok({ job_id: request.request_id, model, prompt: "rendered" }),
        jobCancel: () => ok(null),
        ...calls,
      },
      streams: { jobWatch: ([{ job_id }]) => ok(job(job_id)), ...streams },
    }),
    history,
    i18n: await createTestI18n("en"),
  });
  await act(async () => { render(<App runtime={runtime} />); });
  return runtime;
}

const open = async () => {
  fireEvent.click(await screen.findByRole("button", { name: "Generate avatar" }));
  return await screen.findByRole("dialog");
};

afterEach(() => cleanup());

describe("avatar generation panel", () => {
  it("browses library images, keeps the draft on back, and crops the selected asset", async () => {
    const image: MediaLibraryItem = {
      asset: asset("library-image"), role: "image", asset_kind: "generated_image", retention: "library",
      source_label: "Forest portrait", expires_at: null, mime_type: "image/png", byte_size: 512,
      width: 800, height: 600, duration_ms: null, created_at: 1, updated_at: 1, references: [],
    };
    const list = vi.fn<NonNullable<MockCallHandlers["mediaLibraryList"]>>(({ query, cursor }) =>
      ok(cursor ? { items: [image], next_cursor: null } : { items: [], next_cursor: query === "forest" ? "second" : null }));
    const crop = vi.fn(mockAvatarCrop);
    const pickFile = vi.fn();
    const runtime = await renderCreate({ mediaLibraryList: list, assetsCropAvatar: crop, filesPickOpen: pickFile });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Juniper" } });
    const openLibrary = async () => {
      fireEvent.click(screen.getByRole("button", { name: "Choose from library" }));
      return screen.findByRole("dialog", { name: "Choose from library" });
    };

    await openLibrary();
    await act(async () => { runtime.router.history.back(); });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.getByDisplayValue("Juniper")).toBeTruthy();
    expect(crop).not.toHaveBeenCalled();

    const dialog = await openLibrary();
    fireEvent.change(within(dialog).getByRole("searchbox"), { target: { value: "forest" } });
    fireEvent.click(await within(dialog).findByRole("button", { name: "Load more" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "Forest portrait" }));
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(list).toHaveBeenCalledWith(expect.objectContaining({ kind: "image", cursor: "second", query: "forest" }));
    expect(crop).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ asset_id: "library-image" }));
    expect(document.querySelector('img[src="asset://library-image-cropped"]')).not.toBeNull();
    expect(screen.getByDisplayValue("Juniper")).toBeTruthy();
    expect(pickFile).not.toHaveBeenCalled();
  });

  it("positions and zooms an uploaded avatar before applying the cropped asset", async () => {
    const crop = vi.fn(mockAvatarCrop);
    const save = vi.fn();
    await renderCreate({
      filesPickOpen: () => ok({ sources: [{ uri: "avatar.png" }] }),
      assetsIngest: () => ok(asset("upload")),
      assetsCropAvatar: crop,
      personaSave: save,
    });
    fireEvent.click(await screen.findByRole("button", { name: "Choose image" }));
    const dialog = await screen.findByRole("dialog", { name: "Position avatar" });
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
    await waitFor(() => expect((within(dialog).getByRole("slider", { name: "Zoom" }) as HTMLInputElement).disabled).toBe(false));
    fireEvent.change(within(dialog).getByRole("slider", { name: "Zoom" }), { target: { value: "2" } });
    fireEvent.keyDown(within(dialog).getByRole("group", { name: "Position avatar" }), { key: "ArrowLeft" });
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(crop).toHaveBeenCalledExactlyOnceWith({ asset_id: "upload", x: 256, y: 150, size: 300 });
    expect(document.querySelector('img[src="asset://upload-cropped"]')).not.toBeNull();
    expect(save).not.toHaveBeenCalled();
  });

  it("zooms with the buttons and recentres the picture with the centre guide", async () => {
    const crop = vi.fn(mockAvatarCrop);
    await renderCreate({ filesPickOpen: () => ok({ sources: [{ uri: "avatar.png" }] }), assetsIngest: () => ok(asset("upload")), assetsCropAvatar: crop });
    fireEvent.click(await screen.findByRole("button", { name: "Choose image" }));
    const dialog = await screen.findByRole("dialog", { name: "Position avatar" });
    const center = within(dialog).getByRole("button", { name: "Center" }) as HTMLButtonElement;
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Zoom in" }) as HTMLButtonElement).disabled).toBe(false));
    expect(center.disabled).toBe(true);
    fireEvent.click(within(dialog).getByRole("button", { name: "Zoom in" }));
    expect(within(dialog).getByText("163%")).toBeTruthy();
    fireEvent.keyDown(within(dialog).getByRole("group", { name: "Position avatar" }), { key: "ArrowRight", shiftKey: true });
    expect(center.disabled).toBe(false);
    fireEvent.click(center);
    expect(center.disabled).toBe(true);
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(crop).toHaveBeenCalledExactlyOnceWith({ asset_id: "upload", x: 215, y: 115, size: 369 });
  });

  it("offers a retry when the picture cannot be loaded", async () => {
    const crop = vi.fn(mockAvatarCrop);
    await renderCreate({ filesPickOpen: () => ok({ sources: [{ uri: "avatar.png" }] }), assetsIngest: () => ok(asset("upload")), assetsCropAvatar: crop }, {}, usable, 1);
    fireEvent.click(await screen.findByRole("button", { name: "Choose image" }));
    const dialog = await screen.findByRole("dialog", { name: "Position avatar" });
    await within(dialog).findByText("Could not load the image");
    expect(within(dialog).queryByRole("slider", { name: "Zoom" })).toBeNull();
    expect((within(dialog).getByRole("button", { name: "Use this position" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(within(dialog).getByRole("button", { name: "Try again" }));
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(crop).toHaveBeenCalledOnce();
  });

  it("keeps the crop and lets the user retry when saving its asset fails", async () => {
    let attempts = 0;
    const crop = vi.fn<NonNullable<MockCallHandlers["assetsCropAvatar"]>>((request) => {
      if (++attempts === 1) return { status: "error", error: { code: "unavailable", message: "media store unavailable", details: null } };
      return mockAvatarCrop(request);
    });
    await renderCreate({ filesPickOpen: () => ok({ sources: [{ uri: "avatar.png" }] }), assetsIngest: () => ok(asset("upload")), assetsCropAvatar: crop });
    fireEvent.click(await screen.findByRole("button", { name: "Choose image" }));
    await confirmAvatarCrop();
    const dialog = await screen.findByRole("dialog", { name: "Position avatar" });
    await within(dialog).findByText("Could not save the avatar");
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(crop).toHaveBeenCalledTimes(2);
    expect(crop.mock.calls[1]).toEqual(crop.mock.calls[0]);
  });

  it("backs out of an uploaded crop without changing the form or saving an asset", async () => {
    const crop = vi.fn(mockAvatarCrop);
    const runtime = await renderCreate({ filesPickOpen: () => ok({ sources: [{ uri: "avatar.png" }] }), assetsIngest: () => ok(asset("upload")), assetsCropAvatar: crop });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    fireEvent.click(screen.getByRole("button", { name: "Choose image" }));
    await screen.findByRole("dialog", { name: "Position avatar" });
    await act(async () => { runtime.router.history.back(); });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(screen.getByRole("textbox", { name: "Name" })).toHaveProperty("value", "Wren");
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
    expect(crop).not.toHaveBeenCalled();
    expect(runtime.router.state.location.pathname).toBe("/personas/new");
  });

  it("generates a preview and applies it to the draft only when Use is chosen", async () => {
    const save = vi.fn();
    const runtime = await renderCreate({ personaSave: save });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    expect(runtime.router.state.location.search).toMatchObject({ avatarPanel: true });
    const use = within(dialog).getByRole("button", { name: "Use this avatar" }) as HTMLButtonElement;
    expect(use.disabled).toBe(true);
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(true));
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Use this avatar" }) as HTMLButtonElement).disabled).toBe(false));
    expect(within(dialog).getByRole("textbox", { name: "Describe the avatar" })).toHaveProperty("value", "a fox");
    expect(within(dialog).getAllByRole("img").some((image) => image.getAttribute("src")?.startsWith("asset://"))).toBe(true);
    fireEvent.click(within(dialog).getByRole("button", { name: "Use this avatar" }));
    await confirmAvatarCrop();
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(runtime.router.state.location.pathname).toBe("/personas/new");
    expect(runtime.router.state.location.search).not.toHaveProperty("avatarPanel");
    expect(document.querySelector('img[src^="asset://"]')).not.toBeNull();
    expect(screen.getByRole("button", { name: "Remove" })).toBeTruthy();
    expect(save).not.toHaveBeenCalled();
  });

  it("discards the preview when the panel is closed without Use, and back closes it before the form", async () => {
    const runtime = await renderCreate();
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Use this avatar" }) as HTMLButtonElement).disabled).toBe(false));
    await act(async () => { runtime.router.history.back(); });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(runtime.router.state.location.pathname).toBe("/personas/new");
    expect(document.querySelector('img[src^="asset://"]')).toBeNull();
    expect(screen.getByRole("textbox", { name: "Name" })).toHaveProperty("value", "Wren");
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Generate avatar" }));
  });

  it("keeps upload available and points to image settings when no model can make avatars", async () => {
    const runtime = await renderCreate({}, {}, { enabled: true, model: null });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    await within(dialog).findByText("No avatar model chosen");
    expect((within(dialog).getByRole("button", { name: "Upload image" }) as HTMLButtonElement).disabled).toBe(false);
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(within(dialog).getByRole("button", { name: "Open image settings" }));
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/settings/imageGeneration"));
    expect(screen.queryByRole("dialog", { name: "Discard changes?" })).toBeNull();
    await act(async () => { runtime.router.history.back(); });
    await waitFor(() => expect(runtime.router.state.location.pathname).toBe("/personas/new"));
    expect(await screen.findByRole("textbox", { name: "Name" })).toHaveProperty("value", "Wren");
    await screen.findByRole("dialog");
  });

  it("cancels a running generation and keeps the previous avatar", async () => {
    const cancel = vi.fn(() => ok(null));
    const release: { current: () => void } = { current: () => undefined };
    const gate = new Promise<void>((resolve) => { release.current = resolve; });
    await renderCreate({ jobCancel: cancel }, { jobWatch: async ([{ job_id }]) => { await gate; return ok({ ...job(job_id), state: "cancelled" as const, result: null }); } });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(cancel).toHaveBeenCalledTimes(1));
    release.current();
    await within(dialog).findByText("Generation cancelled");
    expect((within(dialog).getByRole("button", { name: "Use this avatar" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("edits the selected older version, not the newest one", async () => {
    const requests: AvatarGenerateRequest[] = [];
    await renderCreate({ avatarGenerate: (request: AvatarGenerateRequest) => { requests.push(request); return ok({ job_id: request.request_id, model, prompt: `rendered ${requests.length}` }); } });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    const prompt = () => within(dialog).getByRole("textbox", { name: "Describe the avatar" });
    const generate = within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement;
    await waitFor(() => expect(generate.disabled).toBe(true));
    fireEvent.change(prompt(), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await within(dialog).findByRole("button", { name: "Generated image 1" });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await within(dialog).findByRole("button", { name: "Generated image 2" });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generated image 1" }));
    fireEvent.click(within(dialog).getByRole("radio", { name: "Edit selected" }));
    fireEvent.change(within(dialog).getByRole("textbox", { name: "What to change" }), { target: { value: "blue scarf" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Apply edit" }));
    await waitFor(() => expect(requests).toHaveLength(3));
    expect(requests[2]).toMatchObject({ source_asset_id: requests[0]!.request_id, kind: { type: "edit", edit_request: "blue scarf", current_avatar_prompt: "rendered 1" } });
    fireEvent.click(within(dialog).getByRole("radio", { name: "New image" }));
    expect(prompt()).toHaveProperty("value", "a fox");
  });

  it("shows the painted mask on the preview, sends it with the edit and labels upscaled versions", async () => {
    const local = { ...model, name: "Local model", provider_kind: "sdcpp" };
    const generate = vi.fn((request: AvatarGenerateRequest) => ok({ job_id: request.request_id, model: local, prompt: "rendered" }));
    await renderCreate({
      avatarGenerate: generate,
      assetsIngest: () => ok(asset("mask")),
      imageUpscale: () => ok({ job_id: "up", history_id: null }),
      sdUpscalersList: () => ok({ models: ["4x.pth"], hires_upscaler_names: [], recommended_filename: "4x.pth", recommended_bytes: 1, recommended_installed: true }),
    }, { jobWatch: ([{ job_id }]) => ok(job_id === "up" ? { ...job("up"), result: { type: "image_upscaled" as const,
      upscaled: { asset: asset("larger"), mime_type: "image/png", width: 2048, height: 2048, history_id: null } } } : job(job_id)) }, { enabled: true, model: local });
    const dialog = await open();
    await within(dialog).findByText("Local model");
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    fireEvent.click(await within(dialog).findByRole("radio", { name: "Edit selected" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "Paint edit area" }));
    const editor = await screen.findByRole("dialog", { name: "Paint edit area" });
    const context = { beginPath: vi.fn(), moveTo: vi.fn(), lineTo: vi.fn(), stroke: vi.fn(), fillRect: vi.fn(), drawImage: vi.fn(), clearRect: vi.fn() };
    const getContext = vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(context as unknown as CanvasRenderingContext2D);
    const encode = vi.spyOn(HTMLCanvasElement.prototype, "toDataURL").mockReturnValue("data:image/png;base64,mask");
    try {
      const canvas = editor.querySelector("canvas")!;
      canvas.setPointerCapture = vi.fn();
      fireEvent.pointerDown(canvas, { pointerId: 1, clientX: 10, clientY: 10 });
      fireEvent.click(within(editor).getByRole("button", { name: "Save" }));
      await within(dialog).findByRole("button", { name: "Edit mask" });
      expect(dialog.querySelector("figure canvas")).not.toBeNull();
      fireEvent.click(within(dialog).getByRole("radio", { name: "New image" }));
      expect(dialog.querySelector("figure canvas")).toBeNull();
      fireEvent.click(within(dialog).getByRole("radio", { name: "Edit selected" }));
      expect(dialog.querySelector("figure canvas")).not.toBeNull();
      fireEvent.change(within(dialog).getByRole("textbox", { name: "What to change" }), { target: { value: "blue scarf" } });
      fireEvent.click(within(dialog).getByRole("button", { name: "Apply edit" }));
      await within(dialog).findByRole("button", { name: "Edited image 1" });
    } finally {
      getContext.mockRestore();
      encode.mockRestore();
    }
    expect(generate).toHaveBeenLastCalledWith(expect.objectContaining({ mask_asset_id: "mask" }));
    expect(dialog.querySelector("figure canvas")).toBeNull();
    const upscale = within(dialog).getByRole("button", { name: "Upscale" }) as HTMLButtonElement;
    await waitFor(() => expect(upscale.disabled).toBe(false));
    fireEvent.click(upscale);
    await within(dialog).findByRole("button", { name: "Upscaled image 1" });
  });

  it("reattaches after the watch disconnects without admitting another request", async () => {
    let watches = 0;
    const generate = vi.fn((request: AvatarGenerateRequest) => ok({ job_id: request.request_id, model, prompt: "rendered" }));
    await renderCreate({ avatarGenerate: generate }, { jobWatch: ([{ job_id }]) => { if (++watches === 1) throw new Error("stream disconnected"); return ok(job(job_id)); } });
    fireEvent.change(await screen.findByRole("textbox", { name: "Name" }), { target: { value: "Wren" } });
    const dialog = await open();
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(true));
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await within(dialog).findByText("Waiting for the result");
    expect(within(dialog).getByRole("textbox", { name: "Describe the avatar" })).toHaveProperty("value", "a fox");
    fireEvent.click(within(dialog).getByRole("button", { name: "Try again" }));
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Use this avatar" }) as HTMLButtonElement).disabled).toBe(false));
    expect(generate).toHaveBeenCalledTimes(1);
    expect(watches).toBe(2);
  });

  it("allows closing after a watch disconnect and cancels the known job", async () => {
    const cancel = vi.fn(() => ok(null));
    await renderCreate({ jobCancel: cancel }, { jobWatch: () => { throw new Error("disconnected"); } });
    const dialog = await open();
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    await within(dialog).findByText("Waiting for the result");
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    await waitFor(() => expect(cancel).toHaveBeenCalledTimes(1));
  });

  it("lets the user retry a failed cancellation while the job is still running", async () => {
    const release: { current: () => void } = { current: () => undefined };
    const gate = new Promise<void>((resolve) => { release.current = resolve; });
    let cancellations = 0;
    const cancel = vi.fn(() => {
      if (++cancellations === 1) throw new Error("cancel disconnected");
      release.current();
      return ok(null);
    });
    await renderCreate({ jobCancel: cancel }, { jobWatch: async ([{ job_id }]) => { await gate; return ok({ ...job(job_id), state: "cancelled" as const, result: null }); } });
    const dialog = await open();
    fireEvent.change(within(dialog).getByRole("textbox", { name: "Describe the avatar" }), { target: { value: "a fox" } });
    await waitFor(() => expect((within(dialog).getByRole("button", { name: "Generate" }) as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(within(dialog).getByRole("button", { name: "Generate" }));
    fireEvent.click(await within(dialog).findByRole("button", { name: "Cancel" }));
    await within(dialog).findByText("Could not cancel");
    const retry = within(dialog).getByRole("button", { name: "Try again" });
    expect((retry as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(retry);
    await waitFor(() => expect(cancel).toHaveBeenCalledTimes(2));
    await within(dialog).findByText("Generation cancelled");
  });
});
