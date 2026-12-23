# lettuce-characters

Authored library entities: characters, personas, reusable groups, scenes and variants, conversation starters, and presentation data (crops, chat appearance, widget trees).

This crate is pure. It defines the validated domain aggregates and synchronous repository ports; SQLite storage is in `lettuce-database`, media in `lettuce-media`, prompt/lorebook documents in `lettuce-context`, live companion state in `lettuce-companions`, and chat history in `lettuce-conversations`.

Operational structs use `serde(deny_unknown_fields)` with explicit format versions, and check `revision >= 1` and `created_at <= updated_at`. Media references are always `AssetId`s (never raw bytes, data URLs, or paths); prompts, lorebooks, models, and voices are typed IDs.

- `character.rs`, `scene.rs`, `starter.rs`, `presentation.rs`: characters, scenes/variants, starters, and widget trees. Scene and starter mutations check the character's root revision as CAS token. Companion characters may hold a `CompanionSoulConfig` in defaults (roleplay characters reject one); live Soul growth and emotions never live on the character.
- `persona.rs`: personas, `PersonaDraftUpdate`, and the singleton `PersonaDefaultState` (versioned separately so changing the default persona doesn't bump the persona's revision).
- `group.rs`: reusable group profiles (at least two members, at least one active) and optional starting scene (mutated only through `GroupRepository`).
- `ports.rs`: create plans, `CharacterDetails` / `GroupDetails`, search and dependency readers, and `ProfileDuplicateRepository` (copies authored graphs with remapped IDs without touching conversations, memories, or companion state).
