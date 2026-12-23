# lettuce-companions

Domain model for companion mode: per-chat Soul state, six-feeling emotional and relationship math, reducers for background Soul jobs (growth, consolidation, Soul writer), Thymos signal mapping, prompt-state projection, scheduled notes, and per-message effect logs.

This crate is pure. `lettuce-app` orchestrates turns/jobs and renders catalog text, `lettuce-embeddings` runs the Thymos classifier, and `lettuce-database` implements the repositories.

Every companion chat owns its own state. Relationship, feelings, Soul growth, and memories are never shared across chats; a new chat always starts from the companion's authored `CompanionSoulConfig` baseline. Because emotional state lives on per-message log rows, chat duplication is disabled for companions.

## Soul and background jobs

`soul.rs` defines `CompanionSoulConfig` (authored identity fields, 4-choice `RegulationStyle`, relationship defaults, authored facts) and per-chat `SoulState` (`SoulOwner = (character_id, conversation_id)`). Changes apply via atomic `SoulChangeSet`s with revision CAS, category mutability thresholds, lock protection, and a 40-item superseded cap.

Three model-driven jobs operate on Souls: growth (`record_growth` after a memory cycle), consolidation (`consolidate_soul` once 12 active changeable facts exist), and the preview-only Soul writer (up to 8 rounds drafting a `CompanionSoulConfig` without touching live Souls).

## Feelings, relationships, and the message log

`feelings.rs` and `state.rs` advance state per message (not over wall-clock time). Six feelings (`joy`, `warmth`, `affection`, `sadness`, `anger`, `fear`, 0..=100) move only on the companion's own messages and fade per message. Five relationship axes (`closeness`, `trust`, `affection`, `tension`, `stability`) move on both sides' messages and are keyed per `(character, persona)` so switching personas mid-chat isolates each persona's state. Pausing a chat logs messages with unchanged before/after state.

`companion_message_effects` (`effect.rs`) stores `pre_state`, delta (`CompanionTurnEffectSeed`), and `calculated_state` on every logged message for both direct and group chats. A chat's current state is simply the active branch tail's nearest visible logged row, or the baseline if none exists.

`prompt.rs` projects live state into typed bands and ordered Soul facts for prompt rendering. `scheduled_note.rs` handles recurring/one-shot `CompanionScheduledNote`s (for any character) and `GroupScheduledNote`s (with `visible_to` member filtering).
