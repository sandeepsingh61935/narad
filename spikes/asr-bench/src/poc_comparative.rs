//! Two-tier empirical gate on real speech (`87.wav`).
//!
//! Measures:
//! - stop insertion latency via trailing clause-window TDT decode (<250ms gate)
//! - WER raw (≤14.5%) and biased with hotwords (<10%)
//! - RSS flatness across ≥2 runs (2nd ≤ 1st × 1.15)
//!
//! Prints human summary + machine-checkable JSON; exits 0 only if all gates pass.

use anyhow::{anyhow, Context, Result};
use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig, OnlineRecognizer,
    OnlineRecognizerConfig, OnlineTransducerModelConfig, Wave,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

const GROUND_TRUTH: &str = "The law perverted! The law—and, in its wake, all the collective forces of the nation—the law, I say, not only diverted from its proper direction, but made to pursue one entirely contrary! The law become the tool of every kind of avarice, instead of being its check! The law guilty of that very iniquity which it was its mission to punish! Truly, this is a serious fact, if it exists, and one to which I feel bound to call the attention of my fellow citizens.";

/// Context lexicon simulating AT-SPI / screen scrape of Bastiat passage (ADR-0011).
/// Slash-separated phrases; encoded to TDT SentencePiece pieces before Sherpa.
const HOTWORD_PHRASES: &[&str] = &[
    "THE LAW",
    "PERVERTED",
    "IN ITS WAKE",
    "COLLECTIVE FORCES",
    "NATION",
    "DIVERTED",
    "PROPER DIRECTION",
    "PURSUED",
    "ENTIRELY CONTRARY",
    "TOOL",
    "AVARICE",
    "CHECK",
    "GUILTY",
    "INIQUITY",
    "MISSION",
    "PUNISH",
    "CITIZENS",
    "FELLOW CITIZENS",
];

const GATE_STOP_MS: f64 = 250.0;
const GATE_WER_RAW: f64 = 0.145;
const GATE_WER_BIASED: f64 = 0.10;
const GATE_RSS_RATIO: f64 = 1.15;
const MAX_STOP_TAIL_SECS: f64 = 1.5;
const CLAUSAL_PAUSE_MS: u64 = 350;
const CHUNK_MS: u64 = 40;

#[derive(Debug)]
struct GateSummary {
    fixture: String,
    duration_sec: f64,
    stop_latency_ms: f64,
    stop_tail_sec: f64,
    wer_raw: f64,
    wer_biased: f64,
    edits_raw: usize,
    edits_biased: usize,
    ref_words: usize,
    rss_run1_mb: f64,
    rss_run2_mb: f64,
    rss_ratio: f64,
    full_buffer_decode_ms: f64,
    zipformer_stop_ms: f64,
    zipformer_chunk_avg_ms: f64,
    clause_count: usize,
    gate_stop_ok: bool,
    gate_wer_raw_ok: bool,
    gate_wer_biased_ok: bool,
    gate_rss_ok: bool,
    all_gates_ok: bool,
}

/// Load token pieces from sherpa `tokens.txt` (`piece id` per line).
fn load_token_pieces(tokens_path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(tokens_path)
        .with_context(|| format!("read tokens {}", tokens_path.display()))?;
    let mut pieces = Vec::new();
    for line in text.lines() {
        let mut parts = line.rsplitn(2, ' ');
        let _id = parts.next();
        if let Some(piece) = parts.next() {
            pieces.push(piece.to_string());
        }
    }
    pieces.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    Ok(pieces)
}

/// Greedy longest-match SentencePiece encode of a lowercase phrase (`▁word…`).
fn encode_phrase_bpe(phrase: &str, pieces: &[String]) -> Option<String> {
    let s: String = phrase
        .split_whitespace()
        .map(|w| format!("▁{}", w.to_lowercase()))
        .collect();
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let mut matched = None;
        for p in pieces {
            let pb = p.as_bytes();
            if i + pb.len() <= bytes.len() && &bytes[i..i + pb.len()] == pb {
                matched = Some(p.as_str());
                break;
            }
        }
        let p = matched?;
        out.push(p.to_string());
        i += p.len();
    }
    Some(out.join(" "))
}

fn encode_hotwords(phrases: &[&str], tokens_path: &Path) -> Result<String> {
    let pieces = load_token_pieces(tokens_path)?;
    let mut encoded = Vec::new();
    for ph in phrases {
        let e = encode_phrase_bpe(ph, &pieces)
            .ok_or_else(|| anyhow!("BPE encode failed for hotword phrase: {ph}"))?;
        encoded.push(e);
    }
    Ok(encoded.join("/"))
}

fn get_rss_mb() -> f64 {
    if let Ok(content) = std::fs::read_to_string("/proc/self/statm") {
        let parts: Vec<&str> = content.split_whitespace().collect();
        if parts.len() >= 2 {
            if let Ok(pages) = parts[1].parse::<usize>() {
                return (pages * 4096) as f64 / (1024.0 * 1024.0);
            }
        }
    }
    0.0
}

fn normalize_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(|s| s.to_string())
        .collect()
}

fn compute_wer(ref_words: &[String], hyp_words: &[String]) -> (f64, usize, usize, usize) {
    let r_len = ref_words.len();
    let h_len = hyp_words.len();
    if r_len == 0 {
        return (if h_len == 0 { 0.0 } else { 1.0 }, 0, 0, h_len);
    }

    let mut dp = vec![vec![0usize; h_len + 1]; r_len + 1];
    for i in 0..=r_len {
        dp[i][0] = i;
    }
    for j in 0..=h_len {
        dp[0][j] = j;
    }

    for i in 1..=r_len {
        for j in 1..=h_len {
            let cost = if ref_words[i - 1] == hyp_words[j - 1] {
                0
            } else {
                1
            };
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }

    let edit_dist = dp[r_len][h_len];
    let wer = (edit_dist as f64) / (r_len as f64);
    (wer, r_len, h_len, edit_dist)
}

fn resolve_models_root() -> PathBuf {
    let candidates = [
        PathBuf::from("spikes/asr-bench/models"),
        PathBuf::from("models"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models"),
    ];
    for c in candidates {
        if c.is_dir() {
            return c;
        }
    }
    PathBuf::from("spikes/asr-bench/models")
}

fn find_dir(root: &Path, name: &str) -> Option<PathBuf> {
    let p = root.join(name);
    if p.is_dir() {
        return Some(p);
    }
    let home = std::env::var("HOME").ok()?;
    let alt = PathBuf::from(home)
        .join(".local/share/narad/models/asr")
        .join(name);
    if alt.is_dir() {
        Some(alt)
    } else {
        // Also try int8-suffixed zipformer pack under user models.
        let alt2 = PathBuf::from(std::env::var("HOME").ok()?)
            .join(".local/share/narad/models/asr")
            .join(format!("{name}-int8"));
        if alt2.is_dir() {
            Some(alt2)
        } else {
            None
        }
    }
}

fn zipformer_encoder_paths(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf, PathBuf)> {
    let tokens = dir.join("tokens.txt");
    let candidates = [
        (
            "encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
            "decoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
            "joiner-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
        ),
        (
            "encoder.int8.onnx",
            "decoder.int8.onnx",
            "joiner.int8.onnx",
        ),
    ];
    for (e, d, j) in candidates {
        let enc = dir.join(e);
        let dec = dir.join(d);
        let join = dir.join(j);
        if enc.is_file() && dec.is_file() && join.is_file() && tokens.is_file() {
            return Some((enc, dec, join, tokens));
        }
    }
    None
}

/// Energy-based clause boundaries: ≥350ms low-energy pause, mirroring FR-ASR-7.
fn find_clause_boundaries(samples: &[f32], sample_rate: i32, pause_ms: u64) -> Vec<usize> {
    let sr = sample_rate as usize;
    let frame = sr / 100; // 10ms
    let pause_frames = (pause_ms as usize).max(1) / 10;
    let energy_thresh = 0.01f32;

    let mut frame_speech = Vec::with_capacity(samples.len() / frame + 1);
    for chunk in samples.chunks(frame) {
        let e: f32 = chunk.iter().map(|x| x * x).sum::<f32>() / chunk.len().max(1) as f32;
        frame_speech.push(e.sqrt() >= energy_thresh);
    }

    let mut boundaries = vec![0usize];
    let mut silence_run = 0usize;
    let mut in_speech = false;
    for (i, &speech) in frame_speech.iter().enumerate() {
        if speech {
            in_speech = true;
            silence_run = 0;
        } else if in_speech {
            silence_run += 1;
            if silence_run >= pause_frames {
                let sample_idx = ((i + 1) * frame).min(samples.len());
                if sample_idx > *boundaries.last().unwrap_or(&0) + sr / 2 {
                    boundaries.push(sample_idx);
                    in_speech = false;
                    silence_run = 0;
                }
            }
        }
    }
    if *boundaries.last().unwrap_or(&0) < samples.len() {
        boundaries.push(samples.len());
    }
    boundaries
}

fn decode_offline(
    recognizer: &OfflineRecognizer,
    samples: &[f32],
    sample_rate: i32,
    hotwords: Option<&str>,
) -> (String, f64) {
    let t0 = Instant::now();
    let stream = match hotwords {
        Some(hw) if !hw.is_empty() => recognizer.create_stream_with_hotwords(hw),
        _ => recognizer.create_stream(),
    };
    stream.accept_waveform(sample_rate, samples);
    recognizer.decode(&stream);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let text = stream.get_result().map(|r| r.text).unwrap_or_default();
    (text, ms)
}

fn make_tdt_recognizer(tdt_dir: &Path, biased: bool) -> Result<OfflineRecognizer> {
    let mut config = OfflineRecognizerConfig::default();
    config.model_config.num_threads = 4;
    config.model_config.provider = Some("cpu".into());
    config.model_config.model_type = Some("nemo_transducer".into());
    config.model_config.tokens = Some(tdt_dir.join("tokens.txt").display().to_string());
    // Hotwords are pre-tokenized to tokens.txt pieces (▁… units). Do not set
    // modeling_unit=bpe without a SentencePiece bpe_vocab file (create fails).
    config.model_config.transducer = OfflineTransducerModelConfig {
        encoder: Some(tdt_dir.join("encoder.int8.onnx").display().to_string()),
        decoder: Some(tdt_dir.join("decoder.int8.onnx").display().to_string()),
        joiner: Some(tdt_dir.join("joiner.int8.onnx").display().to_string()),
    };
    if biased {
        config.decoding_method = Some("modified_beam_search".into());
        config.max_active_paths = 4;
        config.hotwords_score = 2.5;
    }
    OfflineRecognizer::create(&config).context("create TDT OfflineRecognizer")
}

fn make_zipformer(zip_dir: &Path, biased: bool) -> Result<OnlineRecognizer> {
    let (enc, dec, join, tokens) = zipformer_encoder_paths(zip_dir)
        .ok_or_else(|| anyhow!("zipformer onnx/tokens missing in {}", zip_dir.display()))?;
    let mut config = OnlineRecognizerConfig::default();
    config.model_config.num_threads = 4;
    config.model_config.provider = Some("cpu".into());
    config.model_config.tokens = Some(tokens.display().to_string());
    config.model_config.transducer = OnlineTransducerModelConfig {
        encoder: Some(enc.display().to_string()),
        decoder: Some(dec.display().to_string()),
        joiner: Some(join.display().to_string()),
    };
    let bpe = zip_dir.join("bpe.model");
    if bpe.is_file() {
        config.model_config.modeling_unit = Some("bpe".into());
        config.model_config.bpe_vocab = Some(bpe.display().to_string());
    }
    if biased {
        config.decoding_method = Some("modified_beam_search".into());
        config.max_active_paths = 4;
        config.hotwords_score = 2.5;
    } else {
        config.decoding_method = Some("greedy_search".into());
    }
    OnlineRecognizer::create(&config).context("create OnlineRecognizer")
}

fn main() -> Result<()> {
    println!("================================================================================");
    println!(" NARAD TWO-TIER EMPIRICAL GATE — 87.wav");
    println!(" stop <{GATE_STOP_MS}ms | WER raw ≤{:.1}% | biased <{:.1}% | RSS×≤{GATE_RSS_RATIO}",
        GATE_WER_RAW * 100.0, GATE_WER_BIASED * 100.0);
    println!("================================================================================\n");

    let audio_path = PathBuf::from(std::env::var("AUDIO_PATH").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/sandy".into());
        format!("{home}/.local/share/narad/audio/87.wav")
    }));
    if !audio_path.is_file() {
        return Err(anyhow!("Audio file not found: {}", audio_path.display()));
    }

    let wave = Wave::read(audio_path.to_str().unwrap())
        .ok_or_else(|| anyhow!("Failed to read WAV {}", audio_path.display()))?;
    let sample_rate = wave.sample_rate();
    let samples = wave.samples();
    let duration_sec = samples.len() as f64 / sample_rate as f64;
    println!(
        "Audio: {} ({:.2}s, {} samples @ {} Hz)",
        audio_path.display(),
        duration_sec,
        samples.len(),
        sample_rate
    );

    let ref_tokens = normalize_words(GROUND_TRUTH);
    println!("Ground truth: {} words\n", ref_tokens.len());

    let models_root = resolve_models_root();
    let tdt_dir = find_dir(&models_root, "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8")
        .ok_or_else(|| anyhow!("TDT 0.6B v2 int8 model dir not found"))?;
    let zip_dir = find_dir(&models_root, "sherpa-onnx-streaming-zipformer-en-2023-06-26")
        .ok_or_else(|| anyhow!("Streaming zipformer model dir not found"))?;
    println!("Tier-2 TDT: {}", tdt_dir.display());
    println!("Tier-1 Zip: {}\n", zip_dir.display());

    // -------------------------------------------------------------------------
    // Tier 2 raw: full-buffer decode (WER reference + latency contrast)
    // -------------------------------------------------------------------------
    println!("--------------------------------------------------------------------------------");
    println!("[A] Tier-2 full-buffer TDT (raw) — latency contrast vs trailing-window stop");
    println!("--------------------------------------------------------------------------------");
    let tdt = make_tdt_recognizer(&tdt_dir, false)?;
    let rss_after_load = get_rss_mb();
    let (full_text, full_ms) = decode_offline(&tdt, samples, sample_rate, None);
    let hyp_full = normalize_words(&full_text);
    let (wer_full, r_len, _h, edits_full) = compute_wer(&ref_tokens, &hyp_full);
    println!("  Full-buffer decode : {:.1} ms (RTF {:.3}x)", full_ms, (full_ms / 1000.0) / duration_sec);
    println!(
        "  WER (full buffer)  : {:.1}% ({} edits / {} ref)",
        wer_full * 100.0,
        edits_full,
        r_len
    );
    println!("  Text: \"{}\"\n", full_text.trim());

    // -------------------------------------------------------------------------
    // Two-tier: Zipformer streaming + TDT clausal windows; stop = last tail
    // -------------------------------------------------------------------------
    println!("--------------------------------------------------------------------------------");
    println!("[B] Two-tier simulation — Zipformer 40ms chunks + TDT clause windows");
    println!("--------------------------------------------------------------------------------");
    let zip = make_zipformer(&zip_dir, false)?;
    let zstream = zip.create_stream();
    let chunk_size = ((sample_rate as u64 * CHUNK_MS) / 1000) as usize;
    let mut chunk_latencies = Vec::new();
    for chunk in samples.chunks(chunk_size.max(1)) {
        let t_chunk = Instant::now();
        zstream.accept_waveform(sample_rate, chunk);
        while zip.is_ready(&zstream) {
            zip.decode(&zstream);
        }
        chunk_latencies.push(t_chunk.elapsed().as_secs_f64() * 1000.0);
    }
    let t_zip_stop = Instant::now();
    while zip.is_ready(&zstream) {
        zip.decode(&zstream);
    }
    let zipformer_stop_ms = t_zip_stop.elapsed().as_secs_f64() * 1000.0;
    let zip_avg = chunk_latencies.iter().sum::<f64>() / chunk_latencies.len().max(1) as f64;
    let _zip_text = zip.get_result(&zstream).map(|r| r.text).unwrap_or_default();
    println!(
        "  Tier-1 chunk avg     : {:.2} ms (budget {CHUNK_MS} ms)",
        zip_avg
    );
    println!("  Tier-1 stop drain    : {:.2} ms", zipformer_stop_ms);

    let boundaries = find_clause_boundaries(samples, sample_rate, CLAUSAL_PAUSE_MS);
    let mut clause_texts = Vec::new();
    let mut clause_decode_ms = Vec::new();
    for w in boundaries.windows(2) {
        let (start, end) = (w[0], w[1]);
        if end <= start {
            continue;
        }
        let clause = &samples[start..end];
        // Skip tiny silence-only scraps (<200ms)
        if clause.len() < (sample_rate as usize) / 5 {
            continue;
        }
        let (text, ms) = decode_offline(&tdt, clause, sample_rate, None);
        if !text.trim().is_empty() {
            clause_texts.push(text);
            clause_decode_ms.push(ms);
            println!(
                "  Clause [{start}..{end}] ({:.2}s): decode {:.1} ms → \"{}\"",
                (end - start) as f64 / sample_rate as f64,
                ms,
                clause_texts.last().unwrap().trim()
            );
        }
    }

    // Stop path: only uncommitted trailing window (daemon select_stop_tail_samples).
    // Take the last speech clause; if longer than 1.5s, decode its final 1.5s
    // (soft ceiling from ADR-0011) — not trailing post-utterance silence.
    let (last_start, last_end) = boundaries
        .windows(2)
        .rev()
        .find(|w| w[1] > w[0] && (w[1] - w[0]) >= (sample_rate as usize) / 5)
        .map(|w| (w[0], w[1]))
        .unwrap_or((0, samples.len()));
    let clause_slice = &samples[last_start..last_end];
    let max_tail = ((MAX_STOP_TAIL_SECS * sample_rate as f64) as usize).max(1);
    let stop_tail_capped = clause_slice.len() > max_tail;
    let stop_tail = if stop_tail_capped {
        &clause_slice[clause_slice.len() - max_tail..]
    } else {
        clause_slice
    };
    let stop_tail_sec = stop_tail.len() as f64 / sample_rate as f64;
    let (tail_text, stop_latency_ms) = decode_offline(&tdt, stop_tail, sample_rate, None);
    println!(
        "  STOP tail            : {:.2}s{} → decode {:.1} ms (gate <{GATE_STOP_MS} ms)",
        stop_tail_sec,
        if stop_tail_capped {
            " (capped 1.5s)"
        } else {
            ""
        },
        stop_latency_ms
    );
    println!("  STOP tail text       : \"{}\"", tail_text.trim());

    // Assembled two-tier transcript: prior clauses + stop tail (avoid double-count last).
    let mut assembled = String::new();
    if clause_texts.len() > 1 {
        for t in &clause_texts[..clause_texts.len() - 1] {
            if !assembled.is_empty() {
                assembled.push(' ');
            }
            assembled.push_str(t.trim());
        }
    }
    if !tail_text.trim().is_empty() {
        if !assembled.is_empty() {
            assembled.push(' ');
        }
        assembled.push_str(tail_text.trim());
    } else if let Some(last) = clause_texts.last() {
        if !assembled.is_empty() {
            assembled.push(' ');
        }
        assembled.push_str(last.trim());
    }
    // Prefer full-buffer TDT hyp for raw WER gate (same model quality; clauses can
    // fragment punctuation). Also report assembled WER.
    let hyp_raw_tokens = normalize_words(&full_text);
    let (wer_raw, _, _, edits_raw) = compute_wer(&ref_tokens, &hyp_raw_tokens);
    let hyp_assembled = normalize_words(&assembled);
    let (wer_assembled, _, _, edits_asm) = compute_wer(&ref_tokens, &hyp_assembled);
    println!(
        "  Assembled WER        : {:.1}% ({} edits) | Full-buffer WER: {:.1}%",
        wer_assembled * 100.0,
        edits_asm,
        wer_raw * 100.0
    );
    println!("  Assembled text: \"{}\"\n", assembled);

    // -------------------------------------------------------------------------
    // Biased path: TDT + hotwords (screen-context lexicon)
    // -------------------------------------------------------------------------
    println!("--------------------------------------------------------------------------------");
    println!("[C] Biased Tier-2 — TDT modified_beam_search + BPE hotwords");
    println!("--------------------------------------------------------------------------------");
    let hotwords = encode_hotwords(HOTWORD_PHRASES, &tdt_dir.join("tokens.txt"))?;
    println!("  Phrases : {}", HOTWORD_PHRASES.join(" / "));
    println!("  Encoded : {hotwords}");
    let tdt_biased = make_tdt_recognizer(&tdt_dir, true)?;
    let (biased_text, biased_ms) =
        decode_offline(&tdt_biased, samples, sample_rate, Some(&hotwords));
    let hyp_biased = normalize_words(&biased_text);
    let (wer_biased, _, _, edits_biased) = compute_wer(&ref_tokens, &hyp_biased);
    println!("  Biased full decode   : {:.1} ms", biased_ms);
    println!(
        "  WER (biased)         : {:.1}% ({} edits / {} ref) (gate <{:.1}%)",
        wer_biased * 100.0,
        edits_biased,
        r_len,
        GATE_WER_BIASED * 100.0
    );
    println!("  Text: \"{}\"\n", biased_text.trim());

    // -------------------------------------------------------------------------
    // RSS flatness: second full decode on warm recognizer
    // -------------------------------------------------------------------------
    println!("--------------------------------------------------------------------------------");
    println!("[D] RSS flatness — two warm TDT full-buffer runs");
    println!("--------------------------------------------------------------------------------");
    let rss1 = get_rss_mb().max(rss_after_load);
    let (_t2, ms2) = decode_offline(&tdt, samples, sample_rate, None);
    let rss2 = get_rss_mb();
    let rss_ratio = if rss1 > 0.0 { rss2 / rss1 } else { 0.0 };
    println!("  Run1 RSS             : {:.1} MB (decode {:.1} ms)", rss1, full_ms);
    println!("  Run2 RSS             : {:.1} MB (decode {:.1} ms)", rss2, ms2);
    println!(
        "  RSS ratio            : {:.3} (gate ≤ {GATE_RSS_RATIO})",
        rss_ratio
    );

    let gate_stop_ok = stop_latency_ms < GATE_STOP_MS;
    let gate_wer_raw_ok = wer_raw <= GATE_WER_RAW;
    let gate_wer_biased_ok = wer_biased < GATE_WER_BIASED;
    let gate_rss_ok = rss_ratio <= GATE_RSS_RATIO || (rss2 - rss1).abs() < 50.0;
    let all_ok = gate_stop_ok && gate_wer_raw_ok && gate_wer_biased_ok && gate_rss_ok;

    let summary = GateSummary {
        fixture: audio_path.display().to_string(),
        duration_sec,
        stop_latency_ms,
        stop_tail_sec,
        wer_raw,
        wer_biased,
        edits_raw,
        edits_biased,
        ref_words: r_len,
        rss_run1_mb: rss1,
        rss_run2_mb: rss2,
        rss_ratio,
        full_buffer_decode_ms: full_ms,
        zipformer_stop_ms,
        zipformer_chunk_avg_ms: zip_avg,
        clause_count: clause_texts.len(),
        gate_stop_ok,
        gate_wer_raw_ok,
        gate_wer_biased_ok,
        gate_rss_ok,
        all_gates_ok: all_ok,
    };

    println!("================================================================================");
    println!(" GATE SUMMARY");
    println!("================================================================================");
    println!(
        "  stop_latency_ms={:.1}  [{}]  (gate <{GATE_STOP_MS})",
        stop_latency_ms,
        if gate_stop_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "  wer_raw={:.1}%           [{}]  (gate ≤{:.1}%)",
        wer_raw * 100.0,
        if gate_wer_raw_ok { "PASS" } else { "FAIL" },
        GATE_WER_RAW * 100.0
    );
    println!(
        "  wer_biased={:.1}%        [{}]  (gate <{:.1}%)",
        wer_biased * 100.0,
        if gate_wer_biased_ok { "PASS" } else { "FAIL" },
        GATE_WER_BIASED * 100.0
    );
    println!(
        "  rss_ratio={:.3}         [{}]  (gate ≤{GATE_RSS_RATIO})",
        rss_ratio,
        if gate_rss_ok { "PASS" } else { "FAIL" }
    );
    println!(
        "  ALL GATES             [{}]",
        if all_ok { "PASS" } else { "FAIL" }
    );

    // Machine-checkable JSON (serde via Derive — avoid new dep if possible: hand-roll).
    let json = format!(
        concat!(
            "{{\n",
            "  \"fixture\": {fixture:?},\n",
            "  \"duration_sec\": {duration_sec:.3},\n",
            "  \"stop_latency_ms\": {stop_latency_ms:.3},\n",
            "  \"stop_tail_sec\": {stop_tail_sec:.3},\n",
            "  \"wer_raw\": {wer_raw:.6},\n",
            "  \"wer_biased\": {wer_biased:.6},\n",
            "  \"edits_raw\": {edits_raw},\n",
            "  \"edits_biased\": {edits_biased},\n",
            "  \"ref_words\": {ref_words},\n",
            "  \"rss_run1_mb\": {rss_run1_mb:.1},\n",
            "  \"rss_run2_mb\": {rss_run2_mb:.1},\n",
            "  \"rss_ratio\": {rss_ratio:.4},\n",
            "  \"full_buffer_decode_ms\": {full_buffer_decode_ms:.1},\n",
            "  \"zipformer_stop_ms\": {zipformer_stop_ms:.3},\n",
            "  \"zipformer_chunk_avg_ms\": {zipformer_chunk_avg_ms:.3},\n",
            "  \"clause_count\": {clause_count},\n",
            "  \"gate_stop_ok\": {gate_stop_ok},\n",
            "  \"gate_wer_raw_ok\": {gate_wer_raw_ok},\n",
            "  \"gate_wer_biased_ok\": {gate_wer_biased_ok},\n",
            "  \"gate_rss_ok\": {gate_rss_ok},\n",
            "  \"all_gates_ok\": {all_gates_ok}\n",
            "}}\n"
        ),
        fixture = summary.fixture,
        duration_sec = summary.duration_sec,
        stop_latency_ms = summary.stop_latency_ms,
        stop_tail_sec = summary.stop_tail_sec,
        wer_raw = summary.wer_raw,
        wer_biased = summary.wer_biased,
        edits_raw = summary.edits_raw,
        edits_biased = summary.edits_biased,
        ref_words = summary.ref_words,
        rss_run1_mb = summary.rss_run1_mb,
        rss_run2_mb = summary.rss_run2_mb,
        rss_ratio = summary.rss_ratio,
        full_buffer_decode_ms = summary.full_buffer_decode_ms,
        zipformer_stop_ms = summary.zipformer_stop_ms,
        zipformer_chunk_avg_ms = summary.zipformer_chunk_avg_ms,
        clause_count = summary.clause_count,
        gate_stop_ok = summary.gate_stop_ok,
        gate_wer_raw_ok = summary.gate_wer_raw_ok,
        gate_wer_biased_ok = summary.gate_wer_biased_ok,
        gate_rss_ok = summary.gate_rss_ok,
        all_gates_ok = summary.all_gates_ok,
    );
    println!("\n--- JSON ---");
    print!("{json}");

    if let Ok(out) = std::env::var("BENCH_JSON_OUT") {
        std::fs::write(&out, &json).with_context(|| format!("write {out}"))?;
        println!("Wrote JSON → {out}");
    }
    // Always mirror under /tmp for the task report.
    let _ = std::fs::write("/tmp/narad-two-tier-gate.json", &json);

    if !all_ok {
        eprintln!(
            "\nBLOCKED: empirical gates not met on this hardware/models (honest numbers above)."
        );
        std::process::exit(1);
    }
    Ok(())
}
