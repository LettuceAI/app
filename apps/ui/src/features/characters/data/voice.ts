import type { LibraryVoicePreference, UserVoiceView } from "@/api/generated/bindings";

export function voiceLabel(
  voice: LibraryVoicePreference | null,
  fallback: string,
  userVoices: readonly UserVoiceView[] = [],
): string | null {
  if (!voice) return null;
  if (voice.kind === "provider") return voice.value.voice_name ?? voice.value.voice_id;
  if (voice.kind === "voice_profile") return userVoices.find((entry) => entry.id === voice.value)?.name ?? fallback;
  return fallback;
}
