# Extract Parakeet TDT v2 SentencePiece (`bpe.model` + `bpe.vocab`)

One-shot maintainer script for the sherpa-onnx NeMo Parakeet TDT 0.6b v2 int8 pack.

Outputs (checked into the pack dir):

- `bpe.model` — SentencePiece binary from `nvidia/parakeet-tdt-0.6b-v2`
- `bpe.vocab` — sherpa `bpe_vocab` text: `piece<TAB>score` per line (score `-1.0`)

Do **not** commit the ~2.4GB `.nemo` archive.

## Preferred: extract from a downloaded `.nemo` (no NeMo pip)

1. Download the HF NeMo checkpoint once (example):

   ```bash
   # huggingface-cli or browser; place anywhere outside the repo
   # https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2
   ```

2. Install SentencePiece only (small):

   ```bash
   python3 -m venv /tmp/narad-bpe-venv
   source /tmp/narad-bpe-venv/bin/activate
   pip install sentencepiece
   ```

3. Run:

   ```bash
   source /tmp/narad-bpe-venv/bin/activate
   python scripts/extract-parakeet-tdt-bpe.py \
     --nemo /path/to/parakeet-tdt-0.6b-v2.nemo \
     --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8
   ```

The `.nemo` is a POSIX tar. The script pulls `*_tokenizer.model` (and falls back to `*_tokenizer.vocab` if SentencePiece is missing).

## Optional: NeMo `from_pretrained`

Requires a full NeMo ASR env (`pip install 'nemo_toolkit[asr]' sentencepiece`) and network/HF access:

```bash
python scripts/extract-parakeet-tdt-bpe.py \
  --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8
```

Prefer `--nemo` when the archive is already on disk.

## Sanity check vs pack `tokens.txt`

```bash
python3 - <<'PY'
from pathlib import Path
pack = Path("spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8")
tokens = {ln.split()[0] for ln in pack.joinpath("tokens.txt").read_text().splitlines() if ln.strip()}
vocab = {ln.split("\t")[0] for ln in pack.joinpath("bpe.vocab").read_text().splitlines() if ln.strip()}
print("tokens", len(tokens), "vocab", len(vocab), "overlap", len(tokens & vocab))
assert len(tokens & vocab) > 500
PY
```

Blank / specials (e.g. `<blk>`) may appear only in `tokens.txt`; piece strings for the BPE set must overlap heavily.

## Optional local runtime copy

If the daemon loads models from `~/.local/share/narad/models/asr/<tdt-id>/`, copy (do not commit) `bpe.model` and `bpe.vocab` beside that pack, or symlink the spike pack dir the same way as other ASR models.
