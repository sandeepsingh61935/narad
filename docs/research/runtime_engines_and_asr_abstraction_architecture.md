# Narad Inference Runtimes, Embedded Optimization & Multi-Engine Architecture

- **Date:** 2026-12-16
- **Scope:** Research and architectural evaluation covering:
  1. Current runtime coupling inside Narad (`sherpa-onnx` / ONNX Runtime).
  2. Comparative analysis of ONNX runtimes and non-ONNX engines, explicitly testing whether ONNX delivers the best efficiency per resource on embedded hardware.
  3. Maximum-efficiency optimization path for running ONNX models across device tiers.
  4. Unified codebase vs. split versions, measured code reusability, and flexible multi-runtime abstraction architecture.
- **Methodology & Ground Truth:** Local source inspection (`crates/`, `spikes/asr-bench/`, `target/sherpa-onnx-prebuilt/`, `target/release/naradd`), ELF inspection (`readelf`, `size`, `ldd`), and primary upstream source/docs inspection (`k2-fsa/sherpa-onnx`, `onnxruntime.ai`, `sonos/tract` + live `bench-data` CI JSON, `pykeio/ort`, `cjpais/transcribe-rs`, `altunenes/parakeet-rs`, `huggingface/candle`, `moonshine-ai/moonshine`). Every local file path, line number, LoC figure, and binary size below comes from direct tool output.

---

## Executive Summary

1. **Current state:** Narad currently supports **only `sherpa-onnx` (`v1.13.8`)** for ASR and Silero VAD (`crates/naradd/Cargo.toml:34`), statically linked against a monolithic prebuilt `libonnxruntime.a` (**`108 MB`**) that compiles **only `CPUExecutionProvider`** (no XNNPACK, ACL, RKNN, QNN, OpenVINO, or CUDA). Only **2 production files** (`crates/naradd/src/asr.rs` and `crates/naradd/src/vad.rs`) import `sherpa_onnx`, yet the stripped release binary `target/release/naradd` weighs **`53 MB`** on disk (**`34.71 MB` `.text`**).
2. **Challenging the ONNX assumption:**
   - **Where ONNX Runtime (`ort`) wins:** Broadest ASR model ecosystem (`parakeet-110m`, `parakeet-tdt-0.6b`, Zipformer, SenseVoice, Moonshine v2, Silero VAD) under one format, `.ort` zero-copy `mmap`, strong AVX2/ARMv8.2+ INT8 (`MLAS`), and vendor NPU Execution Providers (`rknpu`, `qnn`, `openvino`, `acl`, `cuda`, `tensorrt`) without rewriting model graphs.
   - **Where ONNX Runtime loses on embedded:** Full `sherpa-onnx`/ORT imposes **`~30–53 MB`** static code footprint, parses protobuf `.onnx` unless minimal-built for `.ort`, lacks native 4-bit/5-bit weight packing comparable to GGUF (`Q4_0`/`Q5_0`/`Q6_K`), and falls back out of XNNPACK on dynamic-quantized ASR graphs (`DynamicQuantizeLinear` + `MatMulInteger`). On ultra-constrained ARMv7/RISC-V/Cortex-A53 (`<256–512 MB` RAM or `<20 MB` flash), **`sonos/tract` with precompiled `.nnef.tgz`** (`16.16 MB` example binary, `61–77.5 MB` RSS for 8M–12M streaming acoustic nets on Cortex-A53) or **`ggml` (`whisper.cpp` / `parakeet.cpp`)** (`~5–10 MB` binaries, sub-8-bit weights) and **`sherpa-ncnn`** genuinely beat stock ONNX Runtime on flash, RAM, and cold-start.
3. **Best path to squeeze maximum efficiency out of ONNX models:** Keep `.onnx`/`.ort` as the **primary model asset**, but graduate from monolithic `sherpa-onnx` to **`pykeio/ort` (`v2`) + pure-Rust ASR frontend/decoders** (shared ORT memory arena across VAD+ASR, `.ort` `mmap`, `load-dynamic` or `--minimal_build` `.ort`-only ORT library shrinking `libonnxruntime.so` from `35–108 MB` down to `~3–12 MB`, plus target-specific EPs like `rknpu`/`qnn`/`openvino`/`acl`/`cuda`).
4. **Do NOT fork into two codebases:** By isolating the runtime engine (**`5.3%`** of workspace production LoC) and desktop Wayland/GNOME I/O (**`18.5%`**) behind narrow traits inside one Cargo workspace, **`~76.2%` (`~15,710` of `20,620` prod LoC)** shares identically between `naradd` (Desktop) and `naradd-embedded`, and **`94.7%` (`~19,528` LoC)** is invariant when swapping ASR runtimes.

---

## 1. Audit: Current Runtime Coupling & Drift in Narad

### 1.1 Exact `sherpa_onnx` Surface

| File / Artifact | Observed Fact | Coupling Type |
|---|---|---|
| `crates/naradd/Cargo.toml:34` | `sherpa-onnx = "1.13.8"` (no alternative engine features) | Build dependency |
| `crates/naradd/src/asr.rs` | `AsrEngine` (`OfflineRecognizer`), `OnlineAsrEngine` (`OnlineRecognizer`), `OnlineAsrStream` (`OnlineStream`), `TwoTierAsrEngine` (`asr.rs:9-12, 172-377, 1189-1572, 1831-1935`) | Direct `sherpa_onnx` FFI |
| `crates/naradd/src/vad.rs` | `VadGate` wraps `sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector}` (`vad.rs:9, 107-265`) with energy-trim fallback (`audio::trim_silence`) | Direct `sherpa_onnx` FFI |
| `crates/naradd/src/denoise.rs` | Pure Rust `nnnoiseless` RNNoise (`198` prod LoC) | **Zero ONNX** |
| `crates/naradd/src/wakeword.rs` | Pure Rust FFT/template DSP (`913` prod LoC) | **Zero ONNX** |
| `crates/naradd/src/pipeline.rs` | Calls `engine.recognizer()` directly in `reset_online_stream` & `decode_online_stream` (`pipeline.rs:2001-2023`) | **Leaky FFI exposure** |
| `target/sherpa-onnx-prebuilt/.../lib/` | **`135 MB`** static archives (`libonnxruntime.a` `108M`, `libsherpa-onnx-core.a` `17M`, `libsherpa-onnx-fst.a` `3.9M`, `kaldifst` `2.4M`, `kaldi-decoder` `1.2M`, `espeak-ng` `596K`, `piper_phonemize` `454K`, `portaudio` `244K`, `ucd` `235K`, etc.) | Unstripped static bloat |
| `target/release/naradd` | **`53 MB`** stripped binary (`size -A`: `.text` `34.71 MB` [`34,709,010 B`], `.rodata` `2.21 MB`, alloc total `44.34 MB`); only `CPUExecutionProvider` in `libonnxruntime.a` | Binary bloat + CPU-only |

### 1.2 Verified Spec vs. Code Drift (`DRIFT`)

- `DRIFT: docs/ARCHITECTURE.md:67,311 & docs/adr/0002-polymorphic-byom-asr-dispatcher.md vs crates/naradd/src/asr.rs:172,1336`: Docs describe a polymorphic `NaradAsrEngine` Rust trait dispatching across runtimes/modes; code implements concrete structs (`AsrEngine`, `OnlineAsrEngine`, `TwoTierAsrEngine`) directly bound to `sherpa_onnx`, and `OnlineAsrEngine::recognizer(&self)` (`asr.rs:1539`) leaks `&sherpa_onnx::OnlineRecognizer` directly into `pipeline.rs:2004-2022`.
- `DRIFT (Model discovery): spikes/asr-bench/src/models.rs:197-206 vs crates/naradd/src/asr.rs:243-366`: `spikes/asr-bench` added `.ort` pattern matching (`*.ort` before `*.onnx`), whereas production `crates/naradd/src/asr.rs` still matches only `.onnx` filenames (`s.ends_with(".onnx")` / `model.int8.onnx`), blocking `.ort` memory-mapped packs in the daemon even though `docs/research/embedded_memory_and_asr_model_analysis.md` measured `.ort` `opt99` cutting `parakeet-110m` idle footprint to **`95.95 MiB`**.

---

## 2. Comparative Analysis: ONNX Runtimes vs. Non-ONNX Engines

### 2.1 Why "Just Use `sherpa-onnx`" Leaves Performance & RAM on the Table

`sherpa-onnx` is an excellent *battery-included prototype wrapper* (C++ mel fbank, SentencePiece/BPE, FST, CTC/RNNT/TDT/Whisper/SenseVoice decoders), not a lean production runtime:
1. It statically bundles **`135 MB`** of archives (`libonnxruntime.a` `108 MB` + `libsherpa-onnx-core.a` `17 MB` + unused `libespeak-ng.a`/`libpiper_phonemize.a`/`libucd.a`/`portaudio`), contributing to `target/release/naradd`'s **`34.71 MB` `.text`** section even though Narad uses none of TTS, speaker diarization, WebSocket, or PortAudio.
2. Prebuilt Linux x64/ARM64 `onnxruntime` pulls full `.onnx` graph optimization & CPU-only EP (`sherpa-onnx/cmake/onnxruntime-linux-x86_64.cmake` & `onnxruntime-linux-aarch64.cmake`, ORT `v1.28.2`).
3. It hides ORT `Env`/allocator sharing (so Silero VAD, Tier-1 streaming, and Tier-2 offline each allocate isolated memory) and does not expose n-best / raw logit hooks (`asr.rs:815`).

### 2.2 Full Runtime Comparison Matrix

| Engine / Stack | Format | Language / Binding | Baseline Binary / Lib Footprint | Memory / Quantization Strengths | Embedded Accelerator Story | Hard Constraints & Verified Reality |
|---|---|---|---|---|---|---|
| **Stock `sherpa-onnx` (current)** | `.onnx` (`.ort` w/ ORT) | C++ static FFI (`108M` ORT + `27M` libs) | **`53 MB`** stripped `naradd` (`34.71 MB` `.text`) | Works OOTB for CTC/TDT/Zipformer/Moonshine/Whisper/Silero; no cross-session arena sharing | Prebuilt is CPU-only; custom CMake supports RKNN, QNN, Axera, Ascend, SpaceMIT | Bundles TTS/FST/PortAudio bloat unless rebuilt with CMake flags (`SHERPA_ONNX_ENABLE_TTS=OFF`, `BUILD_SHARED_LIBS=ON`) |
| **Custom Minimal `sherpa-onnx`** | `.ort` / `.onnx` | C++ `.so` / static (stripped TTS/WS/PA) | Custom ORT **`~3–12 MB`** + core `~4–10 MB` *(untested locally)* | `.ort` `mmap` (`parakeet-110m` **`95.95 MiB`** idle), single-purpose ASR+VAD op build | Custom CMake flags for RKNN/QNN/ArmNN + reduced ORT ops | Rebuilding ORT `--minimal_build --include_ops_by_config` locks runtime to `.ort` format & pre-profiled op lists |
| **Direct Rust `ort` (`v2`) + Rust DSP** (`transcribe-rs` / `parakeet-rs` pattern) | `.onnx` / `.ort` | Rust + ORT C ABI (`load-dynamic` or static) | Shared/minimal ORT **`~3–12 MB`** + tiny Rust crate | Shared ORT arena across VAD+ASR (`memory.html`), zero-copy `.ort` `mmap`, `MatMulNBits` 4-bit weights, `mimalloc` | **20+ EPs in `ort` `Cargo.toml`:** `xnnpack`, `acl`, `armnn`, `rknpu`, `qnn`, `openvino`, `cuda`, `tensorrt`, `coreml`, `webgpu` | Must implement lightweight Rust log-mel (`rustfft` / `knf-rs`), tokenizer (`sentencepiece-rs` / `tokens.txt`), and greedy CTC/TDT loop (~250–400 LoC per family; already proven in `transcribe-rs` / `parakeet-rs`) |
| **`sonos/tract`** | **`.nnef.tgz`** (best) or `.onnx` | **100% Pure Rust** (`tract-linalg`, `tract-nnef`, `tract-onnx`, `tract-pulse`) | **`16.16 MB`** ARM64 example (`bench-data`), CLI `40.47 MB`; minimal `.nnef` binary drops protobuf parser | Verified on Cortex-A53 (`bench-data`): `dummy_conmer_12M` **`77.5 MB` RSS / `51.4 MB` active**, `en_tdnn_8M` **`61.0 MB` RSS / `33.8 MB` active / `25.1 ms` per 120ms pulse**; supports `DynamicQuantizeLinear`, `MatMulInteger`, `QLinearMatMul`, `Q4_0` | Custom `tract-linalg` SIMD for **ARMv7, ARM64 (NEON/SVE), RISC-V, x86 AVX2/AVX512**, Metal, CUDA, WASM | Best efficiency when graphs are **offline pre-compiled to `.nnef.tgz`** + pulsified (official `nemo-parakeet-asr` & `nemo-nemotron-streaming-asr` examples exist in upstream `tract`!). Does **not** read `.ort` files or vendor NPUs (RKNN/QNN) |
| **`moonshine-voice`** (`moonshine-ai/moonshine`) | `.ort` / `.onnx` | C++20 runtime around stripped ORT | Purpose-built minimal ORT + `kaldi-native-fbank` + `kissfft` | Built explicitly for `.ort` `mmap` edge/RPi/mobile latency & small RAM | CPU (NEON/AVX) + vendor ORT/LiteRT tracks | Tied tightly to Moonshine model layouts; not a general multi-architecture BYOM runtime |
| **`ggml` (`whisper.cpp` / `parakeet.cpp`)** | **`.gguf`** | C/C++ (`whisper-rs` in Rust) | **`~5–10 MB`** standalone binary | Native **4-bit / 5-bit / 6-bit / 8-bit (`Q4_0`, `Q5_0`, `Q6_K`, `Q8_0`)** mmap + static scratch buffers (`whisper` tiny/base `<200–500 MB`, `parakeet.cpp` Q6_K/Q8_0 `~0.9–2.5 GB` for 0.6B) | ARM NEON, Vulkan, Metal, CUDA | **Not ONNX-compatible** (models must exist in GGUF); excels specifically for Whisper & memory-bandwidth-bound decoders where INT4/Q5 beats INT8 ONNX by ~2x weight bandwidth |
| **`sherpa-ncnn`** | `ncnn` (`.param`/`.bin`) | C++ (`ncnn` + Kaldi fbank) | Very small standalone binary (`ncnn` mobile footprint) | Very low startup allocation (avoids ORT graph optimization RAM spikes on tiny boards) | ARM NEON, Vulkan | **Not ONNX-compatible**; much narrower model catalog than `sherpa-onnx` (no Parakeet TDT, Whisper, SenseVoice) |
| **Google `LiteRT` (TFLite)** | `.tflite` | C/C++ | **`~3–4 MB`** ARM64 `.so` | Static tensor lifetime memory planner yields ultra-low intermediate activation RAM | XNNPACK NEON/SME + NNAPI/GPU delegates | PyTorch/NeMo $\rightarrow$ TFLite conversion frequently fails or bloats on dynamic shapes (`DynamicQuantizeLinear` / FastConformer TDT); less practical for HuggingFace ONNX ASR packs |
| **`huggingface/candle` (`candle-onnx`)** | `.safetensors`/GGUF or `.onnx` | Pure Rust | Tiny Rust binary | Native GGUF `Q4/Q5/Q8` only when models are handwritten in Rust `candle-nn` | CPU, CUDA, Metal, WASM | **`candle-onnx` is NOT viable for quantized ONNX ASR:** verified in `candle-onnx/src/eval.rs` that `QuantizeLinear`, `DequantizeLinear`, `DynamicQuantizeLinear`, `MatMulInteger`, `QLinearMatMul`, and `ConvInteger` are all unimplemented |

### 2.3 Verdict: Challenging Your Assumption on ONNX

Your assumption — *"ONNX gives the best performance and efficiency for the money/hardware"* — splits cleanly into **two truths**:

1. **Right for a unified multi-model ASR product on ≥1 GB RAM x86_64 & modern ARM64 SBCs (Pi 4/5, Jetson, Snapdragon, N100) — *provided* you stop using bloated default ORT.** When you pair **`.ort` + `ort` (`v2`) + minimal/dynamic ORT + target EPs**, ONNX beats writing custom runtimes per architecture because one runtime unlocks Parakeet 110M, Parakeet TDT 0.6B, Moonshine v2, SenseVoice, Zipformer, and Silero VAD, AND routes straight into vendor NPUs (`rknpu`, `qnn`, `openvino`, `cuda`).
2. **Wrong when targeting extreme embedded constraints or bandwidth-bound models:**
   - **Extreme Flash / Static RAM / Weak CPUs (ARMv7 Cortex-A7, RISC-V, ≤512 MB RAM Linux appliances):** Full ORT's `~30–50 MB` static footprint and generic allocator lose to **`sonos/tract` (`.nnef.tgz`)** or **`sherpa-ncnn`**, both of which execute streaming acoustic nets inside **`23–78 MB` total process RSS** with tiny binaries and zero C++ runtime bloat (`tract`).
   - **4-bit / 5-bit Autoregressive Decoders (Whisper family, Conformer decoders under memory bandwidth bottleneck):** ONNX INT8 (`DynamicQuantizeLinear` + `MatMulInteger`) leaves 2x DRAM bandwidth vs. **`ggml` `Q4_0`/`Q5_0`/`Q6_K`** (though ORT's `MatMulNBits` closes some of this gap on Linear projections).
   - **Critical ORT XNNPACK Trap (verified in `onnxruntime.ai` docs):** ORT's `XNNPACK` EP only accelerates static-weight `Conv`/`MatMul`/`Gemm`/`Softmax`/`QLinearConv` (`steps/439`). Models quantized dynamically (`DynamicQuantizeLinear` + `MatMulInteger`, like `parakeet-ctc-110m-int8`) fall back to ORT's CPU EP (`MLAS`), adding layout/threadpool friction unless you either run pure `CPUExecutionProvider` (`MLAS` AVX2/ARM dotprod) OR re-quantize to static QDQ / `QLinear*`. Whenever XNNPACK *is* enabled, ORT docs require setting `intra_op_num_threads = 1` and `allow_intra_op_spinning = 0` so ORT and XNNPACK threadpools do not thrash each other.

---

## 3. Getting Maximum Performance & Efficiency Out of ONNX Models

If you prioritize **running ONNX models at peak efficiency first**, execute this 3-tier ladder without splitting your app:

### Tier 1 — Immediate Wins (Zero Engine Replacement, Valid in Current `sherpa-onnx`/ORT Stack)
- **Support `.ort` alongside `.onnx` in `naradd/src/asr.rs` (parity with `spikes/asr-bench`):** Pre-compile offline models with ORT optimization level `opt99` into `.ort` (`95.95 MiB` idle on `parakeet-110m` vs heavy graph optimization allocation spikes on `.onnx`).
- **Strip `sherpa-onnx` CMake build bloat (`BUILD_SHARED_LIBS=ON` or lean static):** Disable `SHERPA_ONNX_ENABLE_TTS=OFF`, `PORTAUDIO=OFF`, `SPEAKER_DIARIZATION=OFF`, `WEBSOCKET=OFF`, and `BINARY=OFF` (`sherpa-onnx/CMakeLists.txt:250-279`). Turn on `SHERPA_ONNX_ENABLE_RKNN` / `QNN` only on matching SBC targets.
- **Session & allocator discipline:** Always unload idle models (`check_idle_unload`), call `malloc_trim(0)` on Linux glibc after unload (or run `mimalloc`), cap `num_threads` to P-cores (do not oversubscribe on big.LITTLE ARM), and use energy VAD (`VadGate::energy_only()`) on `<1 GB` embedded targets to avoid keeping a second neural session pinned if ultra-tight on RAM.

### Tier 2 — Best Long-Term ONNX Payoff: Direct `ort` (`v2`) + Pure-Rust ASR Glue
Replace `sherpa-onnx` for core ONNX models (`parakeet-110m` CTC/TDT, `moonshine`, `sensevoice`, `silero-vad`) with **`ort = "2.0.0-rc"` (`pykeio/ort`) + Rust log-mel (`rustfft` / `ndarray` / `sentencepiece-rs` or greedy `tokens.txt` table)**, the exact proven design used by [`transcribe-rs`](https://github.com/cjpais/transcribe-rs) and [`parakeet-rs`](https://github.com/altunenes/parakeet-rs):
1. **Kill `~17–25 MB` of `sherpa-onnx` wrapper/FST/eSpeak/Piper archives immediately.**
2. **Enable ORT Minimal Builds (`.ort`-only):** Compile `libonnxruntime.so` once per release arch with `--minimal_build --include_ops_by_config model_ops.config --enable_reduced_operator_type_support --disable_exceptions` (`onnxruntime.ai/docs/build/custom.html`), shrinking ORT from `35–108 MB` down to **`~3–12 MB`** and linking via `ort` `load-dynamic` (or static minimal archive).
3. **Share ONE ORT Memory Arena across VAD + ASR:** ORT `memory.html` documents sharing one allocator across sessions on the same `Env`, eliminating duplicate arena fragmentation overhead.
4. **Unlock Hardware EPs cleanly via Cargo features:** Route SBC GPUs/NPUs (`rknpu`, `qnn`, `openvino`, `acl`, `cuda`, `coreml`) without patching C++ wrapper structs inside `sherpa-onnx`.

### Tier 3 — Escape Hatch for Sub-20 MB Flash / Weak ARMv7 / RISC-V Devices
- Convert ONNX graphs (`parakeet-110m`, Conformer, Silero/DNS) offline into **`.nnef.tgz`** via `tract-cli` and run **`sonos/tract`** natively in Rust: zero C++ toolchain, no `.onnx` protobuf parser at runtime, and tested nightly on ARMv7, Cortex-A53/A55, and RISC-V.

---

## 4. Recommended Architecture: One Codebase, Two Profiles, Swappable Backends

### 4.1 Code Reusability Audit (`crates/*/src/**`)

Direct brace-matched line count across all production code (`#[cfg(test)]` blocks excluded; total **`20,620` prod LoC**):

| Code Group | Files / Scope | Prod LoC | Share | Reusable Across Embedded vs. Desktop? | Reusable Across Runtimes (`ort`/`sherpa`/`tract`/`ggml`)? |
|---|---|---|---|---|---|
| **Shared core, IPC, CLI** | `narad-core`, `narad-dbus`, `narad-cli` | `2,413` | `11.7%` | **100% Shared** | **100% Shared** |
| **Daemon orchestration & DSP** | `pipeline`, `cleanup`, `text`, `audio`, `wakeword`, `mcp`, `hardware`, `ipc`, `config`, `history_days`, `retained`, `denoise`, `main`, `paths`, `lib` | `11,694` | `56.7%` | **~100% Shared** *(minor `audio`/PipeWire adapter on non-PipeWire embedded Linux)* | **100% Shared** *(once `pipeline.rs` drops `recognizer()`)* |
| **Pure-Rust ASR utilities** *(currently trapped in `asr.rs`)* | `ContextBiasingTrie`, `rescore_*`, `ProsodicPunctuationTrigger`, formatting, `LocalAgreementTracker`, `is_hallucination`, `AsrArchitecture`, model dir resolution | `~1,603` | `7.8%` | **100% Shared** | **100% Shared** |
| **Desktop Wayland/GNOME I/O** | `ibus.rs` (`1,327`), `insert.rs` (`1,237`), `context.rs` (`534`), `hotkeys.rs` (`365`), `extensions.rs` (`355`) | `3,818` | `18.5%` | Swapped/disabled in headless `embedded` profile | **100% Shared** |
| **Actual ML Runtime Wrapper Glue** | `sherpa_onnx` glue in `asr.rs` (`~826`) + `vad.rs` (`266`) | `~1,092` | `5.3%` | Replaced cleanly per backend crate | **Swappable adapter** |
| **Total** | **`crates/*/src/**`** | **`20,620`** | **`100%`** | **`~76.2%` (`15,710` LoC) identical desktop↔embedded; `~82%+` if `insert`/ALSA share traits** | **`94.7%` (`19,528` LoC) unchanged when adding runtimes!** |

**Conclusion:** Maintaining two forked versions of Narad would duplicate **~15,700+ lines** of subtle audio buffering, local-agreement streaming, acoustic prosody punctuation, speech-repair cleanup, hotword trie biasing, SQLite retention, and state machines for zero benefit. Keep **one monorepo**, split along two clean seams: **Inference Engine** and **Host Platform I/O**.

### 4.2 Target Workspace & Trait Architecture (Hexagonal / Deep Modules)

Follow Narad's deep-module principle (small trait interfaces, engine owns sessions/arenas, `pipeline.rs` owns dictation state):

```text
                      ┌──────────────────────────────────────────┐
                      │         narad-core + narad-pipeline      │
                      │  (audio, denoise, wakeword, VAD gate,    │
                      │   local-agreement, prosody, text, store) │
                      └──────────────┬───────────────┬───────────┘
                                     │               │
                 ┌───────────────────▼─┐           ┌─▼────────────────────┐
                 │  crates/narad-asr   │           │   Platform I/O Ports │
                 │  (traits + pure-Rust│           │  (HotkeySource,      │
                 │   trie/pack/format) │           │   TextSink/Inserter, │
                 └─────────┬───────────┘           │   AudioCapture)      │
                           │                       └───┬──────────────┬───┘
       ┌──────────┬────────┴────────┬──────────┐       │              │
       ▼          ▼                 ▼          ▼       ▼              ▼
  backend-ort backend-sherpa  backend-tract backend-ggml  Desktop    Embedded
  (.ort/.onnx (.onnx/Zipformer (.nnef.tgz   (.gguf Q4/Q5  (Portal/   (evdev/
  + minimal   compat adapter)  ARMv7/RISC-V  Whisper/      IBus/libei/ uinput/
  + NPU EPs)                   no-C++ tiny)  Parakeet)     AT-SPI2)    D-Bus/UART)
```

#### Concrete Trait Contracts (`crates/narad-asr` or `asr::backend` module inside `naradd` first)

1. **`OfflineRecognizerBackend: Send + Sync`** (replaces concrete `AsrEngine` coupling):
   - `capabilities(&self) -> BackendCapabilities` (runtime id, accelerator EP, supports `.ort`, supports hotword bias, supports timestamps).
   - `transcribe(&self, pcm_16k: &[f32], opts: &TranscribeRequest) -> Result<TranscriptResult>` (note: `TranscribeRequest` carries `hotwords: Option<&ContextBiasingTrie>` cleanly instead of branching two methods).
   - `model_footprint_bytes(&self) -> Option<u64>` (feeds telemetry / `mem-probe` / auto idle-unload).
2. **`StreamingRecognizerBackend: Send + Sync`** + **`Box<dyn RecognitionStream>`** (fixes the `pipeline.rs:2004-2022` leak where `pipeline.rs` pulls `&sherpa_onnx::OnlineRecognizer` out of `OnlineAsrEngine`):
   - Stream methods live *on the stream* (holding an `Arc` or internal session handle): `accept_audio(&mut self, sample_rate: u32, pcm: &[f32])`, `decode_partial(&mut self) -> Option<String>`, `is_endpoint(&self) -> bool`, `finish(&mut self) -> String`, `reset(&mut self)`.
   - Notice this also unlocks **chunked/sliding-window pseudo-streaming (`ADR-0002`) for ONNX/Tract/GGML engines that lack native RNNT streaming**, cleanly hiding whether streaming comes from `Zipformer`, `Nemotron` (`tract-pulse`), or overlapping Moonshine/Parakeet-110M windows!
3. **`VadBackend: Send + Sync`**:
   - `extract_speech(&self, pcm_16k: &[f32]) -> Option<Vec<f32>>` + `is_neural(&self) -> bool` (implemented by `OrtSileroVad`, `SherpaSileroVad`, `TractVad`, and `EnergyVad`).
4. **`AsrBackendFactory` / Runtime Dispatcher (`BackendId` + `HardwareTier`):**
   - `HardwareTier` (extend `crates/naradd/src/hardware.rs`):
     - `EmbeddedLowRam` (`<1 GB` RAM or ARMv7/RISC-V): defaults to `backend-tract` (`.nnef.tgz`) or `backend-ort` minimal `.ort` + `EnergyVad` + aggressive idle unload + single-tier `parakeet-110m`.
     - `EdgeArm64` (`1–4 GB` SBC — Pi 4/5, RK3588, Snapdragon): defaults to `backend-ort` (`load-dynamic`, shared arena, `.ort` `mmap`, EP auto-selected: `rknpu`/`qnn`/`acl`/`cpu`) + `OrtSileroVad`.
     - `DesktopCpu` / `WorkstationGpu`: full `TwoTierAsrEngine` (`ADR-0011`), `backend-ort` (`cpu`/`openvino`/`cuda`/`coreml`) or `backend-sherpa` (`Zipformer` + `Parakeet TDT 0.6B`), `ContextBiasingTrie`, `IBus` pre-edit.

#### Build Profiles Without Forking (`Cargo` Workspace Features)

| Binary / SKU | Build Command / Features | Included Crates & Modules | Excluded Weight |
|---|---|---|---|
| **Desktop Daemon (`naradd`)** | `--features profile-desktop,backend-ort,backend-sherpa` | Full `pipeline`, `ibus`, `hotkeys` (Portal), `insert` (`libei`), `context` (`AT-SPI2`), `mcp`, `narad-dbus`, Tauri `dashboard` + GNOME `extension/` | N/A (full workstation UX) |
| **Embedded Headless Daemon (`naradd-embedded`)** | `--no-default-features --features profile-embedded,backend-ort` *(or `backend-tract`)* | Shared `narad-core` + `narad-dbus` + `pipeline` (`audio` ALSA/cpal, `denoise`, `wakeword`, `VadBackend`, `AsrBackend`, `text`, `cleanup`) + thin `evdev`/`uinput`/CLI/socket I/O | **Drops `ashpd`, `atspi`, `reis`, `ibus`, `sherpa-onnx` TTS/PortAudio, full ORT protobuf parser (`~20–40 MB` `.text` saved)** |

### 4.3 Pragmatic Phased Adoption (Respecting `ROADMAP.md` Boundaries)

1. **Slice 1 (Refactor seam inside `naradd` — zero new crates, zero behavioral change):**
   - Remove `OnlineAsrEngine::recognizer(&self)` leak (`crates/naradd/src/asr.rs:1539`, `crates/naradd/src/pipeline.rs:2004-2022`).
   - Extract pure-Rust helpers (`ContextBiasingTrie`, `LocalAgreementTracker`, `ProsodicPunctuationTrigger`, formatting, model discovery) out of `asr.rs` (`~1,603` LoC) into sibling modules (`asr_bias.rs` / `asr_models.rs`).
   - Define `SpeechBackend` / `StreamingBackend` / `SpeechStream` / `VadBackend` traits at `asr.rs` and wrap `sherpa-onnx` as the first backend (`SherpaOfflineBackend`, `SherpaOnlineBackend`, `SherpaVadBackend`), plus enable `.ort` pack discovery.
2. **Slice 2 (Pure ONNX Runtime `backend-ort` behind the trait):**
   - Implement `OrtParakeetCtc`, `OrtMoonshine`, `OrtSileroVad` on `ort` (`v2`) + `rustfft`/`ndarray` + shared ORT arena allocator + `.ort` `mmap` behind feature flag `backend-ort`, benchmark peak RSS/RTF against `backend-sherpa` using `spikes/asr-bench`.
3. **Slice 3 (Embedded SKU & Optional Non-ONNX Adapters):**
   - Factor desktop OS adapters (`hotkeys`, `ibus`, `insert`, `context`) behind `PlatformIo` + `--features profile-embedded`, then add `backend-tract` (`.nnef.tgz`) and/or `backend-ggml` (`whisper-rs`) only for target boards where minimal ORT exceeds the flash/RAM budget.
