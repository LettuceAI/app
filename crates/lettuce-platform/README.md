# lettuce-platform

Confined filesystem access, resumable model installs, OS memory-pressure listeners, and the eSpeak NG wrapper.

This is the only crate allowed to depend on `cap-std` and `cap-primitives` (enforced by `scripts/check-architecture.sh`). Nothing in the workspace should be passing around raw app-data paths or calling `std::fs` directly on managed storage.

## Managed files

`FilesystemAuthority` is created once at startup in `lettuce-app` from a `DirectorySnapshot`. It hands out `ManagedFiles` along with scoped `ReadCapability` and `WriteCapability` tokens for specific roots (`Diagnostics`, `ImportStaging`, `JobStaging`, `MediaBlobs`, `Quarantine`, `Trash`, `PrivatePersistent`).

Callers address files with `ObjectKey`, built from checked path segments rather than parsed strings. Directories are opened with no-follow relative to root descriptors, so symlinks anywhere along the path fail with `SymlinkEscape`. Writes go through a sibling `.lettuce-stage-<uuid>` file, fsync, and atomic rename or `CreateNew` publish.

There is also a narrow database-directory capability for SQLite file moves, sidecar checks, and deletion without opening up general listing or removal on `PrivatePersistent`.

## Install store

`ConfinedInstallStore` (`install.rs`) is for large files that need resumable downloads and a real filesystem path once installed (GGUF models, Whisper, Kokoro, Thymos, sync media, backup staging). Partial paths never leave the crate; only a committed `InstalledFile` exposes `native_path()`.

## eSpeak NG and memory pressure

Kokoro phonemization needs eSpeak NG. Desktop runs `espeak-ng --ipa --stdin -q -v <lang>` via `EspeakNgProcess`; Android dynamically loads `libttsespeak.so` through `EspeakNgLibrary` behind a process-wide mutex using the `espeak-ng-data` bundled with Kokoro.

`system_memory` reads RAM via `sysinfo`. `MemoryPressureMonitor` hooks into Linux PSI, Windows resource notifications, Apple `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`, and Android `ComponentCallbacks2` so the app can react to low-memory pressure without polling.
