# Narad — Architecture

Companion to [REQUIREMENTS.md](REQUIREMENTS.md).

## 1. Overview

```
 ┌──────────────────────── GNOME Shell (Wayland) ────────────────────────┐
 │  narad@narad.dev extension  ("desktop bridge")                        │
 │   • floating HUD (anchor + companion pill; always on top, draggable) │
 │   • focused app id, PRIMARY selection, transient Esc grab             │
 │   • partial transcript listener for live companion feedback           │
 └───────────────┬───────────────────────────────────────────────────────┘
                 │ D-Bus (session bus)  dev.narad.Daemon
 ┌───────────────┴───────────────────────────────────────────────────────┐
 │  naradd  (Rust daemon, systemd user service)                          │
 │                                                                       │
 │  Hotkeys ── xdg-desktop-portal GlobalShortcuts                        │
 │  Audio   ── PipeWire capture → resample 16 kHz mono → 50ms chunks     │
 │  Pipeline:                                                            │
 │   ├─ VAD: Silero VAD + incomplete-clause pause grace + silence failsafe │
 │   ├─ ASR: Trait-split TwoTierAsrEngine (Streaming Zipformer / Chunked     │
 │   │       Parakeet & Whisper / Direct Translation; .ort/.onnx/.nnef)     │
 │   ├─ Context: AT-SPI2 screen inspector + IDE symbols + surrounding txt│
 │   ├─ Text: Commands, replacements, deterministic ITN, unified clean     │
 │   └─ Insert:                                                          │
 │       ├─ Primary: Native IBus Engine (live underlined pre-edit)       │
 │       └─ Fallback: Clipboard set + Ctrl+V via libei RemoteDesktop     │
 │  Store   ── SQLite + FTS5, audio spool (Opus), auto-learning dictionary│
 │  Agent   ── Local stdio/Unix Model Context Protocol (MCP) Server      │
 └───────▲──────────────────▲───────────────────────────────▲────────────┘
         │ D-Bus            │ D-Bus                         │ MCP (stdio/socket)
 ┌───────┴────────┐ ┌───────┴────────┐              ┌───────┴────────┐
 │ narad-dashboard│ │  narad (CLI)   │              │ Coding Agents  │
 │ Tauri v2 +     │ │                │              │ (Antigravity,  │
 │ Svelte         │ │                │              │  Claude, etc.) │
 └────────────────┘ └────────────────┘              └────────────────┘
```

Three processes, one contract (D-Bus interface), plus local agentic integration via MCP. The daemon owns all state and inference; the dashboard and CLI are thin clients. The GNOME extension is the only GNOME-specific piece, keeping core dictation and IBus engine logic portable across Wayland and X11 desktops.

## 2. Why these platform choices (GNOME 50 / Wayland)

| Need | Choice | Reason / rejected alternatives |
|---|---|---|
| Global hotkey with **hold** and **tap** | `org.freedesktop.portal.GlobalShortcuts` | Emits `Activated` *and* `Deactivated`, so push-to-talk works. GNOME custom keybindings only fire on press. Supported by xdg-desktop-portal-gnome ≥ 48. |
| Streaming inline text at cursor | Native IBus Input Method Engine (`org.freedesktop.IBus.Engine`) | Words appear underlined directly at the blinking cursor as spoken without simulated key-presses or clipboard clobbering. Supported natively across GTK, Qt, Chromium, and Electron apps. |
| Fallback text insertion (non-IBus / terminals) | Clipboard set + `Ctrl+V` / `Ctrl+Shift+V` via `org.freedesktop.portal.RemoteDesktop` (libei keyboard) | Used when IBus is absent or target app is a raw terminal without pre-edit support. `wtype` unsupported on GNOME. `ydotool` requires root/uinput setup. |
| Always-on-top floating HUD | GNOME Shell extension (`Main.layoutManager.addChrome`) | Wayland clients cannot position themselves or force always-on-top. XWayland hack is fragile. Circular ~28px anchor expanding into an ultra-minimalist ~140px × 36px 16-band vocal frequency response capsule (Libadwaita dark + Adwaita Blue). |
| Focused app, selected text | Same extension (`global.display.focus_window`, `St.Clipboard` PRIMARY) | No portal exposes these. |
| Screen and UI context harvesting | AT-SPI2 Accessibility Bus (`org.a11y.Bus`) | Allows harvesting focused field text and surrounding words locally for vocabulary biasing without screenshots or cloud OCR. |
| Cancel with `Esc` | Extension adds a keybinding only while recording (**decision #4 locked**) | A permanent global `Esc` would break every app. Portal Esc shortcut is a non-GNOME fallback later. |

## 3. Components

### 3.1 `naradd` (daemon)

Rust, single binary, `tokio` runtime with dedicated inference threads.

| Module | Responsibility | Key crates / libs |
|---|---|---|
| `ipc` | D-Bus service `dev.narad.Daemon` (methods, signals, properties) | `zbus` |
| `hotkeys` | Portal session, bind shortcuts, hold/tap state machine | `ashpd` |
| `audio` | PipeWire capture, ring buffer, resample to 16 kHz mono f32, 50ms chunk pump, real-time YIN F0 pitch tracking & energy decay | `pipewire` (or `cpal`), `rubato`, pure Rust |
| `denoise` | Optional RNNoise | `nnnoiseless` |
| `vad` | Silero VAD: real-time speech boundary (`TURN_PAUSE_THRESHOLD_MS = 700`), incomplete-clause pause grace, silence rejection (`VadGate` implementing `VadBackend`) | `sherpa-onnx`, pure Rust |
| `asr` | Backend-agnostic `asr/` tree: `traits.rs` (`OfflineAsrBackend`, `StreamingAsrBackend`, `StreamingSession`, `VadBackend`, `ModelFormat` for `.ort`/`.onnx`/`.nnef`), `sherpa.rs` (`SherpaOfflineBackend`, `SherpaOnlineBackend`, `SherpaVadBackend`), `models.rs` (format-agnostic discovery), `bias.rs`, `prosody.rs`, `agreement.rs`, and `mod.rs` (`TwoTierAsrEngine`) | `sherpa-onnx`, pure Rust |
| `ibus` | Native IBus IME Engine (`org.freedesktop.IBus.Engine`), live underlined pre-edit, cursor anchoring, surrounding-text receiver, dual-buffer keystroke arbiter, word-level rewind on Backspace | `zbus`, pure Rust |
| `hardware`| CPU topology & SIMD profiler (AVX2/AVX-512/AMX), dynamic BYOM model manifest parser, thread tuning | pure Rust |
| `context` | AT-SPI2 accessibility crawler, active window tracker, IDE symbol harvester, dynamic hotword biasing | `zbus`, pure Rust |
| `text` | Spoken commands (comma-tolerant case commands, literal escapes), 3-token syntactic lookaround, homophone collocations, punctuation precedence | pure Rust |
| `itn` | Deterministic offline Inverse Text Normalization (`itn.rs`: numbers, decimals, percentages, currency, times, ordinals) | pure Rust |
| `translate`| MT pack runner / single-pass Whisper cross-lingual translator | `sherpa-onnx`, `ct2rs` |
| `cleanup` | Unified clean pipeline: filler/repair pruner, `standardize_sentence`, `GroundingGuard` with homophone equivalence whitelist (ADR-0006), and `apply_selection_command` | `llama-cpp-2` (llama.cpp, GGUF), pure Rust |
| `insert` | Fallback clipboard save/set/restore, paste keystroke via libei, terminal detection, undo | `ashpd`, `reis` |
| `store` | SQLite schema, FTS5 search, retention jobs, audio spool, auto-learning dictionary | `rusqlite` |
| `models` | Registry of installed packs, zero-downtime hot-swap (`arc_swap`), benchmark | `arc_swap` |
| `mcp` | Local stdio/Unix Model Context Protocol server for coding agents | pure Rust |
| `config` | TOML config, live reload | `serde`, `toml`, `notify` |

Currently `sherpa.rs` implements the `OfflineAsrBackend`, `StreamingAsrBackend`, and `VadBackend` traits over `sherpa-onnx`, behind format-agnostic pack discovery (`ModelFormat`: `.ort`/`.onnx`/`.nnef`). See `docs/adr/` for foundational architectural decision records (ADR-0001 through ADR-0013).

### 3.2 GNOME extension (`extension/`)

GJS, ~350 lines. Draws the floating HUD (idle anchor; active ~140px × 36px 16-band vocal frequency response waveform capsule), forwards clicks, reports focus changes and PRIMARY selection on request, grabs `Esc` during recording, and listens to `Level` D-Bus signals for real-time audio frequency visualization. Pre-edit text is displayed exclusively at the application cursor via IBus.

### 3.3 `narad-dashboard`

Tauri v2 + Svelte (small bundle, fast cold start). Talks to the daemon over D-Bus via a thin Rust command layer. Owns model downloads (the only network code in the system). Views: **History**, **Stats**, **Models**, **Settings**.

### 3.4 `narad` CLI

Rust, `clap`, shares the D-Bus client crate with the dashboard.

### 3.5 Local Agentic Integration (MCP)

Built-in Model Context Protocol server exposing daemon tools (`dictate`, `get_history`, `insert_jargon`, `set_active_model`) to local AI coding agents (Antigravity, Claude, Cursor) over stdio or local Unix domain socket.

## 4. Hot path: hotkey → text

### 4.1 Native Streaming Path (Primary: Two-Tier Asynchronous Engine with IBus Pre-Edit)

```
t0       hotkey Activated (portal)
         ├─ open PipeWire stream, play start cue, signal state=listening
         ├─ harvest AT-SPI2 screen context & active window terminology (async background)
         ├─ swap active ContextBiasingTrie via atomic pointer (ADR-0008, ADR-0011)
         └─ attach IBus input context to active client window
t_stream (every 40ms audio chunk)
         ├─ YIN F0 pitch tracking & energy decay estimation (audio.rs)
         ├─ Tier 1: push chunk to OnlineRecognizer (Streaming Zipformer Transducer)
         ├─ beam search with Joiner Prefix Trie logit boost (asr/bias.rs)
         ├─ eager escape stripping & 3-token syntactic lookaround (text.rs)
         ├─ IBus UpdatePreeditText (sub-10ms underlined preview directly at cursor)
         ├─ emit D-Bus Level / Frequency spectrum (animates 16-band minimal HUD capsule)
         └─ prosodic pause / energy boundary detected (≥350ms, extended on incomplete clause):
             └─ dispatch closed audio slice to Tier 2 worker pool (Parakeet TDT 0.6B)
t_tier2  (concurrent during vocal pauses)
         ├─ background TDT 0.6B transcribes finalized clause with high accuracy (>90%)
         ├─ beam search hypothesis rescored with SQLite Personal N-Gram prior (FR-VOC-4, ADR-0012)
         ├─ apply clausal punctuation & formatting
         └─ commit finalized clause via IBus CommitText (clearing corresponding pre-edit)
t_key    physical keystroke during streaming (ADR-0007)
         ├─ character key: atomically commit pre-edit, passthrough key, keep mic open
         └─ backspace: Word-Level Rewind on active pre-edit without forwarding key
t1       hotkey Deactivated (hold release) | second tap | natural pause commit
         ├─ close stream; Tier 2 decodes remaining audio tail (<1.5s audio, <200ms latency)
         ├─ beam search hypothesis rescored with personal N-Gram prior
         ├─ speech repair pruner & homophone collocation resolver
         ├─ GroundingGuard validation with homophone equivalence whitelist (ADR-0006)
         ├─ IBus CommitText (locks trailing words into document buffer)
         └─ IBus HidePreeditText
t_dwell  (5.0s non-blocking post-commit dwell observation window via IBus, FR-VOC-3, ADR-0012)
         ├─ Case A (Accepted text — zero backspaces or deletions within 5.0s):
         │   ├─ tokenize committed text into unigrams, bigrams, and trigrams
         │   ├─ transactionally increment SQLite `user_ngrams(prefix_token, next_token, count)`
         │   └─ update `voice_profile.json` rolling stats (pitch F0, tempo, SNR, ADR-0012)
         └─ Case B (User correction detected via physical backspace / DeleteSurroundingText within 5.0s):
             ├─ compute semantic diff (Myers diff algorithm) comparing ASR hypothesis with user text
             ├─ filter candidate pair against stopword list (skip trivial functional words)
             ├─ transactionally insert/increment SQLite `auto_corrections(misrecognized_text, corrected_text, count)`
             ├─ if user hits Ctrl+Z (UndoLast) → mark is_deleted=true, count=0 (Wispr Flow undo parity)
             └─ trigger asynchronous background rebuild of `ContextBiasingTrie` (+3.0 dB boost)
t_adapt  (asynchronous background memory update, off hot path)
         ├─ background thread compiles new prefix trie in <1.0ms
         ├─ atomic pointer swap (`arc_swap::ArcSwap<ContextBiasingTrie>`) completes in <0.1ms
         └─ subsequent utterances immediately decode corrected terms with boosted logits
```

### 4.2 Fallback Path (Terminals & Non-IBus Clients)

When the focused application does not support IBus input contexts (e.g. raw VTE terminals or legacy XWayland apps), the pipeline accumulates decoded text in memory and executes:
```
t1  Stop → VAD trim → ASR decode → text rules → save clipboard → set final text → Ctrl+V / Ctrl+Shift+V via libei → restore clipboard → state=idle
```

Latency rules:
- Models are resident in memory; never loaded on the hot path.
- In-memory 50ms chunk streaming avoids disk I/O before commit.
- History writes, audio spooling, and vocabulary self-learning run on dedicated background worker threads.
- Inference threads pinned to physical performance cores.

### 4.3 Closed-Loop Continuous Self-Improvement Architecture (The 4 Pillars in Principle)

The Two-Tier Asynchronous Engine does not function as an open-loop static pipeline. Instead, it embeds a closed-loop self-learning loop that dynamically drives down Word Error Rate (WER) across repeated usage without neural weight tampering:

```mermaid
sequenceDiagram
    autonumber
    actor User as Desktop User
    participant Pipe as PipeWire / Audio
    participant T1 as Tier 1 (Zipformer)
    participant T2 as Tier 2 (Parakeet TDT)
    participant IBus as IBus Engine (Cursor)
    participant Obs as 5s Dwell Observer
    participant DB as SQLite (narad.db)
    participant Trie as ArcSwap Prefix Trie

    User->>Pipe: Speaks utterance
    Trie->>T1: Biasing Trie (+3.0dB auto, +1.5dB screen)
    Pipe->>T1: 40ms audio chunks
    T1->>IBus: Sub-10ms underlined pre-edit at cursor
    Note over T1,IBus: Real-time visual typing feedback
    Pipe->>T2: Vocal pause (≥350ms) triggers clause slice
    DB->>T2: Personal N-Gram Prior (P_user_ngram)
    T2->>T2: Clausal beam search decode + N-gram rescore
    T2->>IBus: CommitText (locks finalized clause)
    IBus->>Obs: Start 5.0s non-blocking dwell timer

    alt User edits or backspaces within 5 seconds
        User->>IBus: Backspace & re-types word
        IBus->>Obs: DeleteSurroundingText / Keystroke delta
        Obs->>Obs: Myers semantic diff (hypothesis vs. correction)
        Obs->>DB: INSERT INTO auto_corrections
        DB->>Trie: Recompile Prefix Trie (<1ms)
        Trie->>Trie: arc_swap::swap (active in <0.1ms)
        Note over Trie,T1: Mistake corrected for all future utterances
    else User continues typing or remains idle (Utterance accepted)
        Obs->>DB: Tokenize & increment user_ngrams
        Obs->>DB: Update voice_profile.json (F0, tempo, SNR)
        Note over DB,T2: Personal syntax & cadence reinforced
    end
```

#### Pillar 1: Passive Diff-Match Observation (`crates/naradd/src/ibus.rs`)
- Monitors IBus surrounding text for 5.0 seconds after text commitment.
- Uses the Myers diff algorithm to extract error-correction pairs `(observed_source, phrase)` without popups or manual dictionary forms.
- Reversible: pressing `Ctrl+Z` (`UndoLast`) invalidates the candidate (`is_deleted = true`, `count = 0`), preventing dictionary corruption from arbitrary text edits.

#### Pillar 2: Lock-Free Dynamic Joiner Biasing (`crates/naradd/src/asr/bias.rs`)
- Words in `auto_corrections`, `dictionary`, and screen context are compiled into an in-memory prefix trie.
- At runtime, hotwords are fed directly to `OnlineRecognizer::create_stream_with_hotwords` (Tier 1) and TDT Joiner biasing (Tier 2).
- Additive logit boost (+3.0 dB for learned corrections) guarantees deterministic recall on subsequent attempts.

#### Pillar 3: Personalized Local N-Gram Prior (`crates/narad-core/src/store/`)
- Accepted utterances train an on-device statistical n-gram model in SQLite (`user_ngrams`).
- Tier 2 clausal beam search interpolates acoustic logits with personal n-gram priors:
  $$\log P_{\text{final}}(w_i \mid w_{i-1}) = \log P_{\text{neural}}(w_i \mid w_{i-1}) + \lambda \log P_{\text{user\_ngram}}(w_i \mid w_{i-1})$$
- Resolves homophones and adapts to individual writing style over 2–4 weeks.

#### Pillar 4: Adaptive Voice Profile (`crates/naradd/src/audio.rs`)
- Continuously calibrates rolling vocal statistics ($\mu_{F_0}$, $\sigma_{F_0}$, tempo, SNR) in `voice_profile.json`.
- Dynamically scales clausal pause thresholds between 280ms and 450ms, eliminating mid-phrase cuts and adapting to fast or deliberate speakers.

## 5. Data

Locations (XDG):

| Path | Content |
|---|---|
| `~/.config/narad/config.toml` | Settings, hotkeys, per-app profiles |
| `~/.local/share/narad/narad.db` | History, dictionary, stats |
| `~/.local/share/narad/audio/` | Retained audio (`<entry-id>.opus`) |
| `~/.local/share/narad/models/<type>/<id>/` | Model packs + `manifest.toml` |
| `$XDG_RUNTIME_DIR/narad/spool/` | In-flight audio for crash recovery |

Core tables (sketch):

```sql
entries(id, created_at, duration_ms, mode, src_lang, dst_lang,
        asr_model, mt_model, llm_model, app_id,
        raw_text, final_text, insert_status, cleanup_flagged,
        audio_path, pinned)
entries_fts(raw_text, final_text)        -- FTS5, external content
tags(id, name);  entry_tags(entry_id, tag_id)
dictionary(id, kind /* vocab|replace|snippet */, spoken, written)
auto_corrections(id, misrecognized_text, corrected_text, count, last_used, is_deleted)
user_ngrams(prefix_token, next_token, count)
```

Model pack manifest (default English ASR — REQUIREMENTS §8 Decision #1 / ADR-0011):

```toml
id = "two-tier-default-en"
type = "asr-two-tier"   # asr-two-tier | asr | mt | llm | kws
runtime = "sherpa-onnx"
languages = ["en"]
size_mb = 712           # Tier 1 Zipformer (68 MB) + Tier 2 Parakeet TDT 0.6B (644 MB)

[tier1_streaming]
type = "online-transducer"
encoder = "streaming-zipformer-en-20M/encoder-epoch-99-avg-1.int8.onnx"
decoder = "streaming-zipformer-en-20M/decoder-epoch-99-avg-1.onnx"
joiner = "streaming-zipformer-en-20M/joiner-epoch-99-avg-1.int8.onnx"
tokens = "streaming-zipformer-en-20M/tokens.txt"

[tier2_clausal]
type = "offline-nemo-tdt"
model = "parakeet-tdt-0.6b-v2/model.int8.onnx"
tokens = "parakeet-tdt-0.6b-v2/tokens.txt"
```

## 6. D-Bus interface (sketch)

```
dev.narad.Daemon
  Methods:  Start() · Stop() · Cancel() · Toggle()
            PasteLast() · UndoLast() · SelectionCommand()
            Transcribe(path s, dst_lang s) → (id x)
            History(query s, offset u, limit u, from_day s, to_day s, app_id s, src_lang s) → a(...)
            ReinsertEntry(id x) · DeleteEntries(ids ax)
            ListModels() · SetActiveModel(type s, id s) · Benchmark()
  Signals:  StateChanged(state s)           # idle|listening|processing|error|copied
            Level(rms d)                    # ~30 Hz while listening
            EntryAdded(id x)
  Properties: Paused b · HudVisible b
```

## 7. Repository layout (planned)

```
narad/
  Cargo.toml              # workspace
  crates/
    naradd/               # daemon
    narad-core/           # pipeline, text rules, store (platform-agnostic)
    narad-dbus/           # shared D-Bus client/types
    narad-cli/
  dashboard/              # Tauri v2 + Svelte
  extension/              # GNOME Shell extension
  packaging/              # systemd unit, RPM spec
  docs/
```

`narad-core` has no Linux/GNOME dependencies so it can be reused on other platforms; platform specifics live in `naradd` behind traits (`HotkeySource`, `Inserter`, `DesktopBridge`).

## 8. Architectural Decision Records (ADRs)

Detailed records live in individual documents under [`docs/adr/`](./adr/):

- **[ADR-0001: Native IBus Pre-Edit Engine vs. Simulated Keystroke/Clipboard Paste](./adr/0001-native-ibus-preedit-engine.md)**: Emits uncommitted tokens via `UpdatePreeditText` at the cursor, locking text with `CommitText`; falls back to `libei` on non-IBus targets.
- **[ADR-0002: Polymorphic Universal BYOM ASR Dispatcher & Hardware Profiler](./adr/0002-polymorphic-byom-asr-dispatcher.md)**: Online streaming (Zipformer), chunked pseudo-streaming (Whisper/Moonshine), and multilingual direct translation behind pluggable ASR/VAD traits (`asr/traits.rs`: `OfflineAsrBackend`, `StreamingAsrBackend`, `VadBackend`; implemented in `asr/sherpa.rs` with format-agnostic pack discovery in `asr/models.rs`).
- **[ADR-0003: Transactional Zero-Downtime Hot-Swapping via `ArcSwap`](./adr/0003-transactional-zero-downtime-hot-swapping.md)**: Background weight loading and atomic pointer swap without dropping hotkeys, audio frames, or client D-Bus connections.
- **[ADR-0004: Local Desktop Accessibility (AT-SPI2) & Surrounding-Text Context Harvesting](./adr/0004-local-desktop-context-harvesting.md)**: 100% on-device AT-SPI2 D-Bus label extraction and IBus surrounding text loaded into `OnlineRecognizer::create_stream_with_hotwords`.
- **[ADR-0005: Local Model Context Protocol (MCP) Server](./adr/0005-local-model-context-protocol-server.md)**: Native stdio and Unix domain socket MCP server inside `naradd` for AI coding agents.
- **[ADR-0006: Deterministic Acoustic-Prosodic Heuristics over Generative SLMs](./adr/0006-deterministic-prosodic-pipeline-over-slm.md)**: Three-tier deterministic pipeline (YIN F0 pitch tracking, IBus keystroke arbitration, syntactic lookaround) rejecting high-latency generative SLMs.
- **[ADR-0007: Dual-Buffer IME Keystroke Arbitration with Word-Level Backspace Rewind](./adr/0007-dual-buffer-ime-keystroke-arbitration.md)**: Typing printable keys commits active pre-edit and passes through without stopping dictation; physical Backspace pops trailing spoken word.
- **[ADR-0008: Lock-Free Dynamic Hotword Biasing via Atomic Trie Swapping](./adr/0008-lock-free-dynamic-hotword-biasing.md)**: Active application hotwords and contacts compiled into dynamic prefix tries and passed to recognizer streams without mutating model weights.
- **[ADR-0009: Spoken Punctuation Precedence and Syntactic Pre-edit Soft Ceiling](./adr/0009-punctuation-precedence-and-preedit-ceiling.md)**: Spoken commands atomically supersede prosodic marks; pre-edit soft ceiling triggers clause commit on sentence boundaries when exceeding 20 words without resetting the streaming decoder.
- **[ADR-0010: Clausal Context Preservation, Interrogative Prosodic Guard, and Desktop Insertion Integrity](./adr/0010-clausal-context-preservation-and-insertion-integrity.md)**: Interrogative lexical guard on prosodic question marks, transient pre-edit vs. single offline ASR insertion, multi-clause spacing normalization, and $\ge 600\text{ms}$ Wayland clipboard restore window.
- **[ADR-0011: Two-Tier Asynchronous Dictation Engine with Clausal ASR Commit and Screen Context Harvesting](./adr/0011-two-tier-asynchronous-dictation-engine.md)**: Real-time sub-10ms streaming cursor pre-edit via Zipformer (Tier 1) coupled with concurrent clausal commit via Parakeet TDT 0.6B (Tier 2) and AT-SPI2 screen context harvesting. DRIFT vs early spike: measured ~17.2% raw / 6.9% biased WER on `87.wav` with shipped `bpe.vocab`; stop-tail &lt;250 ms (not the aspirational 13.8% / &lt;200 ms).
- **[ADR-0012: Continuous Self-Improvement Engine via Passive Diff-Match Observation, Dynamic Joiner Biasing, and Local N-Gram Adaptation](./adr/0012-continuous-self-improvement-engine.md)**: Closed-loop continuous learning on-device utilizing 5s post-insertion dwell monitoring in IBus, SQLite auto-correction memory, dynamic prefix trie logit boosts (+2.5dB), and personal n-gram rescoring to progressively reduce WER over time without retraining base neural weights.
- **ADR-0013: Real-Time Streaming Delivery (`IBus` Bridge + Persistent `libei`) & `TranscriptExtension` Seam (2026-12-15)**: Connects `naradd` directly to `ibus-daemon` (`RegisterComponent`, `org.freedesktop.IBus.Factory` / `Engine`) for underlined live pre-edit and atomic commits on IME targets, falls back to persistent `libei` `LocalAgreement-2` typing on non-IME/terminal targets, dynamically pairs lightweight Zipformer previews when offline ASR models are selected under `delivery_mode = "streaming_live"`, and tracks cursor spans in `SessionCommitLedger` so post-stop `TranscriptExtension` rewrites can replace streamed spans safely on Stop (with focus-change reset and raw-speech failure fallback).

### ADR-006: Libadwaita Dark Visual System, CSD Window Posture & Offline Typography
- **Status:** Accepted (2026-10-18)
- **Context:** The legacy UI prototype used "Quiet Precision" with a saffron accent (`#E08A1E`), Inter / JetBrains Mono web fonts, and dual light/dark themes. GNOME ecosystem users expect a cohesive Libadwaita dark experience, offline typography, and a Raycast-style floating companion pill HUD that integrates naturally with GNOME Shell 50 on Wayland.
- **Decision:** Complete cutover to the Libadwaita dark visual system:
  1. **Tokens:** Warm charcoal neutrals (`--bg: oklch(21% 0.01 72)`, `--surface: oklch(24.5% 0.01 72)`, `--raised: oklch(28.8% 0.01 72)`, `--border: oklch(36% 0.01 72)`) with 1px planar rules and no decorative glow or glass.
  2. **Accent:** Single Adwaita Blue accent (`oklch(70% 0.125 250)` / sRGB `#3584e4`) replacing legacy saffron; used sparingly for active states, primary actions, and listening indicators.
  3. **Typography:** Bundled offline IBM Plex Sans (display/body) and IBM Plex Mono (provenance stamps, timestamps, model IDs, counts, keycaps).
  4. **Window Posture:** Tauri v2 Client-Side Decorations (CSD) with integrated 46px headerbar, custom window controls (minimize/maximize/close), drag region, and offline provenance badge, replacing native OS titlebars.
  5. **Shell Compatibility:** GNOME Shell St uses exact sRGB hex mappings (`#3584e4`, `#1b1813`, `#23201b`, `#403c37`, `#efebe1`) due to St engine parser constraints.
- **Consequences:** 100% offline consistency across distros, zero network dependencies for font assets, seamless GNOME 50 desktop integration, and removal of dual-theme maintenance overhead.

---

## 9. Single Source of Truth (SSoT) Architecture & Documentation Governance

To guarantee that documentation remains synchronized with implementation and prevent architectural drift, contradictory claims, or multiple sources of truth across coding sessions, the project enforces a strict governance protocol:

```
Authority Ladder:
1. Human Turn Instruction (highest precedence)
2. Normative Intent: docs/REQUIREMENTS.md (FR/NFR), docs/ARCHITECTURE.md (ADR), docs/ROADMAP.md (Phase), PRODUCT.md
3. Ground Truth: Code + Unit/Integration Tests + Git History
4. Structural Map: Graphify Extracted Edges (source-verified)
5. Descriptive Prose: Design tours, old plans, READMEs (Hint only)
```

### Anti-Drift Protocol (`DRIFT: <doc> vs <file:line>`)
1. **Code Wins:** When narrative prose contradicts running code and tests, code is the factual authority.
2. **Explicit Drift Reporting:** Agents discovering discrepancies between code and documentation must emit:
   `DRIFT: <doc-path> vs <file:line>`
3. **Synchronous Normative Updates:** When an implementation slice adds, expands, or modifies a behavioral seam, the corresponding normative documents (`docs/REQUIREMENTS.md`, `docs/ARCHITECTURE.md`, `docs/ROADMAP.md`) must be updated within the **same commit slice**.
4. **Single Source Rule:** Requirements must never be duplicated with conflicting wording across different documents. `REQUIREMENTS.md` owns functional requirements (FR) and non-functional requirements (NFR); `ARCHITECTURE.md` owns architectural decisions (ADR) and component contracts; `ROADMAP.md` owns phase boundaries.

---

## 10. Production-Grade Realistic Testing Architecture

> [!IMPORTANT]
> Synthetic sine waves (`tone440`) and zero-byte audio buffers only verify internal plumbing. Surpassing Wispr Flow requires a rigorous test suite reflecting real human speech acoustics, ambient noise, multi-language speech, headless desktop widgets, and concurrency chaos.

```mermaid
flowchart TD
    subgraph TEST_HARNESS ["Production-Grade Realistic Test Architecture"]
        T1["1. Real Human Acoustic Suite"] --> T1_1["LibriSpeech Multi-Speaker & Accents"]
        T1 --> T1_2["Background Noise: Keystrokes, Coffee Shop 5-15dB SNR"]
        T1 --> T1_3["Cadence Variations: >180wpm, Whispering, Fillers"]
        
        T2["2. Real Multilingual & Translation Suite"] --> T2_1["Natural Spanish, Hindi, German, Japanese Audio"]
        T2 --> T2_2["LID Language Auto-Detection in <1.5s"]
        T2 --> T2_3["BLEU Semantic Verification of Lang A -> Lang B Text"]
        
        T3["3. Headless Wayland Desktop Harness"] --> T3_1["Virtual Weston Wayland Compositor + IBus Daemon"]
        T3 --> T3_2["Real Widgets: GTK4, Qt6, Chromium, VS Code, VTE Terminal"]
        T3 --> T3_3["Pre-edit Underline Tracking & Surrounding Text"]
        
        T4["4. Concurrency & Chaos Injection"] --> T4_1["Physical Keystroke Collision During Pre-edit"]
        T4 --> T4_2["Hotkey Bouncing: 50 Toggles in 5s"]
        T4 --> T4_3["PipeWire Audio Jitter & Stream Death Recovery"]
        
        T5["5. Hardware & Long-Form Endurance"] --> T5_1["30-Min Continuous Scribe: Flat RSS Cap <150MB"]
        T5 --> T5_2["CPU Throttling: 80% Background Load via stress-ng"]
        T5 --> T5_3["100 Continuous Model Hot-Swaps: Zero Leak Audit"]
    end
```

### 10.1 Real Human Acoustic Corpus & Realistic Noise Injection
- **Curated Multi-Speaker Corpora:** Automated test runs consume acoustic fixtures from LibriSpeech (clean and other splits) and Common Voice, spanning diverse accents (General American, British, Indian, accented European, Asian English).
- **Acoustic Noise Mixing:** Test fixtures programmatically mix human speech with real recorded background soundscapes (office chatter, mechanical keyboard clatter, coffee shop noise) at calibrated Signal-to-Noise Ratios (5 dB, 10 dB, 15 dB SNR).
- **Cadence & Prosody Stress:** Tests validate recognition against rapid speech (>180 wpm), whispered utterances, trailing murmurs, and natural hesitation fillers (*"um... uh... let me check"*).
- **Regression Gates:** Enforces Word Error Rate (WER) regression ceilings and strict Real-Time Factor (RTF $\le 0.05\times$) on CPU.

### 10.2 Real Multilingual & Cross-Language Translation Verification
- **Natural Spoken Corpora:** Audio fixtures in Spanish (`es`), Hindi (`hi`), German (`de`), French (`fr`), and Japanese (`ja`).
- **Language Identification (LID) Precision:** Spoken language must be detected with $\ge 98\%$ accuracy within the initial 1.5 seconds of audio streaming.
- **Translation Fidelity Gate:** Translated text (e.g. spoken Spanish $\rightarrow$ written English) is scored against gold reference translations using BLEU and semantic sentence embeddings.

### 10.3 Live Headless Wayland Desktop Widget Test Harness
- **Virtual Weston Testbed:** Spawns a headless Wayland compositor (`weston --backend=headless`) and an isolated test IBus daemon instance (`IBUS_ADDRESS`).
- **Real Widget Targets:** Automated harness launches genuine client processes:
  - **GTK4:** `GtkEntry`, `GtkTextView` (GNOME Text Editor).
  - **Qt6:** `QLineEdit`, `QTextEdit` (KWrite).
  - **Chromium / Electron:** Web input elements, `contenteditable` (VS Code, Slack).
  - **VTE Terminal:** `gnome-terminal`, Alacritty (verifying pre-edit bypass and escape sequence isolation).
- **Surrounding-Text Capitalization & Spacing:** Asserts that cursor positioning after a period automatically triggers capitalization, and mid-sentence insertion properly handles leading/trailing spaces without clobbering existing text.

### 10.4 Concurrency, Chaos, & Keystroke Collision Injection
- **Physical Key Collision During Dictation:** While the ASR stream pushes partial pre-edit text, simulated physical keystrokes (`Backspace`, `Enter`, character typing) are injected into the client widget. The test asserts that pre-edit commits cleanly without dropped or out-of-order characters.
- **Hotkey Bouncing:** Tests rapidly toggle dictation 50 times in 5 seconds to guarantee absence of thread deadlocks, pipe leaks, or orphaned async tasks.
- **PipeWire Audio Chaos:** Tests simulate audio sink restart and ring buffer dropouts, verifying automatic stream reconnect without daemon crash.

### 10.5 Hardware Spec, Memory Leak, & Long-Form Endurance Auditing
- **30-Minute Continuous Scribe Endurance Run:** Continuous audio streaming through the chunked session engine must maintain a strictly bounded process RSS footprint ($\le 150$ MB RAM), proving zero heap accumulation.
- **CPU Throttling Stress:** Dictation pipeline is executed under 80% synthetic background CPU load (`stress-ng --cpu 4 --cpu-load 80`), verifying audio buffer integrity and sub-100ms commit latency.
- **100-Cycle Model Hot-Swap Audit:** Iterates 100 consecutive model swaps across Zipformer, Moonshine, Whisper, and Parakeet, asserting that heap allocations return precisely to baseline with zero dangling ONNX Runtime sessions.

---

## 11. Expanded D-Bus & MCP Interface Specification

```
dev.narad.Daemon
  Methods:
    Start() · Stop() · Cancel() · Toggle()
    PasteLast() · UndoLast() · SelectionCommand()
    Transcribe(path s, dst_lang s) → (id x)
    History(query s, offset u, limit u, from_day s, to_day s, app_id s, src_lang s) → a(...)
    ReinsertEntry(id x) · DeleteEntries(ids ax)
    ListModels() · SetActiveModel(type s, id s) · Benchmark()
    SetSurroundingText(before s, after s)
  Signals:
    StateChanged(state s)           # idle|listening|processing|error|copied
    Level(rms d)                    # ~30 Hz while listening
    PartialTranscript(partial s)    # Emitted per 50ms chunk for HUD preview
    EntryAdded(id x)
  Properties:
    Paused b · HudVisible b · ActiveEngine s · TargetLanguage s

dev.narad.Mcp (Local Model Context Protocol Server)
  Tools:
    narad_dictate(action: "start"|"stop"|"cancel")
    narad_get_history(query?: string, limit?: number)
    narad_add_vocabulary(spoken: string, written: string)
    narad_switch_model(model_id: string)
    narad_get_system_status()
```
