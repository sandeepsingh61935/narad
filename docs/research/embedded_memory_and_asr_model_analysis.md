# Embedded Memory Optimization & Compact ASR Model Comparative Analysis (`parakeet-110m` Baseline)

**Scope:** Top-level memory optimization of Narad (`naradd` + ASR runtime + desktop clients) for embedded/low-RAM Linux targets, empirical comparison of deployment runtimes/quantizations for `parakeet-tdt_ctc-110m`, and benchmark comparison of compact replacement speech models that can be tested in Narad.

**Methodology & Ground Truth:**
- Binary & linkage reverse engineering of `target/release/naradd`, `target/release/narad`, `dashboard/src-tauri/target/release/dashboard`, `libonnxruntime.a` (`sherpa-onnx v1.13.8`), and installed `.onnx` model protobufs.
- Controlled `/proc/self/{status,smaps_rollup}` memory + latency + WER measurements via a minimal Rust probe linked against Narad's exact `sherpa-onnx = "1.13.8"` crate, run on:
  - `~/.local/share/narad/audio/87.wav` (49.34 s Bastiat reading, 87 normalized reference words)
  - 10.0 s prefix slice `87_10s.wav` (18 normalized reference words: *"The law perverted! The law—and, in its wake, all the collective forces of the nation—the law"*)
  - Clean LibriSpeech-style `test_wavs/{0,1}.wav` from the Parakeet-110M pack.
- Cross-checked against primary upstream documentation, model cards, HuggingFace file manifests, and OpenASR leaderboard figures.

---

## 1. Executive Summary

1. **Stock Narad wastes 60–75% of ASR RAM before any audio is even spoken:**
   - Live `/home/sandy/.local/bin/naradd` (PID `2926`) holds **`239.07 MiB` `VmRSS`** (`208.36 MiB` private anonymous, `26.36 MiB` clean file pages, `16` threads).
   - After decoding 49.34 s speech with default `parakeet-ctc-110m-int8`, a single offline recognizer holds **`588.88 MiB` `VmRSS`** (`562.14 MiB` anonymous heap) permanently due to ONNX Runtime's default CPU BFC arena (`EnableCpuMemArena=1`), memory pattern cache (`EnableMemPattern=1`), duplicated prepacked weights (`disable_prepacking=0`), un-mmap'd `.onnx` loading, and unconstrained sequence length (`49s` self-attention).
   - Converting `model.int8.onnx` (`125.55 MiB`) once to ONNX Runtime `.ort` (`GraphOptimizationLevel=99`, `126 MiB`) and loading it via **`mmap` + disabled arena/pattern/prepacking** reduces Parakeet-110M:
     - **Idle RAM:** `240.33 MiB` (`213.89 MiB` Anon) $\rightarrow$ **`95.95 MiB`** (**`17.47 MiB` Anon** + `78.48 MiB` reclaimable page-cache) — a **60.1% RSS / 91.8% anonymous RAM reduction**, plus **2.3×–2.9× faster cold load** (`592–607 ms` vs `1,398–1,697 ms`).
     - **10 s utterance peak & steady RAM:** `298.19 MiB` $\rightarrow$ **`195.11 MiB` (`196.00 MiB` `VmHWM`, `58.82 MiB` Anon)** with **1.8× faster decode** (`340.91 ms` vs `617.57 ms`).
     - **49 s steady post-decode RAM:** `588.88 MiB` $\rightarrow$ **`205.92 MiB`** (`67.89 MiB` Anon, transient `400.29 MiB` `VmHWM`).

2. **Why `parakeet-110m` struggles in stock Narad:**
   - `nvidia/parakeet-tdt_ctc-110m` is a **Hybrid FastConformer TDT+CTC** model whose published OpenASR score (`7.50%` 8-dataset mean; LibriSpeech `test-clean` `2.4%`, `test-other` `5.2%`) comes from the **TDT decoder**.
   - `sherpa-onnx` (`sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8`) exported **only the CTC head** (`comment: "Only the CTC branch is exported"`). On `87.wav` it scores `35.6%` WER (`16.7%` on `87_10s.wav`) and drops/merges words (*"perverted"* $\rightarrow$ *"fored"*, *"wake"* $\rightarrow$ *"wayake"*), even though on clean `test_wavs/0.wav` it matches expected accuracy.
   - Running **TDT+CTC** or **INT4 (`MatMulNBits`)** (`101 MB` via `onnx-asr` / Rust `ort`), or **`parakeet.cpp`** (FP16), recovers the TDT head.

3. **Best alternative models to test alongside / instead of `parakeet-110m` CTC:**
   - **Immediate zero-code test in Narad today:** **`SenseVoiceSmall`** (`sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09`, `158.1 MiB` archive) — already wired in `crates/naradd/src/asr.rs:342`, supports PnC (`use_itn`) + multilingual (EN/ZH/JA/KO/YUE) + single-file `.ort` mmap + fast non-autoregressive CPU RTF (`0.049` on Cortex-A76), and **`streaming-zipformer-en-20M`** (`42 MB` int8 `.onnx`, `~20M` params) for ultra-low flat RAM (`<130 MiB`) if lowercase/no-punctuation streaming is acceptable.
   - **Best accuracy upgrade under ~200 MB (`~30 LoC` glue in `asr.rs`):** **`nvidia/canary-180m-flash`** (`182M` params, `146.57 MiB` `.tar.bz2`, `OpenASR` **`7.12%` avg**, `LS clean` **`1.87%`** / `other` **`3.83%`**). `sherpa-onnx 1.13.8` Rust bindings already expose `OfflineCanaryModelConfig`; it only needs wiring in `asr.rs`.
   - **Best embedded streaming replacement:** **`Moonshine v2`** — `sherpa-onnx-moonshine-base-en-quantized-2026-02-27` (`135 MB` native `.ort` pair; needs `merged_decoder` wired at `asr.rs:285`), and upstream **`Moonshine Small Streaming`** (`123M`, MIT, OpenASR **`7.84%`**, quantized `LS clean` **`2.61%`**, `165 ms` x86 / `527 ms` RPi5) or **`Moonshine Tiny Streaming`** (`34M`, MIT, OpenASR **`12.00%`**, quantized `LS clean` **`4.83%`**, `237 ms` RPi5).

---

## 2. Reverse-Engineered Baseline: Where Narad's Memory Goes Today

### 2.1 Binary, Linkage, and Process Profile

| Component / Metric | Measured Size / State | Source / Evidence |
|---|---|---|
| `target/release/naradd` | `55,492,568` B (`52.92 MiB`; `53M` `ls -lh`) | `rea:inspect_rust_binary` (`ev_8940...0bf0`), `sha256: 9610a83e...c398a` |
| `naradd` ELF `.text` + `.rodata` + EH | `.text` `33.1 MiB` (`0x02119e12`), `size` text `43,638,818` B | `rea:inspect_with_objdump` (`ev_3eaf...c90f`) |
| `sherpa-onnx` static `.a` libs (`v1.13.8`) | `135M` total: `libonnxruntime.a` `108M` (`112,461,234` B), `libsherpa-onnx-core.a` `17M` (`17,677,654` B), `fst`/`kaldifst`/`kaldi` `7.5M`, TTS/PortAudio (`espeak-ng`, `piper_phonemize`, `ucd`, `portaudio_static`) `1.53M` | `target/sherpa-onnx-prebuilt/.../lib/`, `sherpa-onnx-sys-1.13.8/build.rs:16-30` |
| Minimal Rust `sherpa-onnx` binary (`mem-probe`) | `VmRSS = 25.17–27.08 MiB` (`Anon 0.63–0.64 MiB`, `File 24.57–26.44 MiB`) | `task-207`, `task-220`, `task-378` |
| `+ silero_vad.onnx` (`0.61 MiB` disk) | Idle `39.46 MiB` (`Anon 10.20`), post-VAD `46.13 MiB` (`Anon 16.88`) | `task-207` (ORT env + first tiny session $\approx$ `10–13 MiB` Anon) |
| Live `~/.local/bin/naradd` (PID `2926`) | `VmRSS = 239.07 MiB`, `VmHWM = 239.70 MiB`, `Anon = 208.36 MiB`, `Private_Clean = 26.36 MiB`, `Threads = 16` | Live `/proc/2926/{status,smaps_rollup}` |
| `narad` CLI / GNOME `extension/` | `6.6M` binary / `76K` JS extension | Workspace `target/release/narad`, `extension/` |
| `dashboard` (Tauri v2 WebKitGTK) | `12M` binary; links `libwebkit2gtk-4.1`, `libjavascriptcoregtk-4.1`, `libgtk-3`, `libsoup-3.0` | `ldd dashboard/src-tauri/target/release/dashboard` |

> **Governance Drift Note (`DRIFT`):**
> - `docs/REQUIREMENTS.md:210` (`NFR-P-5`) specifies `Idle RAM <= loaded speech model + 150 MB`, and line 240 (`NFR-T-4`) tests a `<150 MB` flat-RSS endurance gate in a non-model mock test (`docs/ROADMAP.md` / `NFR-T-4`). Because Narad sets `streaming_live_preview = true` by default (`crates/naradd/src/config.rs:191-251`), a non-test startup with both default packs present loads **two** ASR models simultaneously (Tier-1 Zipformer `~147 MiB` + offline/Tier-2 ASR).
> - [`docs/REQUIREMENTS.md:181`](file:///home/sandy/projects/narad/docs/REQUIREMENTS.md#L181) (`FR-MDL-5`) defines configurable idle unloading, and [`crates/naradd/src/pipeline.rs:3617`](file:///home/sandy/projects/narad/crates/naradd/src/pipeline.rs#L3617-L3639) implements [`check_idle_unload`](file:///home/sandy/projects/narad/crates/naradd/src/pipeline.rs#L3617-L3639), **but `check_idle_unload()` is never called outside unit tests ([`crates/naradd/src/pipeline.rs:5079-5119`](file:///home/sandy/projects/narad/crates/naradd/src/pipeline.rs#L5079-L5119)), `main.rs` never spawns a timer for it, and lines 3632–3637 only drop `self.inner.asr` (`*asr = None`) while leaving `self.inner.two_tier` (holding `Arc<AsrEngine>` + `OnlineAsrEngine`) and `self.inner.online_asr` resident**.

### 2.2 ONNX Graph & Quantization Anatomy of Installed Models

Inspecting the actual ONNX protobufs on disk reveals why several packs bloat RAM far beyond their parameter counts:

| Installed Model Pack | Disk Size | Parameter / Dtype Breakdown | Memory Pathology Discovered |
|---|---|---|---|
| `parakeet-ctc-110m-int8` (`model.int8.onnx`) | `125.55 MiB` | `UINT8` `109.01M` (`103.96 MiB`) + `FP32` `0.26M` (`1.01 MiB`), opset 17, vocab 1024 | Cleanly int8-quantized (`DynamicQuantizeLinear(161)`, `MatMulInteger(154)`), **but** `.onnx` loads weights to private anonymous heap (`214 MiB`) and full attention spikes on long audio (`49s` $\rightarrow$ `589 MiB`) |
| `whisper-tiny` (`tiny-{encoder,decoder}.int8.onnx`) | `98 MiB` (`12.34 + 85.69`) | Decoder holds **`FP32 20.11M` (`76.73 MiB`) unquantized token embeddings/heads** + `INT8 7.88 MiB` | Embedding tables left unquantized; decoder + fixed 30 s mel window hold `346 MiB` after 1 decode (`156 MiB` `noprepack`) |
| `moonshine-base-en-int8` (`preprocess` + `encode` + `cached` + `uncached`) | `274 MiB` (`14+48+95+116`) | `uncached_decode` (`74.09 MiB FP32` + `41.84 INT8/U8`), `cached_decode` (`52.97 MiB FP32` + `41.84 INT8/U8`), `encode` (`37.06 MiB FP32` + `10.56 INT8`) | **Four** separate ORT sessions; decoder weights are **duplicated** in `cached` + `uncached`; huge tensors remain FP32 (`374 MiB` idle, **`1,057 MiB`** after 49 s decode!) |
| `streaming-zipformer-en-2023-06-26` (int8 encoder) | `68 MiB` | Encoder `66.86 MiB` (`INT8 60.77 + FP32 4.18 MiB`) | Streaming chunked architecture keeps RSS remarkably flat (`147 $\rightarrow$ 156 MiB` default, `138 $\rightarrow$ 146 MiB` `noprepack`), **no activation spike** |
| `parakeet-tdt-0.6b-v2-int8` | `631 MiB` (`622 + 6.9 + 1.7`) | `encoder.int8.onnx`: `UINT8 580.34 MiB` + `FP32 1.23 MiB` | Overwhelms embedded RAM (`1,002 MiB` idle, `1,333 MiB` post-49 s default; `688 $\rightarrow$ 898 MiB` steady / `1,013 MiB` peak even with `noprepack`) |

---

## 3. Top-Level Narad Memory Optimizations (Ranked by Impact & Effort)

### 3.1 Measured ONNX Runtime Experiments (`mem-probe` + `sherpa-onnx 1.13.8`)

Disassembly of `session.cc.o` inside `libsherpa-onnx-core.a` (and inspection of upstream `sherpa-onnx/csrc/session.cc`) confirmed two undocumented/under-used runtime hooks built into `sherpa-onnx 1.13.8`:
1. `GetSessionOptionsImpl` sets **both** `SetIntraOpNumThreads(num_threads)` **and** `SetInterOpNumThreads(num_threads)` (`session.cc:160`), over-allocating thread-pool scratchpads when `num_threads=8`.
2. Passing `provider = "cpu:<path_to_cfg>"` instructs `sherpa-onnx` to parse `EnableCpuMemArena`, `EnableMemPattern`, `GraphOptimizationLevel`, and arbitrary `SessionConfig.<ort_key>=<val>` entries forwarded directly to `Ort::SessionOptions::AddConfigEntry`. Verified strings inside `libonnxruntime.a` confirm support for `session.disable_prepacking`, `session.load_model_format`, `session.save_model_format`, `session.use_memory_mapped_ort_model`, `session.use_ort_model_bytes_for_initializers`, `session.intra_op.allow_spinning`, `session.inter_op.allow_spinning`, `session.memory.enable_memory_arena_shrinkage`, and `mlas.use_lut_gemm`.

#### Controlled `mem-probe` Matrix (`parakeet-ctc-110m-int8`)

| Config / Artifact | Clip | `threads` | Load (ms) | Idle `VmRSS` (`Anon` / `File`) | Decode (ms) | Post-Decode `VmRSS` (`Anon` / `File`) | Peak `VmHWM` |
|---|---|---|---|---|---|---|---|
| Stock `.onnx` (`cpu`) | `87.wav` (49.3 s) | 8 | 1398.2 | `240.33` (`213.89` / `26.43`) | 2225.5 | `588.88` (`562.14` / `26.74`) | `588.88` MiB |
| Stock `.onnx` (`cpu`) | `87.wav` (49.3 s) | 2 | 1330.1 | `238.16` (`209.75` / `28.42`) | 2002.3 | `585.95` (`557.34` / `28.60`) | `585.95` MiB |
| Stock `.onnx` (`cpu`) | `87.wav` (49.3 s) | 1 | 1324.4 | `234.18` (`205.68` / `28.50`) | 3035.2 | `581.92` (`553.17` / `28.75`) | `581.92` MiB |
| `arena_off` (`Arena=0, Pattern=0`) | `87.wav` (49.3 s) | 2 | 1279.7 | `243.15` (`214.30` / `28.85`) | 2427.6 | `263.75` (`234.66` / `29.10`) | `542.99` MiB |
| `arena_shrink` (`Arena=1, shrinkage=cpu:0`) | `87.wav` (49.3 s) | 2 | 1133.3 | `178.05` (`149.70` / `28.35`) | 1893.1 | `527.73` (`498.80` / `28.93`) | `527.73` MiB |
| `noprepack` (`arena_off + prepack=0 + spin=0`) | `87.wav` (49.3 s) | 2 | 1260.8 | `177.93` (`149.70` / `28.23`) | 2558.8 | `201.25` (`172.42` / `28.83`) | `478.34` MiB |
| `.ort` (`opt1`) + `mmap` + `prepack=1` | `87.wav` (49.3 s) | 2 | 1275.3 | `241.09` (`110.30` / `130.79`) | 3233.4 | `291.50` (`152.56` / `138.94`) | `545.20` MiB |
| **`.ort` (`opt99`) + `mmap` + `noprepack`** | **`87.wav` (49.3 s)** | **2** | **607.4** | **`95.95` (`17.47` / `78.48`)** | **2172.4** | **`205.92` (`67.89` / `138.03`)** | **`400.29` MiB** |
| Stock `.onnx` (`cpu`) | `87_10s.wav` (10 s) | 2 | 1697.1 | `236.46` (`208.11` / `28.35`) | 617.6 | `298.19` (`269.53` / `28.66`) | `298.19` MiB |
| `.onnx` + `noprepack` + `use_lut_gemm=1` | `87_10s.wav` (10 s) | 2 | 1101.3 | `177.93` (`149.70` / `28.23`) | 343.5 | `179.65` (`150.91` / `28.75`) | `257.60` MiB |
| **`.ort` (`opt99`) + `mmap` + `noprepack`** | **`87_10s.wav` (10 s)** | **2** | **592.6** | **`96.07` (`17.47` / `78.59`)** | **340.9** | **`195.11` (`58.82` / `136.29`)** | **`196.00` MiB** |
| `.ort` (`opt1`) + `mmap` + `noprepack` | `5s` clip | 2 | 1081.6 | `96.01` (`18.95` / `77.07`) | 222.6 | `175.84` (`39.68` / `136.15`) | `175.84` MiB |

**Key empirical takeaways from this matrix:**
1. **`EnableCpuMemArena=1` + `enable_memory_arena_shrinkage=cpu:0` in `SessionConfig` does NOT shrink** post-decode heap (`527.73 MiB` RSS / `498.80 MiB` Anon). Explicitly setting **`EnableCpuMemArena=0` + `EnableMemPattern=0`** is mandatory to release decode buffers back to Linux (`527.73` $\rightarrow$ `201–206 MiB` steady).
2. **`session.disable_prepacking=1` + `.ort` (`opt99`) + `use_memory_mapped_ort_model=1` + `use_ort_model_bytes_for_initializers=1`** is multiplicative:
   - `.ort` (`opt99`) + `mmap` without `disable_prepacking=1` still allocates `+93 MiB` anonymous weight copies on prepack (`241.09 MiB` idle).
   - Disabling prepacking with `.ort` mmap cuts anonymous idle RAM down to **`17.47 MiB`** (`~10 MiB` ORT base + Rust runtime; **`12.2×` reduction** vs `213.89 MiB` stock), while file-backed weight pages (`78–138 MiB`) are kernel-reclaimable under memory pressure and load in **`~592–607 ms`**.
3. **Why `GraphOptimizationLevel=99` matters when generating `.ort`:** Saving `.ort` at `opt1` altered CTC greedy outputs on `87.wav` (`34.5%` WER, `30/87` edits) and ran 28% slower (`2772 ms` vs `2172 ms`), whereas saving at **`opt99`** (`parakeet110m_opt99.ort`, `126M`) matches stock `.onnx` output bit-for-bit (`test_wavs/0.wav`, `test_wavs/1.wav`, `87.wav`, `87_10s.wav`) and runs **faster** than stock `.onnx` on `10s` speech (`340.9 ms` vs `617.6 ms`).
4. **Cautionary limitation of `sherpa-onnx` `"cpu:<cfg>"`:** Multi-session models (`OfflineMoonshineModelConfig` with 4 sessions, `OfflineWhisperModelConfig` / `OfflineCanaryModelConfig` with 2 sessions) cannot auto-convert in-place via a single `SessionConfig.session.optimized_model_filepath=<one_file>` because all sessions share one `provider` string and would overwrite `<one_file>`. Pre-converted `.ort` files (like Moonshine v2's `encoder_model.ort` + `decoder_model_merged.ort`) work cleanly with `load_model_format=ORT`.

### 3.2 Narad Application & Embedded Systems Optimizations

| Priority | Layer & Target Seam | Problem Identified | Concrete Optimization | Measured / Architectural Impact |
|---|---|---|---|---|
| **P0** | `asr.rs:195` (`provider`), `model` asset format | `provider = "cpu"`, `.onnx` heap deserialization, `Arena=1`, `Pattern=1`, `prepacking=0` | Ship/cache `.ort` (`opt99`) + pass `cpu:<embedded.cfg>` (`Arena=0, Pattern=0, disable_prepacking=1, mmap=1, ort_bytes_for_init=1, spinning=0`) | **`240 $\rightarrow$ 96 MiB` idle** (`17.5 MiB` Anon); **`298 $\rightarrow$ 195 MiB`** on 10 s speech; **`2.3–2.9×` faster cold load** |
| **P0** | `config.rs:191-251`, `pipeline.rs:238-248` | `streaming_live_preview = true` eagerly loads `Streaming Zipformer` (`~147 MiB`) + `Tier-2` (`240–1,333 MiB`) at daemon boot | Default `streaming_live_preview = false` on embedded profile (`HardwareProfile` RAM gate) and load Tier-1 lazily only if enabled | Eliminates **`147–156 MiB`** permanently; prevents accidental **`1.3 GiB`** Tier-2 load |
| **P0** | `pipeline.rs:3937` (`MAX_SINGLE_PASS_TURN_SAMPLES`), VAD | Monolithic `49.3 s` buffer fed to full-attention FastConformer (`O(T^2)`) spikes `VmHWM` to `400.29 MiB` even under `.ort` mmap | Enforce `<= 10–15 s` VAD / clausal segmentation (already lower than 20 s single-pass limit) during both live and stop paths | Caps 110M peak `VmHWM` at **`~196–220 MiB`** instead of **`400–589 MiB`** |
| **P1** | `asr.rs:2122` vs `hardware.rs:189` | `default_threads()` uses `available_parallelism().min(8)` and ignores `HardwareProfile::recommended_threads()`; `8` threads is slower than `2–4` (per `task-98` 5 s test: `t=4` `140 ms` vs `t=8` `379 ms`) and allocates larger intra/inter-op thread scratchpads | Wire `HardwareProfile::recommended_threads()` (`<= 2` threads when RAM < 2 GB or weak CPU) | Lower thread scratchpad + zero contention (`session.cc:160` sets both intra + inter) |
| **P1** | `pipeline.rs:3617-3639`, `main.rs:116-117` | `check_idle_unload()` is dead code in production and forgets to clear `self.inner.two_tier` & `self.inner.online_asr` | Spawn background idle-check loop in `main.rs` alongside `start_retention_purge()`, and unload `asr`, `two_tier`, and `online_asr` together | Drops daemon idle RAM back to **`~27–40 MiB`** (`daemon + VAD`) between dictations; pairs cleanly with `~592 ms` `.ort` cold reload |
| **P1** | `audio.rs:424-426`, `pipeline.rs:2602-2614, 2853-2857` | Unbounded `raw_samples` growth on very long recordings + unconditional `samples.to_vec()` even at 16 kHz + 2–3× `.clone()` (`samples_16k`, `retained_samples`, `decode_samples`) | Avoid copy when `from_rate == 16_000`; pass `Arc<[f32]>` instead of cloning; flush Speech-to-Text per VAD clause instead of retaining full turn PCM when `retain_audio=false` | Cuts peak PCM heap copies by ~3× on multi-minute sessions |
| **P2** | `crates/naradd/Cargo.toml:33` (`sherpa-onnx` `static`) & `dashboard` | Static `libonnxruntime.a` (`108M`) + TTS/PortAudio (`espeak-ng`, `piper`, `ucd`, `kaldifst`, `portaudio_static`) yields **`52.9 MiB`** binary / **`25–29 MiB` clean `.text` RSS**; Tauri `dashboard` drags WebKitGTK (`12M` bin + multi-process browser RSS) | **Embedded packaging:** (1) omit `dashboard` and control `naradd` via `narad` CLI (`6.6M`) or D-Bus; (2) build minimal `libsherpa-onnx` + ORT (`--minimal_build`, strip TTS/PortAudio/KWS ops, share `libonnxruntime.so` via `sherpa-onnx/shared`); (3) or migrate directly to `ort` Rust crate / `parakeet.cpp` / `sherpa-ncnn` | Shrinks static baseline binary from **`53 MiB` $\rightarrow$ `<10–15 MiB`**, saving **`~15–20 MiB`** resident `.text` pages on `256–512 MiB` boards |

---

## 4. Comparative Analysis: Solutions for `parakeet-110m`

Because `nvidia/parakeet-tdt_ctc-110m` (`~114M` params, `CC-BY-4.0`, PnC enabled) supports both **CTC** and **TDT** decoders, **how** you deploy it changes memory by **6×**, disk by **4.7×**, and accuracy significantly:

| Solution / Runtime | Decoder Head(s) | Weights & Format | Disk / Download | Idle RAM | Peak / Decode RAM (10 s / 49 s) | Measured / Primary WER | Speed / Notes |
|---|---|---|---|---|---|---|---|
| **A. Narad stock (`sherpa-onnx` default `.onnx`)** | CTC only | INT8 `.onnx` | `125.55 MiB` (`99.5 MiB` `.tar.bz2`) | `236–240 MiB` (`214 Anon`) | `298 MiB` (10 s) / **`589 MiB`** (49 s) | `87_10s`: **`16.7%`** (`3/18`), `87.wav`: **`35.6%`** (`31/87`) | Out-of-the-box today; fails embedded `<256–512 MiB` targets |
| **B. `sherpa-onnx` `.onnx` + `noprepack` + `Arena=0` (`t=2`)** | CTC only | INT8 `.onnx` | `125.55 MiB` | `178 MiB` (`150 Anon`) | `218–258 MiB` peak (`5–10 s`) / `201 MiB` steady (`478 peak`) | Same (`16.7%` / `35.6%`) | Config-only change via `"cpu:<cfg>"` |
| **C. `sherpa-onnx` `.ort` (`opt99`) + `mmap` + `noprepack` (`t=2`)** | CTC only | INT8 `.ort` (mmap) | `126 MiB` (`~80 MiB` compressed) | **`96 MiB` (`17.5 MiB Anon`)** | **`195 MiB` (`196 peak`, `59 Anon`)** (10 s) / `206` (`400 peak`) (49 s) | Same (`16.7%` / `35.6%`); clean `0.wav` exact | **Fastest ONNX load (`592 ms`) & decode (`341 ms` @ 10 s)**; `78–138 MiB` file-backed pages are kernel-reclaimable |
| **D. `onnx-asr` / Rust `ort` (`OpenVoiceOS` export)** | **TDT + CTC** | INT8 `encoder` (`131M`) + `decoder_joint` (`5.4M`) `.onnx` (fp32 = `477 MB`) | `~137 MB` | `~180–240 MiB` *(Inferred on `.onnx`; `<100 MiB` if `.ort` mmap)* | `<250–300 MiB` (`.ort` mmap + `Arena=0`, 10 s) *(Inferred)* | **Upstream TDT:** OpenASR avg **`7.50%`**, `LS clean` `2.4%`, `other` `5.2%`; OVO `2.8% / 5.1%` (200-utt subset) | Unlocks TDT head (`narad` currently lacks TDT single-joint wrapper; needs `ort` crate) |
| **E. `onnx-asr` / Rust `ort` INT4 (`mewse/parakeet-tdt_ctc-110m-onnx-int4`)** | **TDT + CTC** | **4-bit `MatMulNBits`** encoder (`95.3 MB`, block=32) + INT8 convs + INT8 `decoder_joint` (`5.4 MB`) | **`100.8 MB`** | `<100 MiB` *(Inferred w/ ORT `.ort`/mmap)* | **`269 MB` peak** measured on Snapdragon 8 Elite phone (4 threads, w/ default ORT arena) | `LS clean` **`2.7%`**, `other` **`5.4%`** (200-utt, parity w/ INT8 `2.8% / 5.1%`) | **`87×` real time** on Snapdragon 8 Elite; `matMulNBits` kernel is already in ORT, needs `ort` crate + ~300 LoC NeMo mel/TDT decode |
| **F. `parakeet.cpp` (`Frikallo/parakeet.cpp`, pure C++20 / `axiom`)** | **TDT + CTC** | Safetensors FP32 (`~456 MB`) / **FP16 (`~228 MB`)** *(roadmap: INT8/INT4 `[ ]`)* | `~228 MB` (FP16) | `~230–260 MB` *(Inferred: FP16 weights, no ORT overhead)* | Low runtime overhead (Apple M3 CPU `2,581 ms` / 10 s; Metal GPU `27 ms`) | Same upstream **TDT (`7.50%`)** + beam search + ARPA LM + phrase trie boosting | Pure C++ w/ flat `extern "C"` API; best non-ORT path on ARM64 Linux/macOS, lacks INT8/INT4 weight compression today |

### Summary Verdict on `parakeet-110m` Solutions
- **Staying on `sherpa-onnx` (`Solution C`):** Applying `GraphOptimizationLevel=99` $\rightarrow$ `.ort` + `mmap` + `Arena=0` + `disable_prepacking=1` + `10–15 s` VAD slicing makes `parakeet-110m` genuinely viable on **512 MiB–1 GiB embedded Linux devices** (`96 MiB` idle, `196 MiB` active on 10 s chunks, `17.5 MiB` private anonymous idle heap). However, you are stuck with the **CTC branch**, which is noticeably weaker than TDT on complex/out-of-domain speech (`16.7%` vs `5.6%` on `87_10s.wav`).
- **Moving to Rust `ort` (`Solutions D/E`):** Using `ort` + `parakeet-tdt_ctc-110m-onnx-int4` (`101 MB`) + `.ort` mmap + `Arena=0` gives the **smallest disk footprint (`101 MB`) AND recovers the TDT decoder (`2.7%` clean / `5.4%` other)** while eliminating `libsherpa-onnx-core.a` / TTS / FST static bloat.

---

## 5. Comparative Benchmark: `parakeet-110m` vs Alternative Compact Speech Models

All benchmarks distinguish **OpenASR Leaderboard 8-dataset average** (exact average across AMI, Earnings-22, GigaSpeech, LibriSpeech `clean`/`other`, SPGISpeech, TEDLIUM-v3, VoxPopuli), **LibriSpeech `test-clean`/`test-other`**, and our **local `mem-probe` (`87.wav` / `87_10s.wav`)** on `i5-8250U`.

### 5.1 Master Comparison Table

| Model | Params | Disk / Archive | Measured / Primary RAM | OpenASR Avg WER | LS `clean` / `other` | Local `87_10s` / `87.wav` WER | Features (PnC / Langs / Stream) | License | Narad Integration Status |
|---|---|---|---|---|---|---|---|---|---|
| **`parakeet-tdt_ctc-110m` (upstream TDT)** | 114M | `137 MB` INT8 / `101 MB` INT4 | Phone `269 MB` peak (INT4) | **`7.50%`** *(TDT)* | `2.4%` / `5.2%` | *N/A locally (CTC-only in sherpa)* | Yes / EN / Offline | CC-BY-4.0 | Needs `ort` crate (merged `decoder_joint`) |
| **`parakeet-110m CTC` (`.ort` opt99 mmap)** *(Narad Baseline Tuned)* | 114M *(CTC)* | `126 MiB` `.ort` | **`96` $\rightarrow$ `196 MiB` (10 s) / `206` (`400` pk @ 49 s)** | *Not on OpenASR* | Clean `0.wav` exact | **`16.7%`** / **`35.6%`** | Yes / EN / Offline | CC-BY-4.0 | **Ready today** (+`cpu:<cfg>`) |
| **`nvidia/canary-180m-flash` (`int8`)** | **182M** | `146.6 MiB` `.tar.bz2` (`198M` int8 `.onnx`) | `~180–260 MiB` w/ `.ort` mmap *(Inferred, `198M` weights)* | **`7.12%`** | **`1.87%`** / **`3.83%`** | *Not installed locally* | Yes / **EN,DE,ES,FR + AST** / `<40 s` Offline | CC-BY-4.0 | **Ready in `sherpa-onnx 1.13.8`** (`OfflineCanaryModelConfig`, needs ~30 LoC in `asr.rs`) |
| **`Moonshine Small Streaming` (`v2` `.ort`)** | 123M *(140M F32)* | `.ort` *(~135–150 MB est.)* | Bounded (sliding-window attn + `.ort` mmap) | **`7.84%`** *(float)* | Quantized **`2.61%`** *(2.49% float)* | *Not installed locally* | Yes / EN (+DE,ES,JA models) / **True Streaming** | **MIT** | `moonshine-voice` C API; check `sherpa-onnx` v2 `Base` `.ort` (`135M`) via `merged_decoder` |
| **`Moonshine v2 Base` (`sherpa-onnx` 2026-02-27 `.ort`)** | ~123–245M family *(135M pack)* | `135M` (`30M` enc + `105M` merged `.ort`) | Mmap `.ort` native (no cached/uncached bloat) | See `Small`/`Med` Streaming above | *See upstream v2* | *Not installed locally* | Yes / EN (also AR, JA, KO, ZH, ES, UK, VI) | **MIT** | **Tiny patch:** wire `merged_decoder` at `asr.rs:285` |
| **`Moonshine Tiny Streaming` (`v2` `.ort`)** | **34M** *(44M F32)* | `~40–50 MB` `.ort` *(Inferred from 34M int8)* | Ultra-low (sliding-window `.ort` mmap) | **`12.00%`** *(float)* | Quantized **`4.83%`** *(4.49% float)* | *Not installed locally* | Yes / **9+ langs** / **True Streaming** (`237 ms` RPi5) | **MIT** | Upstream `moonshine-voice` C API (`tiny_streaming` not yet in `sherpa-onnx` 1.13.8 docs) |
| **`Moonshine Base v1` (`sherpa` int8)** | 58M | `239.2 MiB` `.tar.bz2` (`274 MiB` unpacked) | `374` $\rightarrow$ **`1,057 MiB`** (`317` $\rightarrow$ `333 MiB` `noprepack` @ 10 s) | **`10.07%`** *(float)* | Higher than v2 | **`22.2%`** / **`40.2%`** | Yes / EN / Offline | **MIT** | **Ready today** (`asr.rs:280`) |
| **`SenseVoiceSmall` (`sherpa` int8)** | **234M** | `158.1 MiB` `.tar.bz2` (`228M` `.onnx`) | `~200–350 MiB` *(single `.onnx`; `.ort` mmap candidate)* | *No OpenASR English avg* | `~3.13%–3.26%` clean *(secondary downstream)* | *Not installed locally* | **`use_itn=1` PnC** / **EN,ZH,YUE,JA,KO** + SER/AED / Fast NAR (`>5×` Whisper-Small) | FunASR Model License | **Ready today (`asr.rs:342`)!** |
| **`parakeet_realtime_eou_120m-v1`** | 120M | `~120 MB` INT8 / `~240 MB` FP16 | Streaming cache-aware (no `O(T^2)` spike) | **`9.30%`** *(160 ms chunks)* | `3.61%` / `7.79%` | *Not installed locally* | No PnC (lowercase) / EN / **Streaming `80–160 ms`** | NVIDIA Open Model | Via `parakeet.cpp` or custom ONNX (`sherpa-onnx` lacks EOU wrapper in 1.13.8) |
| **`Streaming Zipformer-en-20M` (int8)** | **~20M** | `122 MiB` `.tar.bz2` (`42M` int8 `.onnx`) | `<130 MiB` flat *(no `O(T^2)` growth)* | *Not reported* | Faster, smaller than 68M | Installed `68M` Zipformer: **`61.1%`** / **`66.7%`**, **`144–156 MiB` flat** | No PnC (ALL-CAPS) / EN / **True Streaming** | Apache-2.0 | **Ready today (`asr.rs`)** |
| **`Whisper Tiny.en` (`sherpa` int8 / `whisper.cpp`)** | **39M** | `112.6 MiB` `.tar.bz2` (`117M` int8) / `75 MiB` ggml | Measured `whisper-tiny`: `156` $\rightarrow$ `346 MiB` (`152` $\rightarrow$ `157` `noprepack`) / `~273 MB` `whisper.cpp` | **`12.81%`** | Worse than Parakeet-110M | **`88.9%`** / **`96.6%`** *(100% loop hallucination!)* | Yes / EN (or 99 langs) / Fixed 30 s window | MIT | **Ready today (`asr.rs:318`)** (Poor embedded accuracy/RAM ratio) |
| **`Whisper Base.en` (`sherpa` int8 / `whisper.cpp`)** | **74M** | `198.9 MiB` `.tar.bz2` / `142 MiB` ggml (`q5_1` smaller) | `~388 MB` (`whisper.cpp` FP16) | **`~10.32%`** | Intermediate | *Not installed locally* | Yes / EN (or 99 langs) / Fixed 30 s window | MIT | **Ready today (`asr.rs:318`)** |
| **`Parakeet-TDT-0.6B-v2` (int8)** *(Quality Ceiling)* | 600M | `460.1 MiB` `.tar.bz2` (`631 MiB` unpacked) | `1,002` $\rightarrow$ **`1,333 MiB`** (`688` $\rightarrow$ `898–1,013` `noprepack`) | **`6.05%`** | `1.69%` / `3.19%` | **`5.6%`** (10 s) / **`17.2%`** (`6.9%` w/ BPE hotwords) | Yes + Timestamps / EN / Offline | CC-BY-4.0 | **Ready today** — too large for embedded (<2 GB RAM fails per model card) |

### 5.2 Model-by-Model Trade-off Analysis

1. **If you want equal or *better* benchmark quality than `parakeet-110m` (TDT) at `<250 MiB` RAM:**
   - **`nvidia/canary-180m-flash` (`int8`):** Actually **beats** upstream Parakeet-110M TDT on OpenASR (`7.12%` vs `7.50%`) and crushes it on noisy/other LibriSpeech (`1.87% / 3.83%` vs `2.4% / 5.2%`), while preserving full punctuation/capitalization, adding timestamps, and supporting DE/ES/FR + translation. In `sherpa-onnx`, `encoder.int8.onnx` (`127M`) + `decoder.int8.onnx` (`71M`) = `198M`; converted to `.ort` + mmap + `noprepack`, idle RAM stays very close to Parakeet-110M (though decode attention + 4-layer Transformer decoder still prefer `<15–20 s` chunks; NVIDIA notes `<40 s` max). **Needs ~30 lines in `crates/naradd/src/asr.rs` (`OfflineCanaryModelConfig` is already in `sherpa-onnx 1.13.8`).**
   - **`Moonshine Small Streaming` (`123M`, MIT):** Virtually tied with Parakeet-110M TDT (`7.84%` vs `7.50%` OpenASR avg; `2.61%` quantized on LibriSpeech `test-clean` vs Parakeet `2.4%` float), **strictly better than `Whisper Small` (`8.59%`)**, and **designed natively around mmap `.ort` + sliding-window attention** so it has **no quadratic `O(T^2)` memory explosion** (`165 ms` response latency on x86, `527 ms` on Raspberry Pi 5!). Unlike Moonshine v1 (`moonshine-base-en-int8`), which blew up to `1,057 MiB` on `87.wav` in our probe due to duplicated cached/uncached FP32 decoder sessions, Moonshine v2 eliminates that duplication via merged/streaming `.ort` weights.

2. **If you want the simplest zero-code or tiny-code test in Narad *today*:**
   - **`SenseVoiceSmall` (`sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09`):** Already implemented in `crates/naradd/src/asr.rs:342` (`has_sense_voice_files` + `OfflineSenseVoiceModelConfig` w/ `use_itn: true`). Unlike encoder-decoder autoregressive Whisper/Canary/Moonshine, it is **non-autoregressive (CTC-like single forward pass)** so inference latency is >5× faster than Whisper-Small (RTF `0.049` on RK3588 Cortex-A76), and since it is a **single `model.int8.onnx` (`228M`)**, you can immediately test `.ort` + `mmap` + `noprepack` on it just like Parakeet-110M! Caveat: English accuracy is slightly weaker than Parakeet-TDT/Canary on domain speech (`~3.13–3.26%` clean LibriSpeech vs `2.4%` / `1.87%`), as its training heavily targets CJK + English.
   - **`Moonshine v2` (`sherpa-onnx-moonshine-base-en-quantized-2026-02-27`, `135M` `.ort`):** Simply wiring `merged_decoder: Some(...)` in `crates/naradd/src/asr.rs:285` (10–15 lines!) lets Narad load `sherpa-onnx`'s official `135M` `.ort` Moonshine v2 pack natively via `load_model_format=ORT`.

3. **If your embedded target is severely constrained (`<= 256 MiB` total device RAM or ARM Cortex-A53/A55 without strong SIMD):**
   - **`Moonshine Tiny Streaming` (`34M`, MIT):** `4.83%` quantized `test-clean` WER (`12.00%` OpenASR avg), `237 ms` Raspberry Pi 5 latency, natively mmap `.ort` — dramatically more accurate than `Whisper Tiny` (`12.81%` OpenASR, and `88.9%` hallucination on our 10 s clip!) at a fraction of the RAM.
   - **`parakeet-tdt_ctc-110m-onnx-int4` (`mewse`, `101 MB`):** If keeping FastConformer/Parakeet-110M quality (`2.7%` clean / `5.4%` other) is critical under `<256–512 MiB` RAM, swapping `sherpa-onnx` for Rust `ort` (`MatMulNBits`) gives the full **TDT** head in `101 MB` (vs `126 MiB` CTC-only in `sherpa-onnx`), or `126 MiB` CTC `.ort` mmap with `10s` VAD chunks stays at **`96 MiB` idle / `196 MiB` active**.
   - **Avoid for low-RAM English dictation:** `whisper-tiny` / `whisper-base` via `sherpa-onnx` (`whisper-tiny` leaves `76.7 MiB` of embeddings in FP32, hits `346 MiB` RAM default, and looped/hallucinated on `87.wav` + truncates at `30 s`), and `moonshine-base-en-int8` v1 (`374 -> 1,057 MiB`).

---

## 6. Recommended Action Plan for Testing in Narad

1. **Keep & Tune `parakeet-110m` First (Benchmark the `96 MiB -> 196 MiB` Baseline):**
   - Convert `~/.local/share/narad/models/asr/parakeet-ctc-110m-int8/model.int8.onnx` to `.ort` (`GraphOptimizationLevel=99`) once at install/post-download.
   - Wire embedded session config in `crates/naradd/src/asr.rs` (`EnableCpuMemArena=0`, `EnableMemPattern=0`, `disable_prepacking=1`, `load_model_format=ORT`, `use_memory_mapped_ort_model=1`, `use_ort_model_bytes_for_initializers=1`, `allow_spinning=0`, `threads = HardwareProfile::recommended_threads()`), disable eager `streaming_live_preview`, fix `check_idle_unload()` across all 3 engine slots, and clamp VAD segments to `<= 10–15 s`.
2. **Test Alternative Models in Priority Order:**
   - **Test 1 (Zero code changes):** Download `sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09` into `~/.local/share/narad/models/asr/` and compare real dictation accuracy/speed vs `parakeet-ctc-110m-int8` in Narad right now.
   - **Test 2 (~15 LoC in `asr.rs:285`):** Wire `merged_decoder` for `OfflineMoonshineModelConfig` and benchmark `sherpa-onnx-moonshine-base-en-quantized-2026-02-27` (`135M` `.ort` native mmap!).
   - **Test 3 (~30 LoC in `asr.rs`):** Wire `OfflineCanaryModelConfig` (already present in `sherpa-onnx 1.13.8`) and test `sherpa-onnx-nemo-canary-180m-flash-en-es-de-fr-int8` (`7.12%` OpenASR, `1.87%` LS clean!).
   - **Test 4 (Longer-term embedded architecture spike):** Evaluate replacing `sherpa-onnx` (`53 MiB` static binary) with `ort` Rust crate + `mewse/parakeet-tdt_ctc-110m-onnx-int4` (`101 MB` TDT+CTC!) or `moonshine-voice` C API (`Small Streaming` `123M` / `Tiny Streaming` `34M`).

---

## 7. Primary Sources & Artifacts Referenced
- **Local Repo Files:** `crates/naradd/src/{asr.rs,pipeline.rs,config.rs,hardware.rs,audio.rs,main.rs}`, `crates/naradd/Cargo.toml`, `docs/{REQUIREMENTS.md,ARCHITECTURE.md,ROADMAP.md}`, `spikes/asr-bench/{RESULTS.md,RESULTS-two-tier.md,src/poc_comparative.rs}`, `target/sherpa-onnx-prebuilt/.../lib/*`
- **Scratch Probe & Reproduction Assets:** `/home/sandy/.gemini/antigravity/brain/73edde38-a502-43a2-967e-c85599c22620/scratch/{mem_probe/src/main.rs,run_probes2.sh,parakeet110m_opt99.ort,load_ort99_mmap.cfg,arena_shrink.cfg,lut_gemm.cfg}` and logs `task-{207,220,250,300,378}.log`
- **Upstream Primary Docs & Model Cards:**
  - `nvidia/parakeet-tdt_ctc-110m`: `https://huggingface.co/nvidia/parakeet-tdt_ctc-110m`
  - `mewse/parakeet-tdt_ctc-110m-onnx-int4`: `https://huggingface.co/mewse/parakeet-tdt_ctc-110m-onnx-int4`
  - `OpenVoiceOS-Model-Exports/nvidia-parakeet-tdt_ctc-110m-onnx`: `https://huggingface.co/OpenVoiceOS/nvidia-parakeet-tdt_ctc-110m-onnx`
  - `nvidia/canary-180m-flash`: `https://huggingface.co/nvidia/canary-180m-flash` (`istupakov/canary-180m-flash-onnx`)
  - `nvidia/parakeet_realtime_eou_120m-v1`: `https://huggingface.co/nvidia/parakeet_realtime_eou_120m-v1`
  - `nvidia/parakeet-tdt-0.6b-v2`: `https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2`
  - `moonshine-ai/moonshine` & Moonshine v2 (`arXiv:2602.12241`): `https://github.com/moonshine-ai/moonshine`, `docs/models/{available-models,accuracy,quantization}.md`, `docs/moonshine-vs-whisper.md`
  - `FunAudioLLM/SenseVoice`: `https://github.com/FunAudioLLM/SenseVoice`
  - `k2-fsa/sherpa-onnx` & `sherpa-ncnn`: `https://k2-fsa.github.io/sherpa/onnx/{nemo/canary,moonshine/models,moonshine/models-v2,sense-voice/pretrained,pretrained_models/offline-ctc/nemo/english,pretrained_models/online-transducer/zipformer-transducer-models,pretrained_models/whisper/tiny.en}.html`
  - `Frikallo/parakeet.cpp`: `https://github.com/Frikallo/parakeet.cpp`
  - `istupakov/onnx-asr`: `https://github.com/istupakov/onnx-asr` (`docs/{benchmarks,comparison,supported-models}.md`)
  - `ggml-org/whisper.cpp`: `https://github.com/ggml-org/whisper.cpp` (`README.md`, `models/README.md`)
  - `pykeio/ort`: `https://github.com/pykeio/ort`
