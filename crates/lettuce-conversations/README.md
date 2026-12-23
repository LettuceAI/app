# lettuce-conversations

Domain model for direct and group conversations: launch snapshots, branch trees, immutable message revisions and candidates, generation turns and attempts, tool execution lifecycles, and repository contracts.

This crate is pure. `lettuce-database` implements the synchronous repository ports, `lettuce-app` handles context assembly and turn execution, and `lettuce-providers` / `lettuce-inference` consume `InferenceRequest` and return `InferenceOutcome`.

## Conversations, branches, and messages

`Conversation` (`model.rs`) covers both `Direct` and `Group` chats. Launch freezes immutable snapshots (character, persona, scene, prompt, lorebooks, model, memory, voice) as protected artifacts (`snapshot.rs`, `document.rs`, `artifact.rs`). Subsequent changes live in `CurrentConversationSettings`, and `effective_settings.rs` / `membership.rs` resolve launch values against explicit overrides and live group membership.

Messages (`content.rs`) live on a tree of branches and are never edited in place. Edits append `MessageRevision`s (recording `supersedes_candidate_id` when editing an assistant variant); regenerations append `MessageCandidate`s. `Scene` is an authorless role rendered through scene context rather than as a chat role. `scene_tag.rs` extracts `<img>...</img>` prompts from replies, and `clock.rs` implements the per-chat story clock (`Live`, `Frozen`, `Ticking`).

Every write command (`commands.rs`) carries an expected revision and an `OperationToken` (idempotency key + request digest), returning `MutationCommit<T>` with operation and outbox records committed together. At most one non-terminal `GenerationTurn` may exist per conversation.

## Turns, checkpoints, and tools

`generation.rs` defines the turn/attempt state machines (`Created -> Preparing -> [SelectingSpeaker] -> ContextPrepared -> Running -> Finalizing -> Succeeded | Failed | Cancelled | Interrupted`). `speaker_policy.rs` handles deterministic group speaker selection (`@mention`, heuristic, round-robin).

`InitialInferenceRepository` and `SpeakerInferenceRepository` fingerprint and checkpoint provider calls so crash recovery replays settled results without re-rendering changed state or double-dispatching. `tool.rs` validates and persists proposed tool calls before execution and transitions multi-call rounds atomically via `transition_tool_execution_batch`.
