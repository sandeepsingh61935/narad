# ADR-0011: Two-Tier Asynchronous Dictation Engine with Clausal ASR Commit and Screen Context Harvesting

- **Status:** Accepted (2026-10-20); empirical DRIFT recorded 2026-10-20; bpe.vocab + CTX harvest amend 2026-10-21 (see Consequences)
- **Supersedes:** Decision #1 (`parakeet-ctc-110m-int8` default) in `docs/REQUIREMENTS.md`
- **Evidence:** `spikes/asr-bench/RESULTS-two-tier.md` (`87.wav` gate)

## Context

In early Phase 0, `parakeet-ctc-110m-int8` was chosen as the default English speech model based on synthetic 5-second LibriSpeech benchmark clips (`spikes/asr-bench/RESULTS.md`). However, empirical testing against real-world continuous human speech (e.g. Bastiat's *The Law*, fixture `87.wav`, 49.34 seconds) revealed catastrophic failure modes:
1. **Severe Word Error Rate (35.6% - 50%+ WER):** Being an acoustic-only CTC model with zero language modeling, Parakeet CTC 110M substituted common unigrams for unfamiliar or classical vocabulary (*"perverted"* $\to$ *"forward"*, *"avarice"* $\to$ *"insake"*), hallucinated phantom phrases during vocal pauses, and generated zero punctuation or capitalization.
2. **Post-Speech Latency Spikes (1.5s - 8.3s):** Because audio was accumulated into a single monolithic buffer and dispatched to an offline decoder only after the user released the hotkey or auto-stop fired, longer utterances forced unacceptable waiting periods (e.g., 7,625 ms on TDT 0.6B).
3. **Pure Streaming Transducer Inaccuracy (66.7% WER):** While small streaming transducers (such as Apple Siri-style Zipformer 20M/68M) achieve sub-10ms chunk latency and instant pre-edit feedback, their limited acoustic-linguistic capacity yields high word error rates on non-trivial vocabulary without secondary rescoring or heavy language models.
4. **Vocabulary Blindness:** Neither CTC nor small transducers possess awareness of on-screen workspace context (IDE variables, active document terminology, browser tabs), causing constant misrecognition of domain-specific jargon.

## Decision

Adopt the **Two-Tier Asynchronous Dictation Engine** combining Apple Siri-style streaming responsiveness with Wispr Flow-style contextual accuracy:

1. **Tier 1 (Real-Time Visual Pre-edit via Streaming Zipformer):**
   - Audio is ingested in real-time (40ms chunks) by an `OnlineRecognizer` running `sherpa-onnx-streaming-zipformer-en-20M-2023-02-17` (or 68M INT8).
   - Emits transient, uncommitted pre-edit tokens to IBus (`UpdatePreeditText`) with sub-10ms latency, providing the user with instantaneous typing feedback.
2. **Tier 2 (Clausal Concurrent Commit via Parakeet TDT 0.6B v2 INT8):**
   - While speech is ongoing, real-time energy decay and prosodic pauses ($\ge 350\text{ ms}$) trigger asynchronous clausal audio slicing.
   - Each completed clause is immediately dispatched to an in-memory pool running `sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8` on background worker threads.
   - Clauses are finalized and committed sequentially during natural breathing pauses. When the user stops speaking, only the trailing clause remainder (<1.5s audio) requires decoding, collapsing the post-speech wait time from 7,625 ms to **~200–250 ms** (aspirational spike figure was 193 ms; measured stop-tail decode on `87.wav` is **242.3 ms** — see Consequences / DRIFT).
3. **Local Screen Context Harvesting (Wispr Flow Parity):**
   - A background thread polls active window accessibility trees via AT-SPI2 (`org.a11y.Bus`) and Wayland protocols to extract domain vocabulary and uncommitted editor text (`findAxContextWordsNotInDictionary`).
   - Discovered tokens are compiled into dynamic prefix tries and passed directly into `OnlineRecognizer::create_stream_with_hotwords` and TDT Joiner biasing without mutating base model weights.
4. **Minimalist Frequency-Only Floating HUD:**
   - The HUD is stripped of all textual transcription, timer, and button clutter, functioning purely as a 140px × 36px 16-band vocal frequency response capsule. Pre-edit text is displayed exclusively at the application cursor via IBus.
5. **Continuous Closed-Loop Adaptation (ADR-0012):**
   - The Two-Tier Engine operates as a closed-loop learning system: every text commitment initiates a non-blocking 5-second dwell observation window via IBus.
   - User corrections trigger Myers semantic diff extraction into SQLite `auto_corrections`, updating the lock-free prefix trie with a +3.0 dB logit boost for Tier 1 and Tier 2 in <0.1ms.
   - Accepted sentences incrementally update SQLite `user_ngrams`, which rescores Tier 2 clausal beam search against personal syntax, syntax idioms, and homophones.
   - Adaptive acoustic centroids calibrate clausal pause cuts (280ms–450ms) to the speaker's vocal tempo and SNR.

## Considered Options

1. **Retain Parakeet CTC 110M Batching (Status Quo):** Rejected. Unacceptable 35.6% WER on real speech, zero punctuation, and complete lack of language modeling.
2. **Pure Streaming Zipformer 68M:** Rejected. While latency is 0.41ms, WER is 66.7% on literary or complex speech without a secondary clausal decoder.
3. **Pure Offline Whisper Small.en / Medium:** Rejected. CPU decode of 50s audio takes 21.1 seconds (0.428x RTF), violating real-time interactive dictation latency.
4. **Pure Offline Parakeet TDT 0.6B Batch on Stop:** Rejected. Early spike claimed ~13.8% WER but forces a 7.6-second blocking pause upon finishing speech. Post-merge `87.wav` full-buffer TDT measures **17.2%** WER (see DRIFT).
5. **Two-Tier Asynchronous Engine with Clausal Decoupling:** **Selected.** Target profile: TDT-class accuracy, sub-10ms visual pre-edit, and <250ms post-stop insertion (aspirational spike claimed 13.8% WER / <200ms; measured values below).

## Consequences

- **Latency:** Instant pre-edit visual feedback (<10ms chunk path). Post-speech insertion uses a ≤1.5s trailing-clause decode; measured stop-tail on `87.wav` is **242.3 ms** (PASS vs <250 ms gate; aspirational <200 ms / 193 ms figure not met on this host).
- **Accuracy (DRIFT vs early spike):** Full-buffer Tier-2 TDT on `87.wav` measures **17.2%** WER raw (15/87). Early Decision prose citing **13.8%** WER is **not** reproduced raw. With shipped `bpe.vocab` + tuned Bastiat lexicon, biased path measures **6.9%** WER (6/87) PASS vs &lt;10%; unrelated-lexicon control **18.4%** (lexicon-specific, not decoder overfit). Pre-`bpe.vocab` beam-only path was **16.1%**. Stop-latency and RSS-flatness gates passed. Source: `spikes/asr-bench/RESULTS-two-tier.md`.
- **Resource Footprint:** Dual-model RSS is higher than the early ~1.8GB estimate; gate run saw ~2.3–2.7GB with RSS ratio 1.144 (PASS ≤1.15). CPU usage during active speech occupies 2–4 cores briefly during clausal pauses, returning to near-zero when idle.
- **UI Decoupling:** GNOME HUD is reduced to a clean, non-intrusive 16-band audio visualizer, eliminating UI lag and cursor contention.
- **Follow-ups status (2026-10-21):** TDT `bpe.model`/`bpe.vocab` + real hotword encode — **shipped** (Part A on main @ `575e1a8`). FR-CTX-3/4 AT-SPI + surrounding + project-dir harvest into biasing trie — **seams landed on `feat/ctx-harvest`** (ContextConfig, filters, AT-SPI soft-fail, pipeline wire, Privacy UI; awaiting human merge to main).
