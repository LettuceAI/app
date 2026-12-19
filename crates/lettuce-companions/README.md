# lettuce-companions

The domain of companion mode: the companion's Soul (durable identity facts that grow over time), its emotional and relationship state, the reducers for the three background model jobs (Soul growth, Soul consolidation, Soul writer), the emotion-classifier signal mapping, the prompt state, scheduled notes, and per-turn effects.

The crate is pure. It never reads chat storage, renders prompt text or calls a model. It decides what the state is, how a model's tool calls change it, and which facts the prompt should mention; `lettuce-app` coordinates jobs, calls providers, runs the classifier (`lettuce-embeddings`) and renders every model-facing line from the built-in prompt catalog; `lettuce-database` implements the repository ports. Companion features are additive: they sit beside the ordinary chat systems and do not change them.

## Soul

`soul.rs` holds the Soul model.

- `CompanionSoulConfig` is what the author writes on a companion character (stored in `lettuce-characters`' defaults document): twelve identity text categories, typed authored facts, regulation style (four settings), relationship defaults, and prompting (a companion prompt-template reference and style notes). Serialized field names are camel case. Documents stored by older versions also carry `shareMemoryAcrossChats` and `shareSoulGrowthAcrossChats`; reading accepts and drops them, and nothing writes them again.
- `SoulState` is the durable state: the facts and a revision. A `SoulFact` has a `SoulCategory`, a semantic slot, text, confidence, weight, source ids, evidence count, validity times, a kind (authored, core, growth) and a locked flag. `SoulMutability` per category and `SoulFactPolicy` decide what growth and consolidation may touch.
- `initial_soul_state` turns authored facts into durable ones (`normalize_authored_fact`): a UUID for a blank id, confidence and weight clamped, a blank slot defaulted to its category, evidence count from the source ids, zero creation and valid-from times filled, historical facts locked.
- `SoulOwner` names a Soul: a character and the conversation that owns its Soul. Every chat has its own; a group chat holds one per companion member. There is no character-level Soul: the authored settings (`CompanionSoulConfig`) are the baseline a new chat forms its Soul from.

### Changing a Soul

Every change is a `SoulChangeSet` applied atomically at one expected revision through `SoulRepository::apply`, which records an immutable idempotency receipt. The pure functions prepare change sets:

- `prepare_growth_change_set` applies proposed facts. A fact needs confidence above its category's threshold (0.55, 0.70, 0.85 or 1.0 by mutability), confidence and weight are clamped, and a new fact in an occupied semantic slot supersedes the old one unless it is locked.
- `prepare_consolidation_change_set` applies a consolidation: core adjustments (filtered to allowed categories) and retirements, with the same thresholds and locked protection.
- `prepare_user_edit` handles the user's own edits: clear all growth (every entry, authored and locked included), remove one entry by stable id, or set an entry's lock. An edit that changes nothing returns `None` and writes nothing. User edits never prune superseded history. The change hash includes user edits only when there are any, so older receipts keep their hashes.

`apply_change_set` keeps at most 40 superseded records; `validate_state` checks the invariants. The SQLite adapter stores facts and their source and supersession lists in normalized tables and applies the pure policy inside one immediate transaction.

A 1:1 companion chat owns its Soul: launch creates it from the companion's authored settings (`ensure_chat_soul_in`), growth and consolidation write only to it, and a copy of the chat with the same companion takes the Soul along. A new chat therefore always starts from the baseline, and a character file carries no growth, no memories and no relationship. A group chat owns one Soul per companion member in the same way, and a copy of the chat takes along the Souls of the members it keeps. Growth and consolidation runs record the chat whose Soul they act on (`soul_conversation_id`, always the run's own conversation), and user edits take the owner from their caller. A run stored before every chat owned its Soul carries no `soul_conversation_id`; it still loads, and `soul_owner()` resolves it to the chat that started it, so a resumed run acts on that chat's Soul.

## Background jobs

Three model-driven jobs change a Soul. Each has a pure tool contract and reducer here, a durable run port whose checkpoint stores typed results before anything is applied, and a coordinator in `lettuce-app`. Tool descriptions and prompt lines are catalog keys the application resolves; the crate only decides the shape.

### Growth

After a successful memory run, growth reads fresh memories and records new Soul facts.

1. `growth_prompt_facts` builds the prompt input from the effective Soul: the categories in `GROWTH_PROMPT_CATEGORIES` order, the effective facts and the first `MAX_GROWTH_MEMORIES` (16) non-blank memories, numbered from zero. Labels, line formats and empty fallbacks are catalog text in `prompt_app_companion_runtime`.
2. `growth_tool_request` is the required `record_growth` tool. `parse_growth_proposals` takes the first matching native call, or the structured-text fallback, and reduces it into typed proposals. Source indices fall back to all supplied memory ids.
3. `CompanionGrowthRun` freezes the prompt input, resolved model profile, the successful memory attempt, the Soul snapshot and revision and a stable Soul operation id. Its only checkpoint stores the reduced proposals before any Soul mutation, and the proposals then go through `prepare_growth_change_set`.

The 16-memory limit is an input limit of the coordinator; it does not limit how many facts a run may propose. A growth or consolidation change set is always atomic at one expected revision.

### Consolidation

When a Soul has twelve active changeable facts (`consolidation_ready`, `CONSOLIDATION_THRESHOLD`), consolidation asks the model to merge them. `consolidation_prompt_facts` supplies the authored, core and growth facts, `consolidation_tool_request` is the required `consolidate_soul` tool, and `parse_consolidation_proposal` reads the first matching native call or the structured-text fallback into core adjustments and retirement ids, consumed by `prepare_consolidation_change_set`. `CompanionConsolidationRun` freezes one authoritative post-growth Soul snapshot and accepts one immutable proposal checkpoint.

### Soul writer

The Soul writer drafts a companion's authored configuration from a description. `soul_writer_tool_request` is a five-tool required contract (`set_identity`, `set_authored_facts`, `set_regulation_style`, `set_relationship_defaults`, `done`). `normalize_soul_writer_draft` completes a partial current JSON value with zero defaults and clamps known fields. `reduce_soul_writer_calls` applies calls in provider order until the first `done`: identity updates are non-blank partial overwrites, the four regulation settings take only their listed choices, closeness, trust and affection to [-1, 1], tension to [0, 1], and authored facts need confidence 0.7 and get a generated id, timestamps, a default or clamped weight and forced historical locking.

`soul_writer_prompt_values` builds the input values with blank-input fillers (`SoulWriterPromptText`, e.g. "Not provided."), the pretty current-Soul JSON and the final authoring instruction. `parse_soul_writer_fallback_calls` reads the structured fallback: JSON objects or arrays under several aliases, or `soul_ops`/`operations` XML roots, filtered to the six operations in call order, with numeric XML fields coerced and JSON-encoded authored facts passed to the same reducer.

`CompanionSoulWriterRun` is a preview run: one job-bound request freezes the primary and optional fallback profile, the prompt identity and revision, the exact input values, the normalized starting draft and the fallback format, and accepts at most eight ordered round checkpoints. Each checkpoint records which profile authored it; fallback rounds cannot go back to primary, an exact round replay is idempotent, and completion forbids later rounds. A preview has no way to change a character's Soul. The coordinator stops the model fallback on run persistence, dispatch evidence and replay cleanup failures; only provider and content failures continue to the alternate model.

### Usage

Growth and consolidation checkpoints keep optional normalized inference usage, and Soul-writer rounds keep primary and fallback usage separately; replaying a checkpoint does not count as new inference, and cached and reasoning details keep the difference between absent and zero. Separately, the coordinators admit every actual provider dispatch to a job-owned usage ledger before calling the provider and record returned usage before validating the response, so primary and fallback calls, retries, errors and cancellation each leave their own evidence. A dispatch interrupted before returning stays pending, never zero-cost or successful.

## Emotional and relationship state

`feelings.rs` holds the rules and `state.rs` the live state and the turn that applies them. The full description of the rules, tables and numbers is in [The emotion engine](#the-emotion-engine) below.

- `EmotionalState` (the fill levels of the six feelings joy, warmth, affection, sadness, anger and fear, plus the ones the last own message lowered) belongs to one conversation and moves only through the companion's own messages.
- `RelationshipState` (closeness, trust, affection, tension, stability) is held per chat for the companion character plus the selected persona, or an explicit default-persona scope. Messages of both sides move it.
- `apply_turn` applies one message: the labels it fires become steps per feeling, the companion's own message moves its feelings, and the feelings that drive the message move the relationship.
- Everything advances per message, not over real time: a break in the chat changes nothing. Only `replay_stored_turn`, which rebuilds turns older versions stored, still uses their time-based decay.

`CompanionStateRepository` registers a 1:1 chat (companion, persona, start hash); the state itself lives in the message log described below. It also stores the continuity episode (`CompanionContinuityEpisode`) that the prompt reads, rather than deriving it from message history.

> **Everything sticks to the chat.** For a 1:1 companion chat the relationship, the emotions, the Soul growth and the memories belong to that one chat. Nothing is shared with another chat of the same companion, so a revert, an edit or a deleted last message can only ever change the chat it happens in. Migration 0067 (`companion_chat_state_migration`) handed every existing chat the shared state it had at that moment: a chat without a log row got its relationship logged once on its newest message, a chat that grew the shared Soul got a copy of it, and a chat that used the memory pool got the pool's memories in its own space (with the cursor where it stood; the pool's summary goes to the chat that wrote it; migration 0071 moves the chat's earlier memory runs along). Restoring a backup from before that step and importing from the old app do the same for the chats they bring. Each branch without a log row of its own gets that relationship. The copied memories take an id derived from chat, branch and original, so two devices that migrate the same chat end up with the same memories. Deleting a chat deletes its Soul. Authored facts added to the companion later are the author's and reach the Souls of its existing chats; growth never crosses. The prompt of a 1:1 chat no longer says which episode of a continuing relationship it is; the continuity episode rows remain only as stored data for backup and sync. Group chats are a separate subsystem: a member's emotions, its relationships to the other members and its relationship to each of the user's personas live in the chat's checkpoints (`GroupCompanionCheckpoint`, one per message and member; the state is the member's last checkpoint on the active branch, otherwise the character's baseline), so a delete, an edit, a regenerate or a branch switch changes them with the path and no other chat sees them. Social events and replays write the same checkpoints. Each member's Soul belongs to the group chat as well. Migration 0070 (`group_companion_chat_state_migration`) gave existing group chats that state: each member's relationship to a persona is recomputed from the effects stored in that chat alone, starting at the character's baseline (the value the character's chats used to share is not taken over), a member without a Soul in the chat got a copy of the character's, a member whose character still shared Soul growth and whose own Soul in the chat was older than the shared one got the shared one in its place, and a chat that read the memory pool got the pool's memories in the member's perspective space of every branch, under ids derived from chat, branch, member and original. Group chats no longer read the companion's memory pool or write back to it: a speaker gets the group's shared space and its own perspective space in that chat, and a group memory run stores perspective memories only there. The former group and chat settings `companion_personal_memories` and `companion_memory_write_back` and the character's two sharing switches are gone from the model; only migrations 0067 and 0070 still read what older versions stored, straight from the database. `{{companion_private_memories}}` stays a valid placeholder that renders empty. Migration 0073 deleted the shared originals, pool and character-wide Soul, for good.
>
> **State per branch.** A conversation is a tree, and each branch has its own state: the log row of the active branch's newest visible message, or of its nearest ancestor that has one. Selecting or forking a branch needs no restore step; the read simply follows the active branch.

> **Companion chats cannot be duplicated.** The "duplicate chat" feature (`conversation_duplicate` / `ConversationDuplicateRequest.with_messages`) is offered only for **roleplay** chats. For a companion it is refused: `duplicate_conversation` rejects a source registered as a companion chat with `InvalidInput`, and the UI hides the action (`SettingsRoot`). The reason is this very subsystem — a companion's emotional state lives on the per-message effect log (`companion_message_effects`, the single source of truth), and there is no clean way to carry that into a fresh copy: a with-messages copy would have to re-anchor every per-message state, and a without-history copy has no message to anchor to, so it could only start at the soul baseline anyway. Rather than half-copy the emotion, the whole chat-level duplicate is disabled for companions. A second chat with the same companion is instead created by **launching** a new direct conversation with that character — it starts from the companion's baseline with its own memory, Soul and relationship. This is distinct from **character** duplication (`duplicate_character`, the library feature), which copies a character profile and never touches conversation or emotional state.

Three prepared writes let storage commit companion state together with the conversation change it belongs to:

- `PreparedCompanionLaunch` / `CompanionConversationCreator`: the initial state and continuity sequence commit atomically with a new direct conversation. `with_time_awareness` writes an enabled `companion_clock` into the new conversation's settings when the character's `time_awareness` default asks for it; later changes to the character leave existing conversations alone.
- `PreparedCompanionSend` / `CompanionConversationSender`: a state replacement is validated against the same conversation as the user message, and the message, generation turn and attempt, both state scopes, the operation and the outbox commit together. An exact replay does not apply the transition again.
- `PreparedCompanionContinue` / `CompanionConversationContinuer`: the same for continuations.

### Classifier output

`EmotionClassification` (`signals.rs`) is what the emotion classifier read in a message: one list of `EmotionLabelScore`s per text window. Each score carries the classifier's calibrated threshold for its label (Thymos's per-class thresholds from its `labels.json`), and a label fires when `score >= threshold`. Without an installed model nothing fires and a message moves nothing.

## Prompt state

`prompt_state` (`prompt.rs`) decides what the companion prompt says, as typed facts with no model-facing text. From typed state and an explicit clock it produces:

- relationship bands: seven steps each for closeness, trust and affection (neutral floor -0.15 for closeness and trust, -0.25 for affection) and five for tension, each with its raw value for the stance line;
- the feelings that are at least slight, strongest first: up to three as what the companion feels most, the rest as fainter, and the ones its last message lowered as fading;
- the continuity episode;
- all twelve authored Soul categories in `SOUL_PROMPT_ORDER`, with effective durable facts ordered by clamped weight times confidence;
- style notes, and the conflict behaviour and openness settings.

The application renders each fact from the `prompt_app_companion_runtime` catalog document and inserts it through the context assembler.

## Scheduled notes

A `GroupScheduledNote` has the same schedule and is owned by a group. Its `visible_to` lists the member characters that see it and an empty list means every member; a listed character who later leaves the group simply never matches. `active_group_scheduled_notes` applies the schedule and the speaker's visibility, and `GroupScheduledNoteRepository` stores the notes (every listed character must be a current member when a note is written).

A `CompanionScheduledNote` (`scheduled_note.rs`) belongs to a character and activates once, daily, weekly, monthly or yearly. `active_scheduled_notes` filters out disabled, not-yet-available and expired notes at the supplied time; end times and recurrence windows are exclusive. Active notes are ordered by `available_at` then id, each truncated to 1000 characters, and the block is capped at 4000 characters measured on the rendered line (`scheduled_note_lines`); the line format, truncation marker and heading are catalog text passed in. `CompanionScheduledNoteRepository` offers list, upsert and delete; scheduling and frontend commands are elsewhere.

## Message log

A companion always runs dynamic memory: `InteractionMode::memory_policy` turns any stored choice into dynamic, a companion chat ignores a different chat or launch setting, and with the global dynamic memory switch off a direct companion chat starts no turn (the API answers `Unsupported` with the `MemoryGate::Disabled` detail, and the chat screen locks the composer and links to the memory settings).

A direct companion chat keeps one row per message in `companion_message_effects`: the state before the message (`pre_state_json`), what the message changed (`draft_json`: relationship delta, the change of each feeling, ordered signal changes) and the state after it (`calculated_state_json`), plus the `actor` (`user` or `companion`; `member` is another member of a group). Each value is copied from a single `apply_turn` transition; the log never recomputes. Group chats in companion mode use the same log; `MessageEffectOrigin` (`effect.rs`) holds what their rows carry beyond a 1:1 row: the counterpart, what wrote the row, its ordinal, the memory run and the event.

- The user's message is logged at send, the companion's reply at finalize (`prepare_companion_reply` in `lettuce-app`, written in the same transaction as the reply through `CompanionConversationFinalizer::finalize_companion_generation`). A failed generation writes nothing. A cancelled reply that is kept for its partial text is classified and logged like any reply when that text is longer than 50 characters; a shorter one stays without a row and reads the state of the message before it.
- The current state of a chat is the row of its branch tail, found by walking back from the tail to the nearest visible message with a row. A chat without a row is at the baseline of its companion (feelings at rest and the relationship defaults of the authored settings); every new chat starts there, whatever other chats of the companion hold.
- Only the last message of a direct companion chat may be edited or deleted, so undoing a message is reading the row before it. Copying a chat into the same companion copies the rows of the copied messages.
- A text stored without a known effect takes the row of the text it replaces with it: when the classification or the companion write of an edit, a regenerated reply or a chosen variant fails, the text is still saved and the chat stands where it stood before that message (`CompanionEffectForgetter`). An edit that leaves the text as it was keeps the row.
- A regenerated reply is prompted with the state before the old reply.
- In a group a message moves every member that is present, the speaker included: its own message moves its feelings, and a message moves its relationship to the persona it answers or is addressed by. A memory run adds what it learned later (who really heard a message) as rows of the message it happened in, and undoing the run takes them back.
- Copying a group chat to one of its members starts that chat at the member's state at the last copied message (its relationship to the user, not to the other members); a character that was no member starts at its baseline. Copying a direct chat to a group brings the companion's last state along as one `carry` row. The copies share nothing with the original.
- Every logged message has its own effect sheet, the user's message as well as the companion's reply. `CompanionMessageSheet` (`effect.rs`) is its read view: the deltas of that one row. `CompanionTurnEffectSeed` is the delta as stored in a row. The per-turn view `CompanionTurnEffect` and the settlement types (`CompanionTurnEffectOutcome`, `CompanionEffectSourceWindow`, `CompanionMemoryChanges`) remain only to read backups before version 4 and legacy imports.

> **Changing the persona mid-chat starts from the baseline, on purpose.** Log rows are keyed by character, persona and message, and the read path only follows rows of the chat's current persona. After a persona change the chat therefore has no row for the new persona yet: the emotional state starts at the Soul baseline and the relationship at the last one logged for that character and persona. Switching back picks up the old persona's rows again, so that persona's state returns as it was left. This is intended: a persona is a different counterpart, and the companion does not carry feelings from one to the other.

The log holds no memory data. Dynamic memory treats a companion chat like any other chat: it counts visible user and assistant messages against the summary cursor and runs a window once the interval is full. The effect sheet derives its status per message (`memory_progress_for_message`): below the cursor is ready, with the memories whose `source_message_id` is that message; a failed newest attempt of the active branch over the message is failed; otherwise it is processing. In the manual and ask-first run modes a message stays processing until the user starts the run. After three failed cycles in a row a branch starts no further automatic run (`failed_cycles_since_success`); a manual run still works and a success lifts the pause.

> **Cursor offset in chats from before the message log.** The earlier effect-based memory path advanced the summary cursor only by messages that belonged to an effect (two per turn). The greeting, and messages written while dynamic memory was off, were never counted. The cursor is now an index into all visible user and assistant messages, so in such a chat it lags by that number: one for the greeting, more when dynamic memory was switched on late. The next memory window therefore reads those last already-processed messages once more, and their effect sheets show processing until that window finishes. Nothing is skipped, the offset is gone after that window, and new chats are not affected. This is deliberately not migrated: correcting it would mean rewriting stored summary windows per chat and branch.

Backups carry the log rows verbatim from version 4 on, with their origin from version 5 on; versions 2 and 3 are rebuilt into rows from their turn effects, without their memory status.

Sync carries the rows with their message: a synced message (`conversation.message`, version 8) holds the log rows of that message, and applying it replaces exactly those rows, under the ordinary message conflict rules. The companion session (`companion.session`, version 4) no longer carries the log. A change to a row marks the chat for the next sync scan.

Migration 0061 builds the log from the earlier per-turn tables. A chat without stored deltas keeps its live state as one row on its last message, missing cache rows fall back to the Soul baseline, and a chat that cannot be rebuilt fails the whole migration, naming the conversation.

API Soul-writer round commits carry job ownership to the database transaction. A replaced worker cannot publish a draft after another worker claims its job. The API uses the existing Soul admission, execution and dispatch coordinators for job watch streaming.

Scheduled-note storage accepts notes for any character, whatever its interaction mode, and reports a missing character as `CharacterNotFound`. A character that switches between companion and roleplay keeps its notes.

## The emotion engine

This section describes how a companion's feelings and its relationship to the user move. The rules live in `src/feelings.rs`, the turn that applies them in `src/state.rs` (`apply_turn`), and what the prompt says about them in `src/prompt.rs`.

### Principles

- **One classifier, no extra model call.** Every message is read once by the emotion classifier (Thymos, 28 GoEmotions labels). Nothing else is asked of a model.
- **Only that a label fires counts.** A label fires when its score reaches the classifier's own threshold for that label. How far above the threshold it scores changes nothing.
- **Feelings belong to the companion.** They move only through the companion's own messages, in a 1:1 chat and in a group alike. A user message never changes them.
- **The relationship moves through both sides.** The companion's messages and the user's messages both move it, each through the feelings that drive that message.
- **Messages, not time.** Everything advances per message. A break in the chat changes nothing.

### From text to fired labels

The classifier scores a message in text windows; each window yields one score per label (`EmotionClassification`). `fired_labels` collects every label that reaches its threshold in at least one window.

`anger` is the one exception: it misfires on single phrases inside long messages. In a message of one or two windows one firing window is enough; in a longer message it needs two.

### The six feelings

A companion has six feelings, called buckets (`FeelingBucket`): **joy, warmth, affection, sadness, anger, fear**. Each has a fill level from 0 to 100 (`FeelingLevels`) and rests at 0.

Each fired label moves the buckets by a number of steps between -3 and 3 (`label_steps`). The steps of all labels a message fires add up (`message_steps`).

| Label | joy | warmth | affection | sadness | anger | fear |
|---|---|---|---|---|---|---|
| joy | 3 | 1 | 1 | -2 | -3 | -2 |
| excitement | 2 | 1 | 0 | -2 | -2 | -1 |
| pride | 2 | 0 | 0 | -2 | -1 | -3 |
| amusement | 1 | 1 | 0 | -1 | -1 | -1 |
| optimism | 1 | 1 | 1 | -1 | -1 | -1 |
| relief | 0 | 0 | 0 | -2 | -1 | -3 |
| realization | 0 | 0 | 0 | -1 | -1 | -1 |
| gratitude | 1 | 2 | 0.5 | 0 | 0 | 0 |
| caring | 1 | 2 | 0.5 | -1 | -1 | -1 |
| admiration | 0 | 1 | 1 | 0 | 0 | 0 |
| love | 0 | 1 | 2 | 0 | 0 | -1 |
| desire | 0 | 1 | 1 | 0 | 0 | -2 |
| sadness | -3 | -2 | -1 | 3 | 1 | 1 |
| grief | -2 | -1 | 0 | 2 | 1 | 0 |
| disappointment | -2 | -2 | -1 | 1 | 1 | 1 |
| remorse | 0 | 0 | 0 | 1 | 0 | 2 |
| anger | -3 | -2 | -1 | 1 | 3 | -1 |
| disgust | -2 | -1 | -1 | 0 | 1 | 1 |
| fear | -2 | -1 | -1 | 1 | 1 | 3 |
| nervousness, embarrassment | 0 | 0 | 0 | 0 | 0 | 2 |
| confusion | 0 | 0 | 0 | 1 | 0 | 1 |

`annoyance`, `disapproval`, `surprise`, `neutral`, `curiosity` and `approval` move nothing: they fire too readily on ordinary text to say anything about a feeling.

### How a companion's message moves its feelings

`advance_feelings` runs once per message of the companion. For each bucket:

- **Fed** (the summed steps are positive): the level rises by `steps × 10 × emotionality`, up to 100. A fed bucket does not fade, so a feeling that keeps being fed builds up.
- **Not fed**: the level first fades by the bucket's half-life. A level of 5 or less drops to 0. Then negative steps take their points off, down to 0.

A bucket that a message lowers and that stood at 10 or more before it is reported as **fading** (`fading_buckets`).

### The four authored settings

A character carries four settings (`RegulationStyle`). The two upper ones change the math, the two lower ones only add a line to the prompt.

| Setting | Values | Effect |
|---|---|---|
| Emotion regulation | `fast`, `medium`, `slow` | Half-life of an unfed feeling: 4, 6 or 10 of the companion's messages. Warmth fades in half that time; it has to be kept up. |
| Emotionality | `even`, `standard`, `spirited` | Multiplier on every step: 0.7, 1.0 or 1.2. |
| Conflict behaviour | `stand_ground`, `standard`, `diplomatic` | A prompt line; `standard` says nothing. |
| Openness | `standard`, `vocal` | A prompt line; `standard` says nothing. |

The defaults are `medium`, `standard`, `standard`, `standard`.

### The relationship

The relationship has five axes (`RelationshipState`): **closeness, trust, affection** from -1 to 1, and **tension** and **stability** from 0 to 1. A chat starts at the character's authored start values (`RelationshipDefaults`); stability starts at 0.5.

#### Which feelings drive a message

- **Companion message:** its two fullest buckets after the message, as far as each stands at 30 or more (`companion_drivers`).
- **User message:** the bucket the message raises most. The second one counts only if the message raises it by at least two steps, so the side step of a single label is no driver (`user_message_drivers`). A user message counts with factor 0.7.

#### What a driving feeling does

`relationship_steps`, in steps per axis:

| Driver | closeness | trust | affection | tension | stability |
|---|---|---|---|---|---|
| joy | 1 | 0.5 | 0.1 | 0 | 0.5 |
| warmth | 1 | 1 | 0.7 | -1 | 1 |
| affection | 1 | 1 | 1 | -1 | 1 |
| sadness or fear, warm | 1 | 1 | 0.1 | 0 | 0 |
| sadness, otherwise | -1 | -1 | -1 | 1 | -1 |
| anger | -1 | -1 | -1 | 2 | -1 |
| fear, otherwise | -2 | -1 | -1 | 1 | -1 |

Sadness and fear are **warm** when the companion's other driver is warmth or affection: being sad or afraid with someone close draws closer. In a user message they are always warm, because a user who shows them confides in the companion.

One step is 0.003 on closeness, trust, affection and stability and 0.030 on tension (`relationship_delta_from_drivers`).

#### How the step lands

`advance_relationship` applies the delta:

- **Closeness, trust, affection** (`move_axis`): a negative step weighs more (closeness ×1.3, trust ×1.6, affection ×1.4). Every step shrinks with the room left toward the end of the scale, so the last stretch is slow. A value below its start value recovers a little toward it with every message that does not lower that axis (closeness 0.5 %, trust 0.3 %, affection 0.45 % of the gap), so lasting conflict has no floor and a break does not heal by small talk alone. `apply_bipolar_delta` is the rule of older versions and only replays their stored turns.
- **Tension**: a message that does not raise it lets it fade by 0.005 toward its start value, never below. Then the delta is added.
- **Stability**: the delta is added.

#### Scales

The engine computes in decimals. The interface shows the same values in points, multiplied by 1000: closeness, trust and affection from -1000 to 1000, tension and stability from 0 to 1000. One warm message of the companion is about 3 points. The prompt shows the value divided by ten and rounded.

### What the prompt says

`prompt_state` turns the state into typed facts; the application renders them from the `prompt_app_companion_runtime` catalog document.

- A feeling is named from a level of 10: **slight** from 10, **clear** from 30, **strong** from 60 (`FeelingStrength`).
- The three strongest feelings are named as what the companion feels most right now, the others that are at least slight as also present, more faintly.
- A feeling the companion's last message lowered is named as fading, without a strength. While it is still at least clear it also keeps its place and strength among the feelings above; a slight one is named as fading only.
- Conflict behaviour and openness each add a line unless they are `standard`.
- The relationship is given as bands (seven for closeness, trust and affection, five for tension) with the raw value.

### What a message leaves behind

Each message writes one row to the message log: the state before it, what it changed and the state after it. `active_signals` holds the labels the last message fired that move a bucket; the interface shows them as what was read in that message.

### Pausing

Every chat has a switch "Pause relationship and emotions" in its settings (`CurrentConversationSettings::companion_pause`, off by default). It is meant for moments when things are not what they seem, such as a staged argument.

While it is on, a message is not classified and changes neither the feelings nor the relationship; nothing fades either. The message still gets its log row, with the same state before and after. The prompt keeps showing the state as it stood. Switching the pause off calculates nothing afterwards: the messages written meanwhile stay without effect. In a group the row's input carries the pause (`GroupLogInput::paused`), so calculating the log again leaves such a message without effect as well.

The switch is stored with the chat's settings and travels with a copy, a backup and sync.

### Groups

In a group chat the same rules apply to each member's feelings (through its own messages) and to its relationship to the user's persona.

Two parts of the group subsystem are parked and compile out (`#[cfg(any())]`): the relationship calculation between members and the social events (`record_social_event` and its catalog). Stored member-to-member values stay untouched and are neither read into the prompt nor changed. Who heard what (`group_audience.rs`, the audience rows and the perspective memories) is unaffected and stays in use.

### Data from older versions

Older versions kept ten emotions with felt, expressed and blocked values, ten baseline-affect sliders and nine regulation sliders.

- **Feelings start at rest.** What older versions stored of their ten emotions is read and dropped (`EmotionalStateRecord`); every bucket starts at 0. The relationship is kept as it was.
- **Baseline affect is dropped.** Feelings rest at 0 for every character.
- **Four regulation sliders become the four settings** (`RegulationStyle::from_sliders`), on the slider's scale of 0 to 100:

  | Old slider | Translation |
  |---|---|
  | `recovery_speed` | up to 33 `slow`, from 67 `fast`, otherwise `medium` |
  | `volatility` | up to 15 `even`, above 45 `spirited`, otherwise `standard` |
  | `conflict_avoidance` | up to 33 `stand_ground`, from 67 `diplomatic`, otherwise `standard` |
  | `emotional_transparency` | from 67 `vocal`, otherwise `standard` |

  The other five sliders (`suppression`, `reassurance_seeking`, `protest_behavior`, `attachment_activation`, `pride`) have no successor and are dropped.
- **Exports stay readable by older versions.** A character export still carries slider values, derived from the four settings (`RegulationStyle::to_sliders`), and a default baseline affect.
- **Turns stored by older versions** are replayed for their relationship only (`replay_stored_turn`), with the time-based decay those versions used.
