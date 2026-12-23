# lettuce-settings

Typed app settings, device-local settings, shell UI state, and the secret store.

This crate does not touch SQLite; `lettuce-database` implements `GlobalSettingsStore`, `DeviceSettingsStore`, and `DeviceUiStateStore`. It is the only crate allowed to depend on `keyring`.

## Settings

`GlobalSettings` (`global.rs`) is the synced user preferences document (`deny_unknown_fields`): Pure Mode, developer mode, update/analytics flags, dynamic memory policy (scores stored in integer basis points 0..=10000), per-feature helper job defaults, `lorebook_scan_depth` (1..=20), llama.cpp defaults, and `ui_preferences` for the frontend. `StoredGlobalSettings` wraps it with a CAS revision and four FK-backed model/prompt selections.

`DeviceSettings` (`device.rs`) stays on one machine and never syncs: imported PEM root certificates, embedding family and token window, dictation Whisper model, and the local models directory. Individual fields update transactionally so concurrent edits don't overwrite each other.

`DeviceUiStateStore` keeps per-install frontend state (onboarding, dismissed hints, etc., capped at 256 KiB). It never syncs and isn't included in backups.

## Secrets

API keys and secret headers never go into settings or SQLite. Accounts store an opaque `SecretRef` UUID, paired with a `SecretPurpose` (`ProviderApiKey`, `ProviderSecretHeader`, `AudioApiKey`, `SproutApiKey`, `HuggingFaceAccessToken`, `CivitaiAccessToken`). Every store call checks the purpose and rejects mismatches. `SecretValue` is capped at 16 KiB, zeroized on drop, prints `[REDACTED]`, and is only readable inside `.with(...)`.

`NativeSecretStore` uses the OS credential store (Secret Service, Keychain, Credential Manager, Android Keystore). When no OS keyring is available, `PassphraseVault` encrypts credentials into a single file using Argon2id and XChaCha20-Poly1305. Hugging Face and CivitAI tokens use deterministic UUIDv5 references from `SecretPurpose::app_secret_ref`.
