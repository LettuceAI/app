import { describe, expect, it } from "vitest";
import { defaultModelName, vendorOf } from "./vendors";

describe("model vendors", () => {
  it("names a new model without the company prefix when the company is known from the id", () => {
    expect(defaultModelName("DeepSeek: DeepSeek V3.2", "deepseek/deepseek-v3.2")).toBe("DeepSeek V3.2");
    expect(defaultModelName("Anthropic: Claude Sonnet 4.6", "anthropic/claude-sonnet-4.6")).toBe("Claude Sonnet 4.6");
    expect(defaultModelName("TheDrummer: Cydonia 24B V4.1", "thedrummer/cydonia-24b-v4.1")).toBe("TheDrummer: Cydonia 24B V4.1");
    expect(defaultModelName(null, "deepseek/deepseek-v3.2")).toBe("deepseek-v3.2");
    expect(defaultModelName("Gemini 2.5 Flash", "gemini-2.5-flash")).toBe("Gemini 2.5 Flash");
  });

  it("finds the company behind an id, or none", () => {
    expect(vendorOf("x-ai/grok-4.1-fast")?.vendor).toBe("xAI");
    expect(vendorOf("pony-alpha")).toBeNull();
    expect(vendorOf("gpt-4o-mini")?.vendor).toBe("OpenAI");
  });

  it("credits an owner/model id to its owner only", () => {
    expect(vendorOf("deepseek-ai/DeepSeek-V3.1")?.vendor).toBe("DeepSeek");
    expect(vendorOf("meta-llama/llama-4-maverick")?.vendor).toBe("Meta");
    expect(vendorOf("xtools-at/deepseek-v4-pro-qwen3.5-9b-uncensored-heretic")).toBeNull();
    expect(vendorOf("nousresearch/hermes-3-llama-3.1-405b")?.vendor).toBe("Nous Research");
    expect(vendorOf("reka/reka-flash-3")?.vendor).toBe("Reka");
    expect(vendorOf("alibaba/qwen-flash")?.vendor).toBe("Qwen");
  });

  it("looks past a serving prefix", () => {
    expect(vendorOf("TEE/deepseek-v4.1-flash")?.vendor).toBe("DeepSeek");
    expect(vendorOf("TEE/glm-5.3")?.vendor).toBe("Z.ai");
  });
});
