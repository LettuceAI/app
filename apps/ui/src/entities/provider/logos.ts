import ai2 from "./assets/ai2.svg";
import ai21 from "./assets/ai21_light.svg";
import anthropic from "./assets/anthropic_light.svg";
import arcee from "./assets/arcee.svg";
import baidu from "./assets/baidu.svg";
import bytedance from "./assets/bytedance.svg";
import cerebras from "./assets/cerebras.svg";
import chutes from "./assets/chutes.webp";
import cohere from "./assets/cohere.svg";
import deepseek from "./assets/deepseek.svg";
import elevenlabs from "./assets/elevenlabs_light.svg";
import featherless from "./assets/featherless.svg";
import fishaudio from "./assets/fishaudio_light.svg";
import gemini from "./assets/gemini.svg";
import groq from "./assets/groq.svg";
import hunyuan from "./assets/hunyuan.svg";
import ibm from "./assets/ibm_light.svg";
import inception from "./assets/inception_light.svg";
import intenserp from "./assets/intenserp.png";
import kokoro from "./assets/kokoro.svg";
import ling from "./assets/ling.svg";
import liquid from "./assets/liquid_light.svg";
import literouter from "./assets/literouter.png";
import llamaCpp from "./assets/llama-cpp.svg";
import lmstudio from "./assets/lmstudio_light.png";
import longcat from "./assets/longcat_light.svg";
import meta from "./assets/meta.svg";
import microsoft from "./assets/microsoft.svg";
import minimax from "./assets/minimax.svg";
import mistral from "./assets/mistralai_light.svg";
import moonshot from "./assets/moonshot_light.svg";
import nanogpt from "./assets/nanogpt.png";
import nousresearch from "./assets/nousresearch_light.svg";
import nova from "./assets/nova.svg";
import nvidia from "./assets/nvidia.svg";
import ollama from "./assets/ollama_light.png";
import openai from "./assets/openai_light.svg";
import openrouter from "./assets/openrouter_light.svg";
import perplexity from "./assets/perplexity.svg";
import pollinations from "./assets/pollinations.svg";
import qwen from "./assets/qwen.svg";
import reka from "./assets/reka_light.svg";
import stableDiffusionCpp from "./assets/stable-diffusion-cpp.png";
import stepfun from "./assets/stepfun.svg";
import upstage from "./assets/upstage.svg";
import xai from "./assets/xai_light.svg";
import xiaomi from "./assets/xiaomimimo_light.svg";
import zai from "./assets/zai_light.svg";

const providerLogos: Readonly<Record<string, string>> = {
  openai,
  anthropic,
  gemini,
  "gemini-agent-platform-express": gemini,
  openrouter,
  deepseek,
  mistral,
  xai,
  moonshot,
  zai,
  qwen,
  groq,
  cerebras,
  nvidia,
  chutes,
  featherless,
  nanogpt,
  literouter,
  pollinations,
  ollama,
  lmstudio,
  llamacpp: llamaCpp,
  sdcpp: stableDiffusionCpp,
  intenserp,
  elevenlabs,
  fish_tts: fishaudio,
  fish_speech: fishaudio,
  open_ai_compatible: openai,
  open_router: openrouter,
  nano_gpt: nanogpt,
  gemini_audio: gemini,
  kokoro,
};

export const logos = {
  ai2,
  ai21,
  anthropic,
  arcee,
  baidu,
  bytedance,
  cohere,
  deepseek,
  gemini,
  hunyuan,
  ibm,
  inception,
  ling,
  liquid,
  longcat,
  meta,
  microsoft,
  minimax,
  mistral,
  moonshot,
  nousresearch,
  nova,
  nvidia,
  openai,
  perplexity,
  qwen,
  reka,
  stepfun,
  upstage,
  xai,
  xiaomi,
  zai,
} as const;

/** The logo for a catalog kind, or null for kinds that have none. */
export function providerLogo(kind: string): string | null {
  return providerLogos[kind] ?? null;
}
