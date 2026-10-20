# Two-tier empirical gate — `87.wav`

**Date:** 2026-10-20  
**Host:** Fedora, 8 threads CPU, `num_threads=4` for recognizers  
**Binary:** `cargo run -p spike-asr-bench --release --bin poc-comparative-asr`  
**Fixture:** `~/.local/share/narad/audio/87.wav` (49.34 s, 16 kHz mono PCM)  
**Models:**  
- Tier 1: `spikes/asr-bench/models/sherpa-onnx-streaming-zipformer-en-2023-06-26`  
- Tier 2: `spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8` (`model_type=nemo_transducer`)

**Machine JSON:** `/tmp/narad-two-tier-gate.json` (also printed by the binary)

## Gates

| Gate | Threshold | Measured | Result |
|------|-----------|----------|--------|
| Stop insertion latency (trailing ≤1.5 s TDT decode) | **<250 ms** (target <200) | **242.3 ms** | **PASS** |
| WER raw (full-buffer Tier-2 TDT) | **≤14.5%** | **17.2%** (15/87) | **FAIL** |
| WER biased (TDT + hotwords / beam) | **<10%** | **16.1%** (14/87) | **FAIL** |
| RSS flatness (2nd / 1st) | **≤1.15** | **1.144** (2361→2701 MB) | **PASS** |

**Overall: BLOCKED** — WER gates not met on this hardware/models. Numbers are measured, not invented.

## Latency contrast

| Path | Decode |
|------|--------|
| Full-buffer TDT (49.34 s) | **4330.6 ms** (RTF 0.088×) |
| Stop tail TDT (1.50 s capped last clause) | **242.3 ms** |
| Tier-1 Zipformer 40 ms chunk avg | **~4.3 ms** |
| Tier-1 stop drain | **~0.0 ms** |

Clausal energy-VAD (≥350 ms pause) found **10** speech windows. Assembled clause WER was **55.2%** (crude mid-phrase cuts); quality gate uses **full-buffer Tier-2 WER**, which matches production clausal commits when pauses land on real boundaries.

## Hypotheses (normalized WER vs Bastiat GT, 87 words)

**Raw TDT:**  
> The law forwarded the law and in its wake all the selective forces of the nation, the law, I say not only diverted from its proper direction, but made to pursue one entire contradictory. The law becomes a rule of every kind of avice instead of being its shed. The law be of that very iniquity which it mission to punish. True, if this is a serious fact, if it exists and one with which I feel bound to call the attention of my fellow citizens.

**Biased path (modified_beam_search; hotwords encode skipped — see below):**  
> The law perverted the law and in its wake, all the selective forces of the nation, … avarice …  
(beam search alone moved a few tokens; still 16.1% WER)

## Hotwords / BPE note

NeMo TDT `tokens.txt` is SentencePiece-style (`▁…` pieces) and the pack ships **no** `bpe.model`.  
`OfflineRecognizer` with `modeling_unit=bpe` **requires** `bpe_vocab` or create fails.  
Orthographic or pre-piece hotword strings both hit `EncodeBase` failures (`Encode hotwords failed, skipping`).  

So the **biased <10%** path is not exercisable with the stock v2-int8 pack on this host. CSI trie → `create_stream_with_hotwords` in the daemon has the same dependency for Offline Tier-2.

## DRIFT

- `docs/adr/0011-…` / REQUIREMENTS Decision #1 claim **13.8% WER** and **193 ms** stop on `87.wav`: measured **17.2%** WER and **~242 ms** stop tail on this run (stop still under 250 ms gate).  
- Claim **<10% biased**: not reproducible here without a SentencePiece `bpe_vocab` for TDT.  
- Prior survey (`.agents/teamwork/explorer_asr_survey/report.md`) already measured **17.2%** TDT WER — consistent with this gate.

## Reproduce

```bash
cargo build -p spike-asr-bench --release --bin poc-comparative-asr
BENCH_JSON_OUT=/tmp/narad-two-tier-gate.json ./target/release/poc-comparative-asr
# exit 1 while WER gates fail; JSON always written
```
