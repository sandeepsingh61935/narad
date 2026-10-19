# PRD: Streaming Dictation Reliability, Acoustic Clausal Boundary Safeguards, & Insertion Integrity

- **Status**: Ready for Implementation
- **Triage Label**: `ready-for-agent`
- **Area**: Audio Pipeline, Acoustic Prosody, Streaming Dictation, Desktop Inserter, History Store

---

## Problem Statement

When dictating spoken text into focused desktop applications, users encounter severe accuracy drops, broken punctuation, corrupted word segments, and clipboard data loss:

1. **Unwanted Question Marks in Declarative Speech**:
   Natural pauses, breathing, or pitch rises during normal dictation cause the acoustic engine to inject question marks (`?`) into the middle of statements and clauses (e.g., *"views that it? Has lived"*), even when no question was asked or implied.

2. **Mid-Word and Mid-Clause Syllable Truncation**:
   When continuous dictation reaches length thresholds (such as 20 words), the engine prematurely commits incomplete text and resets the streaming recognizer right in the middle of active speech or single words (e.g., splitting *"destroyed"* into *"dest?"* and *"Royed"*). This resets the acoustic and language model context, causing subsequent continuous speech to degrade into phonetic gibberish.

3. **High-Accuracy Offline Model Bypassed**:
   Although users select and configure high-accuracy offline speech models (such as Parakeet-CTC 110M or Whisper), any session that triggers clausal streaming commits bypasses the offline model entirely. The system silently substitutes the lower-parameter streaming Zipformer model's raw partials, while deceptively tagging the history record with the offline model's name.

4. **Missing Inter-Clause Spacing in Text Areas**:
   When multiple clauses are committed into an active editor or input field during dictation, the chunks are pasted flush against one another without separating whitespace (e.g., producing *"it?Has"* instead of *"it? Has"*), forcing the user to manually edit the inserted text.

5. **Asynchronous Wayland Clipboard Race Conditions**:
   When inserting text via synthetic desktop paste chords, the daemon restores the user's prior clipboard after an arbitrary short delay (250 ms). In modern Wayland compositors and GTK/Qt applications, asynchronous clipboard requests often complete after the restore has already occurred, causing the application to paste stale clipboard data (such as previously copied code or placeholder text like `#123456`) instead of the transcribed speech.

---

## Solution

A robust, multi-layer stabilization of the streaming dictation, prosody, and insertion pipelines:

1. **Syntactically Grounded Prosodic Punctuation**:
   Acoustic pitch rise alone will no longer trigger terminal question marks. Prosodic question marks require both a verified inter-utterance pause duration ($\ge 500\text{ ms}$) and an interrogative lexical trigger (e.g., *who, what, when, where, why, how, is, are, can, could, would, should, do, does, did*). Non-interrogative pitch inflections default to continuation pauses (commas or clean continuations).

2. **Continuous Streaming Context Preservation**:
   The streaming speech recognizer's internal state must never be reset during active speech. Syntactic pre-edit ceilings may split and commit display text only at verified sentence boundaries where a subsequent sentence has already started or where an extended silence pause has occurred. Length-triggered pre-edit commits prune the display buffer without clearing the underlying acoustic decoder cache.

3. **Decoupled Pre-Edit Visualization & Final Offline Transcription**:
   During active dictation, streaming recognition is used solely to render dynamic, transient pre-edit feedback (underlined at the cursor via IBus or in the HUD). Permanent document insertion and history recording are deferred to the conclusion of the utterance, where the complete buffered audio is transcribed by the configured high-accuracy offline engine (Parakeet / Whisper).

4. **Guaranteed Inter-Clause Whitespace Consistency**:
   Whenever clausal commits occur in continuous dictation, Narad guarantees proper whitespace formatting between adjacent chunks so that text inserted at the cursor matches the unified history entry.

5. **Safe, Race-Free Desktop Text Insertion**:
   Paste operations over the RemoteDesktop portal and Wayland clipboard implement cooperative data-offer lifecycle management or a generous safety buffer, preventing the prior clipboard state from being restored before the focused application has finished reading the speech payload.

---

## User Stories

1. As a desktop voice dictation user, I want to dictate long paragraphs without random question marks appearing mid-sentence, so that I do not have to stop and manually fix punctuation.
2. As a desktop voice dictation user, I want natural vocal pitch variations and pauses to be treated as continuation pauses rather than interrogative questions, so that declarative statements remain declarative.
3. As a desktop voice dictation user, I want question marks to appear only when I ask an actual question (e.g., starting with an interrogative word) or when I explicitly speak the phrase *"question mark"*, so that formatting matches my intent.
4. As a desktop voice dictation user, I want the speech recognizer to maintain continuous acoustic and language model context across clauses, so that words at clause transitions are transcribed accurately.
5. As a desktop voice dictation user, I want the system never to reset the speech decoder in the middle of a spoken word, so that words like *"destroyed"* are not split into broken fragments like *"dest? Royed"*.
6. As a desktop voice dictation user, I want to speak sentences longer than 20 words without the recognizer truncating or breaking my speech flow, so that complex ideas can be dictated smoothly.
7. As a desktop voice dictation user, I want the high-accuracy offline speech model I selected in settings (e.g., Parakeet-CTC 110M or Whisper) to perform the final transcription of my dictation, so that I get top-tier recognition accuracy.
8. As a desktop voice dictation user, I want real-time streaming feedback to display as an underlined pre-edit draft at my cursor while I speak, without committing unverified intermediate syllables permanently into my document.
9. As a desktop voice dictation user, I want the final, polished transcript from the primary speech model to replace the temporary pre-edit draft upon finishing dictation, so that the document receives the highest-quality text.
10. As a desktop voice dictation user, I want consecutive clauses committed to an editor to have proper spacing between them, so that adjacent words and punctuation marks do not collide into unspaced words like *"it?Has"*.
11. As a desktop voice dictation user, I want text inserted into my document to match the exact string saved in the application history, so that there is no confusion about what was recognized.
12. As a desktop voice dictation user, I want my clipboard content to remain intact after dictating, without racing against the application paste operation.
13. As a desktop voice dictation user, I want the focused application to paste the dictated speech reliably on Wayland, rather than pasting old clipboard fragments or placeholders.
14. As a desktop voice dictation user, I want the application history to accurately display the name of the speech recognition model that actually generated the text, so that debugging and auditing are trustworthy.
15. As a desktop voice dictation user, I want continuous dictation mode to split clauses only at true, complete sentence boundaries, so that grammatical coherence is maintained.
16. As a desktop voice dictation user, I want speech recognition to remain responsive even during long multi-sentence passages, so that performance does not degrade over time.
17. As an accessibility-focused user, I want seamless dictation into native GTK4, Qt, and browser text fields without visual pre-edit jitter or clipboard corruption, so that I can rely on voice as my primary input method.
18. As a developer using dictation for code and markdown, I want symbols, words, and identifiers to be inserted cleanly without trailing syllable duplications, so that my code syntax remains valid.

---

## Implementation Decisions

### 1. Syntactic & Lexical Guard on Prosodic Question Marks
- In the prosody processing module, adjust the pause threshold for rising pitch detection from $250\text{ ms}$ to a minimum of $500\text{ ms}$.
- Introduce an interrogative lexical filter. A rising pitch contour will only yield a question mark (`?`) if the clause begins with a recognized interrogative token (*who, what, when, where, why, how, can, could, would, should, is, are, am, do, does, did, will, have, has*), or if an explicit spoken punctuation command was vocalized.
- Non-interrogative clauses with rising or level intonation will map to a continuation comma (`,`) if pause duration warrants, or remain unpunctuated.

### 2. Decoder Continuity and Pre-edit Soft Ceiling Reform
- The syntactic pre-edit ceiling will no longer execute an ASR decoder reset when an uncommitted clause exceeds the word ceiling.
- Splitting at the soft ceiling will strictly require:
  - The presence of subsequent recognized speech in the hypothesis buffer (`!subsequent.is_empty()`), OR
  - A confirmed silence pause $\ge 1500\text{ ms}$.
- Committing a completed sentence will only prune the committed tokens from the active pre-edit text; the underlying streaming recognizer stream will continue running without an internal reset, maintaining acoustic lookahead and context.

### 3. Separation of Transient Pre-Edit from Final Utterance Commitment
- In standard dictation sessions (tap-to-talk or hold-to-talk), the streaming ASR engine will feed live pre-edit events to the input method / HUD interface without issuing permanent `Ctrl+V` paste chords into the target application.
- When the user stops dictation:
  - The transient pre-edit draft is cleared.
  - The buffered 16 kHz audio of the complete utterance is dispatched to the configured offline ASR engine (Parakeet-CTC 110M / Whisper).
  - The final cleaned and punctuated text from the offline engine is inserted via a single atomic insertion event.
- In continuous dictation mode (where long-form auto-commit is required):
  - Clausal commits must correctly format leading and trailing whitespace.
  - The history store must record the actual streaming model identifier that generated the text.

### 4. Whitespace Invariant on Multi-Chunk Insertion
- The clausal commit handler will inspect previous commits in the current session. If the prior commit did not terminate with whitespace or a newline, and the incoming chunk does not begin with whitespace, a single leading space will be prepended prior to insertion.
- Both the inserted text and the history aggregation buffer will share the exact same normalized spacing.

### 5. Wayland / RemoteDesktop Paste Synchronization
- Extend the safety window between the synthetic `Ctrl+V` key chord and the clipboard restoration call to prevent race conditions with GTK4 and Wayland compositors.
- Ensure that if a clipboard snapshot was taken prior to insertion, restoration will only occur after the target application has had sufficient time to consume the Wayland data offer.

---

## Testing Decisions

### What Makes a Good Test
- Tests must assert observable external behavior: given audio or token inputs, verify the exact punctuated string, whitespace formatting, decoder state continuity, and database records.
- Tests must not assert on internal timing loops or private variables.
- Tests must cover failure modes discovered during manual testing: mid-word syllable splitting, declarative sentences misclassified as questions, and multi-chunk whitespace collisions.

### Modules to Test
1. **Prosodic Punctuation & Lexical Guard**:
   - Verify declarative sentences with rising pitch do not receive question marks.
   - Verify interrogative sentences starting with question words correctly receive question marks.
   - Verify pauses $< 500\text{ ms}$ do not emit question marks.
2. **Streaming Pipeline & Soft Ceiling**:
   - Verify streaming recognizer maintains continuity and does not reset decoder when reaching 20 words.
   - Verify speech across the 20-word boundary preserves words without syllable truncation.
   - Verify clausal commits insert clean whitespace between consecutive chunks.
3. **Session Lifecycle & Model Attribution**:
   - Verify standard dictation runs the configured offline engine for final insertion and history logging.
   - Verify continuous mode records the true model ID in the history database.
4. **Clipboard Inserter Safety**:
   - Verify paste chord sequence maintains clipboard contents without restoring prior clipboard prematurely.

### Prior Art
- Existing unit tests in `crates/naradd/src/asr.rs` testing `format_streaming_punctuation_with_prosody`.
- Pipeline integration tests in `crates/naradd/src/pipeline.rs` testing clausal commits and session lifecycle.
- Inserter unit tests in `crates/naradd/src/insert.rs` testing test-logged insertions and primary selection handling.

---

## Out of Scope

- Introducing new third-party cloud transcription providers (all processing remains 100% local and offline).
- Rewriting the deep neural network weights of the Sherpa-ONNX Zipformer model.
- Replacing the system Wayland compositor or modifying GNOME Shell RemoteDesktop portal implementations.
- Multi-lingual translation pipeline modifications (reserved for Phase 3).

---

## Further Notes

- The fix preserves backwards compatibility with existing configuration files and database schemas.
- When implemented, existing tests in the suite must continue to pass, and regression tests reproducing the manual failure case (*"Unhappily, law is by no means confined to its own sphere..."*) will be added to ensure permanent verification.
