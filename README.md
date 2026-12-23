<h1 align="center">
  <img src=".github/assets/logo.svg" alt="" width="120" />
  <br />
  LettuceAI
</h1>

<p align="center">
  An open source app for AI roleplay and character chat, on Android, Windows, macOS and Linux.
  <br />
  <a href="https://www.lettuceai.app/download">Download</a>
  ·
  <a href="https://www.lettuceai.app/docs">Documentation</a>
  ·
  <a href="https://discord.gg/745bEttw2r">Discord</a>
  ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <img src=".github/assets/ui.webp" alt="LettuceAI: a one-on-one chat, a group chat, a companion, memories, a lorebook and the character creator" />
</p>

## About

LettuceAI is a free, open source AI roleplay and character chat app for Android, Windows, macOS and Linux. Create characters, chat one on one or in group chats, and keep long stories going with built-in memory and lorebooks. It imports SillyTavern character cards (V2 and V3).

Use your own API key with OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek and others, or run local LLMs with the built-in llama.cpp engine on desktop, Ollama or LM Studio. Chats are stored on your device, and there is no account or subscription.

## Download

Get the latest version from the [download page](https://www.lettuceai.app/download) or from [GitHub releases](https://github.com/LettuceAI/app/releases).

Android builds are published as an APK on GitHub releases; the app is not on the Play Store. Desktop builds come in two variants: the normal build runs local models on the CPU or any GPU through Vulkan (Metal on macOS), and the CUDA build is for NVIDIA cards.

## Features

- Characters, personas and group chats
- Branch a conversation or swipe through alternate replies
- Long-term memory, chapter summaries and lorebooks, so long stories hold together
- Companions whose mood and relationship with you change over time
- Works with OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek and any OpenAI-compatible API
- Runs GGUF models locally with llama.cpp on desktop, or connects to Ollama and LM Studio
- Image generation, speech recognition and text-to-speech
- Backups and encrypted sync between your own devices

## Building from source

LettuceAI is a Rust backend with a React frontend, packaged with Tauri 3 (alpha). You'll need:

- Bun 1.4.3
- Rust 1.98 or newer
- CMake and a C/C++ toolchain
- [Tauri's system dependencies](https://v2.tauri.app/start/prerequisites/) for your platform (on Linux, this includes the WebKitGTK 4.1 development packages)

Cargo pulls our Tauri and plugin forks from GitHub at the revisions pinned in [Cargo.toml](Cargo.toml).

To run the app in development mode:

```sh
bun run setup
bun run dev
```

To build a desktop bundle, run `bun run build`. Use `build:vulkan`, `build:metal` or `build:cuda` for a GPU build of the local inference engine; each has a matching `dev:` script.

### Android and iOS

For Android, install the Android SDK, NDK and a JDK, then run `bun run tauri android dev` or `bun run tauri android build`. iOS needs its native project generated first; see the [shell README](apps/tauri/README.md).

### CUDA on Linux

The CUDA scripts need GCC and G++ 14, the version pinned in [`scripts/cuda-gcc-version`](scripts/cuda-gcc-version). Install `gcc-14` and `g++-14` on your PATH; `dev:cuda` and `build:cuda` pick them up through `CC`, `CXX`, `CUDAHOSTCXX` and `NVCC_CCBIN` and ignore your default compiler. CI uses the same pin. If you call Cargo or Tauri directly, set those variables yourself, and start from a fresh build directory if an existing CMake build was configured with a different host compiler.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. It covers the required checks and the project's rules on AI-assisted code. Open an issue first if you plan a large feature or a change to how user data is stored.

To report a bug, open an [issue](https://github.com/LettuceAI/app/issues) with your app version, platform and the steps to reproduce it. Remove API keys and private chat content from any logs you attach.

## License

LettuceAI is licensed under the [GNU Affero General Public License v3.0](LICENSE).
