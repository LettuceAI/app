# lettuce-tauri

Tauri 3 shell for desktop (Linux, Windows, macOS), Android, and iOS. This crate holds no application logic: it opens `lettuce-app`, runs its workers, and exposes commands, events, and the `lettuce-asset` URI scheme to the webview.

It is the only crate allowed to depend on `tauri` and `tauri-specta` (checked by `scripts/check-architecture.sh`). Tauri and plugin forks are pinned to full commit hashes in the root `Cargo.toml`.

## Startup, commands, and bindings

`run()` sets up logging (`lettuce-observability`), builds the `tauri-specta` registry, and starts Tauri. In debug builds it writes TypeScript bindings to `apps/ui/src/api/generated/bindings.ts`. Regenerate them after changing any command or contract with `bun run bindings:generate` in `apps/ui`; `committed_bindings_are_current` fails `cargo test` if they drift.

The setup hook opens `ApiContext::open_desktop` over `NativeSecretStore` (app identifier `com.lettuceai.app`, matching the legacy app so migration finds existing data) and runs `lettuce_app::api::startup`. A startup gate holds the first `app_status` call (and Android's launch splash) until setup finishes. On exit, `ApiWorkers::stop` cancels active inference and jobs, stops local `sd-server`, flushes active app time, and joins worker threads.

Commands in `src/commands/` are thin wrappers over `lettuce_app::api`. Streaming commands (`conversation_send`, `job_watch`) use Tauri `Channel`s; global updates go over the single `app-event` (`AppEvent`) channel.

## Files and media

Media never crosses IPC as bytes or base64. The `lettuce-asset` URI scheme serves ready assets with MIME type, byte-range `206` support, and `?preview=512` WebP thumbnails (`http://lettuce-asset.localhost/` on Windows/Android, `lettuce-asset://localhost/` on Linux/macOS/iOS).

`src/files.rs` implements `FileAccess` per platform: `std::fs` + `tauri-plugin-dialog` on desktop, and `tauri-plugin-android-fs` (Storage Access Framework / MediaStore) on Android. `src/host.rs` (`lettuce-host`) handles single-instance focus, opened `.lettuce` / `.uec` files, and deep-link navigation.

## Builds

Desktop binary name is `lettuceai` (`lettuceai.exe` on Windows). GPU features forward to `lettuce-app` (`llama-*` and `asr-*`) and are off by default:

- Linux / Windows (CPU + Vulkan): `cargo tauri build --features vulkan`
- Linux / Windows (CUDA): `cargo tauri build --features cuda`
- macOS (Metal): `cargo tauri build --features metal`
- CPU-only dev: `cargo tauri dev`

Linux builds need WebKitGTK 4.1 dev packages (plus Vulkan headers/`glslc`/SPIRV-Headers for `vulkan`, or the CUDA toolkit for `cuda`). macOS signing keeps `entitlements.plist` (`com.apple.security.cs.disable-library-validation`) so downloaded ONNX Runtime libraries can load under hardened runtime.

## Android and iOS

`gen/android` is the committed Gradle project (minimum API 30 / Android 11, cloud backup disabled, 20 locales in `locales_config.xml`). `MainActivity` pads the native container for IME insets, `HostPlugin.kt` forwards VIEW/SEND intents and static shortcuts, and `BackgroundWorkService` (`dataSync` foreground service) keeps the process alive while jobs or generations are running. Release signing reads `gen/android/keystore.properties` (gitignored).

iOS still needs `bun run tauri ios init` in `apps/ui` to generate its native project.
