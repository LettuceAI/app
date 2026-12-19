# The emotion engine

This document describes how a companion's feelings and its relationship to the user move. The rules live in `src/feelings.rs`, the turn that applies them in `src/state.rs` (`apply_turn`), and what the prompt says about them in `src/prompt.rs`.

## Principles

- **One classifier, no extra model call.** Every message is read once by the emotion classifier (Thymos, 28 GoEmotions labels). Nothing else is asked of a model.
- **Only that a label fires counts.** A label fires when its score reaches the classifier's own threshold for that label. How far above the threshold it scores changes nothing.
- **Feelings belong to the companion.** They move only through the companion's own messages, in a 1:1 chat and in a group alike. A user message never changes them.
- **The relationship moves through both sides.** The companion's messages and the user's messages both move it, each through the feelings that drive that message.
- **Messages, not time.** Everything advances per message. A break in the chat changes nothing.

## From text to fired labels

The classifier scores a message in text windows; each window yields one score per label (`EmotionClassification`). `fired_labels` collects every label that reaches its threshold in at least one window.

`anger` is the one exception: it misfires on single phrases inside long messages. In a message of one or two windows one firing window is enough; in a longer message it needs two.

## The six feelings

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

## How a companion's message moves its feelings

`advance_feelings` runs once per message of the companion. For each bucket:

- **Fed** (the summed steps are positive): the level rises by `steps × 10 × emotionality`, up to 100. A fed bucket does not fade, so a feeling that keeps being fed builds up.
- **Not fed**: the level first fades by the bucket's half-life. A level of 5 or less drops to 0. Then negative steps take their points off, down to 0.

A bucket that a message lowers and that stood at 10 or more before it is reported as **fading** (`fading_buckets`).

## The four authored settings

A character carries four settings (`RegulationStyle`). The two upper ones change the math, the two lower ones only add a line to the prompt.

| Setting | Values | Effect |
|---|---|---|
| Emotion regulation | `fast`, `medium`, `slow` | Half-life of an unfed feeling: 4, 6 or 10 of the companion's messages. Warmth fades in half that time; it has to be kept up. |
| Emotionality | `even`, `standard`, `spirited` | Multiplier on every step: 0.7, 1.0 or 1.2. |
| Conflict behaviour | `stand_ground`, `standard`, `diplomatic` | A prompt line; `standard` says nothing. |
| Openness | `standard`, `vocal` | A prompt line; `standard` says nothing. |

The defaults are `medium`, `standard`, `standard`, `standard`.

## The relationship

The relationship has five axes (`RelationshipState`): **closeness, trust, affection** from -1 to 1, and **tension** and **stability** from 0 to 1. A chat starts at the character's authored start values (`RelationshipDefaults`); stability starts at 0.5.

### Which feelings drive a message

- **Companion message:** its two fullest buckets after the message, as far as each stands at 30 or more (`companion_drivers`).
- **User message:** the bucket the message raises most. The second one counts only if the message raises it by at least two steps, so the side step of a single label is no driver (`user_message_drivers`). A user message counts with factor 0.7.

### What a driving feeling does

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

### How the step lands

`advance_relationship` applies the delta:

- **Closeness, trust, affection** (`move_axis`): a negative step weighs more (closeness ×1.3, trust ×1.6, affection ×1.4). Every step shrinks with the room left toward the end of the scale, so the last stretch is slow. A value below its start value recovers a little toward it with every message that does not lower that axis (closeness 0.5 %, trust 0.3 %, affection 0.45 % of the gap), so lasting conflict has no floor and a break does not heal by small talk alone. `apply_bipolar_delta` is the rule of older versions and only replays their stored turns.
- **Tension**: a message that does not raise it lets it fade by 0.005 toward its start value, never below. Then the delta is added.
- **Stability**: the delta is added.

### Scales

The engine computes in decimals. The interface shows the same values in points, multiplied by 1000: closeness, trust and affection from -1000 to 1000, tension and stability from 0 to 1000. One warm message of the companion is about 3 points. The prompt shows the value divided by ten and rounded.

## What the prompt says

`prompt_state` turns the state into typed facts; the application renders them from the `prompt_app_companion_runtime` catalog document.

- A feeling is named from a level of 10: **slight** from 10, **clear** from 30, **strong** from 60 (`FeelingStrength`).
- The three strongest feelings are named as what the companion feels most right now, the others that are at least slight as also present, more faintly.
- A feeling the companion's last message lowered is named as fading, without a strength. While it is still at least clear it also keeps its place and strength among the feelings above; a slight one is named as fading only.
- Conflict behaviour and openness each add a line unless they are `standard`.
- The relationship is given as bands (seven for closeness, trust and affection, five for tension) with the raw value.

## What a message leaves behind

Each message writes one row to the message log: the state before it, what it changed and the state after it. `active_signals` holds the labels the last message fired that move a bucket; the interface shows them as what was read in that message.

## Pausing

Every chat has a switch "Pause relationship and emotions" in its settings (`CurrentConversationSettings::companion_pause`, off by default). It is meant for moments when things are not what they seem, such as a staged argument.

While it is on, a message is not classified and changes neither the feelings nor the relationship; nothing fades either. The message still gets its log row, with the same state before and after. The prompt keeps showing the state as it stood. Switching the pause off calculates nothing afterwards: the messages written meanwhile stay without effect. In a group the row's input carries the pause (`GroupLogInput::paused`), so calculating the log again leaves such a message without effect as well.

The switch is stored with the chat's settings and travels with a copy, a backup and sync.

## Groups

In a group chat the same rules apply to each member's feelings (through its own messages) and to its relationship to the user's persona.

Two parts of the group subsystem are parked and compile out (`#[cfg(any())]`): the relationship calculation between members and the social events (`record_social_event` and its catalog). Stored member-to-member values stay untouched and are neither read into the prompt nor changed. Who heard what (`group_audience.rs`, the audience rows and the perspective memories) is unaffected and stays in use.

## Data from older versions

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
