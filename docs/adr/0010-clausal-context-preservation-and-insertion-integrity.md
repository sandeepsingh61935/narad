# Clausal Context Preservation, Interrogative Prosodic Guard, and Desktop Insertion Integrity

- **Status**: accepted
- **Date**: 2026-10-19
- **Context**: In streaming voice dictation, five interrelated defects caused severe accuracy degradation, broken sentence punctuation, corrupted word segments, and clipboard data loss:
  1. *Spurious Question Marks*: Acoustic rising pitch alone with micro-pauses ($\ge 250\text{ ms}$) erroneously injected question marks into normal declarative statements and clause fragments (e.g. *"views that it? Has lived"*).
  2. *Mid-Word Decoder Truncation*: When pre-edit length reached 20 words, the syntactic ceiling treated tentative trailing prosodic marks as sentence boundaries, committing incomplete words and resetting the streaming recognizer (`stream.reset()`), cutting words like *"destroyed"* into *"dest?"* and *"Royed"*.
  3. *Offline Model Bypass*: Sessions with clausal commits bypassed the configured high-accuracy offline model (Parakeet-CTC 110M / Whisper), writing raw streaming Zipformer partials directly to history while deceptively logging Parakeet as the model.
  4. *Missing Multi-Clause Spacing*: Sequential clausal commits lacked leading whitespace, causing adjacent chunks in the editor to concatenate without spaces (*"it?Has"*).
  5. *Wayland Clipboard Restore Race Condition*: Synthetic `Ctrl+V` insertion restored the user's prior clipboard after an arbitrary 250 ms delay, racing against asynchronous Wayland data offer transfers and causing GTK4/Qt apps to paste stale clipboard text instead of the dictated chunk.
- **Decision**:
  1. **Interrogative Lexical Guard on Prosodic Question Marks**: A rising pitch contour ($\Delta F_0 \ge +30\text{ Hz}$) only maps to a question mark if verified by an interrogative lexical trigger (*who, what, when, where, why, how, is, are, can, could, would, should, do, does, did*), or if the user explicitly spoke *"question mark"*, with a minimum silence floor of $250\text{ ms}$ on the acoustic trigger. Non-interrogative pitch rises fall back to continuation commas or no punctuation.
  2. **Non-Destructive Continuous Pre-Edit**: Pre-edit length management prunes the display buffer without resetting the underlying Sherpa-ONNX streaming decoder stream mid-utterance.
  3. **Decoupled Transient Pre-Edit & Single Offline Insertion**: In standard dictation, streaming recognition updates the transient visual pre-edit only. Permanent document insertion and history recording occur upon session completion using the complete audio decoded by the high-accuracy offline engine (Parakeet/Whisper). Continuous dictation mode retains clausal auto-commits with normalized spacing.
  4. **Multi-Clause Whitespace Invariant**: Clausal commits ensure a single leading space if prior text in the session ended without whitespace.
  5. **Safe Asynchronous Clipboard Restoration**: The post-paste delay before clipboard restoration is extended to $\ge 600\text{ ms}$, ensuring the target application completes reading the Wayland data offer.
- **Consequences**:
  - Eliminates mid-word syllable splits and false declarative question marks.
  - Guarantees high-accuracy offline speech recognition fidelity for standard paragraph dictation.
  - Eliminates asynchronous Wayland clipboard data corruption.
  - Maintains strict consistency between text inserted into focused applications and entries recorded in the history store.
