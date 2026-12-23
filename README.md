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

LettuceAI is an app for writing stories with AI characters. You create characters and personas, talk with them one on one or in groups, and branch a conversation whenever you want to see where another reply would have taken the story. Characters remember what happened through long-term memory and chapter summaries, and lorebooks bring in details about your world when they come up.

Everything stays on your device: chats, characters, memories and settings live in a local database, and there is no account to create. You bring your own API key for a provider such as OpenAI, Anthropic, Google or OpenRouter, or run models on your own machine. When you use a remote provider, the conversation context is sent to that provider and nowhere else.

The app is free, has no subscription, and is licensed under the AGPL.

## Download

Get the latest version from the [download page](https://www.lettuceai.app/download) or from [GitHub releases](https://github.com/LettuceAI/app/releases).

Android builds are published as an APK on GitHub releases; the app is not on the Play Store. Desktop builds come in two variants: the normal build runs local models on the CPU or any GPU through Vulkan (Metal on macOS), and the CUDA build is for NVIDIA cards.

## Features

**Characters and conversations**

- Character and persona editors, scenes, and custom system prompts
- Group chats with roleplay and conversation modes and speaker selection
- Alternate replies and conversation branches, including branching a chat to another character or group
- Companions that keep an emotional state and grow with you over time

**Memory and worlds**

- Long-term memory that recalls past events when they become relevant
- Chapter summaries that keep long stories within the model's context
- Lorebooks with keyword-triggered entries

**Models**

- OpenAI, Anthropic, Google Gemini, OpenRouter, DeepSeek and many other providers
- Ollama, LM Studio, and any OpenAI or Anthropic compatible endpoint
- Local GGUF models through a built-in llama.cpp engine on desktop, with a Hugging Face model browser

**Images and voice**

- Image generation through remote providers, ComfyUI, or a local stable-diffusion.cpp engine
- Speech recognition and text-to-speech

**Your data**

- Character card imports, library exports and full backups
- Encrypted sync between your own devices, paired with a PIN

## Building from source

The backend is written in Rust, the frontend in React, and the native shell uses a Tauri 3 alpha. You need Bun 1.4.3, Rust 1.98 or newer, CMake, a C/C++ toolchain, and [Tauri's native dependencies](https://v2.tauri.app/start/prerequisites/) for your platform. Linux builds also need the WebKitGTK 4.1 development packages. Cargo fetches the Tauri and plugin forks from GitHub at the revisions pinned in [Cargo.toml](Cargo.toml).

From the repository root:

```sh
bun run setup
bun run dev
```

`bun run build` creates a desktop bundle. GPU builds use `build:cuda`, `build:vulkan` and `build:metal`, with matching `dev:` scripts.

For Android, install the SDK, NDK and JDK, then run `bun run tauri android dev` or `bun run tauri android build`. iOS needs native project initialization first; see the [shell README](apps/tauri/README.md).

<details>
<summary>CUDA builds on Linux</summary>

`dev:cuda` and `build:cuda` require the GCC/G++ major version pinned in [`scripts/cuda-gcc-version`](scripts/cuda-gcc-version), currently 14. Install `gcc-14` and `g++-14` on your PATH. These scripts select them through `CC`, `CXX`, `CUDAHOSTCXX` and `NVCC_CCBIN`, so a different default system compiler is ignored. Linux CUDA CI builds use the same pin. Direct Cargo or Tauri invocations must set those variables themselves. If you reuse a native CMake build configured with another CUDA host compiler, use a fresh build directory after changing the pin.

</details>

### Repository layout

| Path | Contents |
| --- | --- |
| [`crates/`](crates/) | Rust libraries: data, conversations, memory, providers, local inference and the rest of the app's behavior |
| [`apps/tauri/`](apps/tauri/) | The native shell that hosts the app on desktop and mobile |
| [`apps/ui/`](apps/ui/) | The React frontend |

`bun run dev:ui` runs the frontend alone in a browser against a mock backend, which is handy for quick UI work.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. It covers the required checks and the project's rules on AI-assisted code. Open an issue first if you plan a large feature or a change to how user data is stored.

To report a bug, open an [issue](https://github.com/LettuceAI/app/issues) with your app version, platform and the steps to reproduce it. Remove API keys and private chat content from any logs you attach.

## License

LettuceAI is licensed under the [GNU Affero General Public License v3.0](LICENSE).
