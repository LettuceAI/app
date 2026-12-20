import { logos } from "./logos";

export interface ModelVendor {
  match: RegExp;
  vendor: string;
  logo: string;
}

export const modelVendors: readonly ModelVendor[] = [
  { match: /anthropic|claude/, vendor: "Anthropic", logo: logos.anthropic },
  { match: /openai|gpt-|\bo[134]\b/, vendor: "OpenAI", logo: logos.openai },
  { match: /google|gemini|gemma/, vendor: "Google", logo: logos.gemini },
  { match: /deepseek/, vendor: "DeepSeek", logo: logos.deepseek },
  { match: /z-ai|zai|glm/, vendor: "Z.ai", logo: logos.zai },
  { match: /moonshot|kimi/, vendor: "Moonshot", logo: logos.moonshot },
  { match: /qwen|alibaba/, vendor: "Qwen", logo: logos.qwen },
  { match: /x-ai|grok/, vendor: "xAI", logo: logos.xai },
  { match: /mistral|mixtral/, vendor: "Mistral", logo: logos.mistral },
  { match: /nvidia|nemotron/, vendor: "NVIDIA", logo: logos.nvidia },
  { match: /nousresearch|(^|\/)hermes-/, vendor: "Nous Research", logo: logos.nousresearch },
  { match: /^meta(-llama)?\/|(^|\/)llama/, vendor: "Meta", logo: logos.meta },
  { match: /minimax/, vendor: "MiniMax", logo: logos.minimax },
  { match: /inclusionai|(^|\/)(ling|ring)-/, vendor: "inclusionAI", logo: logos.ling },
  { match: /xiaomi|(^|\/)mimo/, vendor: "Xiaomi", logo: logos.xiaomi },
  { match: /^amazon\/|(^|\/)nova-/, vendor: "Amazon", logo: logos.nova },
  { match: /tencent|hunyuan/, vendor: "Tencent", logo: logos.hunyuan },
  { match: /stepfun|(^|\/)step-/, vendor: "StepFun", logo: logos.stepfun },
  { match: /bytedance|doubao|(^|\/)seed-/, vendor: "ByteDance", logo: logos.bytedance },
  { match: /^microsoft\/|(^|\/)phi-/, vendor: "Microsoft", logo: logos.microsoft },
  { match: /cohere|(^|\/)command-/, vendor: "Cohere", logo: logos.cohere },
  { match: /baidu|ernie/, vendor: "Baidu", logo: logos.baidu },
  { match: /meituan|longcat/, vendor: "Meituan", logo: logos.longcat },
  { match: /^liquid\/|(^|\/)lfm/, vendor: "Liquid AI", logo: logos.liquid },
  { match: /upstage|(^|\/)solar-/, vendor: "Upstage", logo: logos.upstage },
  { match: /^inception\/|(^|\/)mercury/, vendor: "Inception", logo: logos.inception },
  { match: /^reka(ai)?\/|(^|\/)reka-/, vendor: "Reka", logo: logos.reka },
  { match: /ibm|(^|\/)granite/, vendor: "IBM", logo: logos.ibm },
  { match: /perplexity|(^|\/)sonar/, vendor: "Perplexity", logo: logos.perplexity },
  { match: /ai21|(^|\/)jamba/, vendor: "AI21", logo: logos.ai21 },
  { match: /arcee/, vendor: "Arcee AI", logo: logos.arcee },
  { match: /allenai|(^|\/)olmo/, vendor: "Ai2", logo: logos.ai2 },
];

/** Leading id segments that name how a model is served, not who made it (NanoGPT's trusted execution variants). */
const servingPrefixes = ["tee/"];

/**
 * The vendor a model id belongs to, read from its id. In an `owner/model` id only the owner counts, so a
 * fine-tune named after its base model (`someone/deepseek-…`) is not credited to that model's maker.
 */
export function vendorOf(modelId: string): ModelVendor | null {
  let id = modelId.toLowerCase();
  const prefix = servingPrefixes.find((candidate) => id.startsWith(candidate));
  if (prefix) id = id.slice(prefix.length);
  const parts = id.split("/");
  const key = parts.length === 2 ? `${parts[0]}/` : id;
  return modelVendors.find((vendor) => vendor.match.test(key)) ?? null;
}

/**
 * The name a model gets when it is added: the provider's name for it, or the last part of its id, without the
 * "Company: " prefix aggregators put in front when the company is known from the id.
 */
export function defaultModelName(displayName: string | null, modelId: string): string {
  const name = displayName ?? (modelId.split("/").at(-1) || modelId);
  if (!vendorOf(modelId)) return name;
  const colon = name.indexOf(": ");
  return colon > 0 && colon < name.length - 2 ? name.slice(colon + 2) : name;
}
