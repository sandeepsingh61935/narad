# E2E Test Infra: Narad

## Test Philosophy
- Opaque-box, requirement-driven. Derived from `ORIGINAL_REQUEST.md` and user-facing specifications without dependence on internal implementation details.
- Methodology: Category-Partition + Boundary Value Analysis + Pairwise Combinatorial Testing + Real-World Workload Testing.

## Feature Inventory
| # | Feature | Source (Requirement) | Tier 1 | Tier 2 | Tier 3 |
|---|---------|----------------------|:------:|:------:|:------:|
| 1 | 16-Band Floating Waveform Capsule | ORIGINAL_REQUEST §R1 | 5 | 5 | ✓ |
| 2 | Pure Frequency Visualizer (30 Hz Level) | ORIGINAL_REQUEST §R1 | 5 | 5 | ✓ |
| 3 | Zero HUD Clutter (No text, buttons, timer) | ORIGINAL_REQUEST §R1 | 5 | 5 | ✓ |
| 4 | State & Outcome Animations | ORIGINAL_REQUEST §R1 | 5 | 5 | ✓ |
| 5 | Tier 1 Streaming Cursor Pre-Edit | ORIGINAL_REQUEST §R2 | 5 | 5 | ✓ |
| 6 | Tier 2 Clausal Concurrent Commit (>=350ms) | ORIGINAL_REQUEST §R2 | 5 | 5 | ✓ |
| 7 | Low Stop Latency (<200ms) on continuous speech | ORIGINAL_REQUEST §R2 | 5 | 5 | ✓ |
| 8 | Dual-Buffer Keystroke Arbitration & Rewind | ORIGINAL_REQUEST §R2 | 5 | 5 | ✓ |
| 9 | Pillar 1: Passive Diff-Match & Invalidation | ORIGINAL_REQUEST §R3 | 5 | 5 | ✓ |
| 10 | Pillar 2: Prefix Trie Biasing & ArcSwap | ORIGINAL_REQUEST §R3 | 5 | 5 | ✓ |
| 11 | Pillar 3: Personalized N-Gram Prior | ORIGINAL_REQUEST §R3 | 5 | 5 | ✓ |
| 12 | Pillar 4: Adaptive Voice Profile (280-450ms) | ORIGINAL_REQUEST §R3 | 5 | 5 | ✓ |
| 13 | SQLite Store Migrations | ORIGINAL_REQUEST §R3 | 5 | 5 | ✓ |

## Test Architecture
- Test Runner:
  - Rust workspace test harness: `cargo test --workspace`
  - Specialized integration suites:
    - `crates/naradd/tests/keystroke_collision_test.rs` (IBus pre-edit, commit-on-type, backspace rewind)
    - `crates/naradd/tests/self_improvement_closed_loop_test.rs` (4 Pillars verification)
    - `crates/narad-core/src/store/` (SQLite migrations and persistence)
  - HUD visual & parity suite:
    - `dashboard/src/lib/hud-parity.test.ts` (bun test / node --test)
  - Empirical benchmark suite:
    - `spikes/asr-bench/src/poc_comparative.rs` against `~/.local/share/narad/audio/87.wav`
- Directory layout:
  - Unit/integration tests in respective crates and `tests/` directories.
  - End-to-end integration test runner in `crates/naradd/tests/`.

## Real-World Application Scenarios (Tier 4)
| # | Scenario | Features Exercised | Complexity |
|---|----------|--------------------|------------|
| 1 | 50s Continuous Speech Transcription (`87.wav`) | F5, F6, F7, F10, F11 | High |
| 2 | Live Typing Interruption during Active Pre-Edit | F5, F8, F6 | Medium |
| 3 | Error Correction & Vocabulary Learning Loop | F6, F9, F10, F11 | High |
| 4 | Rapid vs Deliberate Speaker Pause Adaptation | F6, F12 | Medium |
| 5 | Full Dictation Session with HUD Audio Feedback | F1, F2, F3, F4, F5, F6 | High |

## Coverage Thresholds
- Tier 1: >= 5 test cases per feature (65 cases minimum across 13 features)
- Tier 2: >= 5 test cases per feature for edge/boundary cases (65 cases minimum)
- Tier 3: Pairwise combinations across major feature boundaries (13 cases minimum)
- Tier 4: >= 5 realistic end-to-end workload application scenarios
- Acceptance Gate: Stop latency < 250ms, WER <= 14.5% raw and < 10.0% biased, resident RSS flat, zero compiler warnings.
