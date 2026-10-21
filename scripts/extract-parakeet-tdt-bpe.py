#!/usr/bin/env python3
"""Extract SentencePiece from nvidia/parakeet-tdt-0.6b-v2 into sherpa bpe.model + bpe.vocab.

Preferred path (no NeMo pip): pass a downloaded `.nemo` POSIX tar:

  python scripts/extract-parakeet-tdt-bpe.py \\
    --nemo /path/to/parakeet-tdt-0.6b-v2.nemo \\
    --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8

Optional NeMo path (requires `pip install 'nemo_toolkit[asr]' sentencepiece`):

  python scripts/extract-parakeet-tdt-bpe.py \\
    --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8

Sherpa `bpe.vocab` lines are `piece<TAB>score` (score -1.0).
"""
from __future__ import annotations

import argparse
import shutil
import sys
import tarfile
import tempfile
from pathlib import Path

# Member name suffixes inside the HF `.nemo` archive (content-hash prefixes vary).
_SP_MODEL_SUFFIX = "_tokenizer.model"
_SP_VOCAB_SUFFIX = "_tokenizer.vocab"


def _write_vocab_from_sentencepiece(sp, vocab_path: Path) -> int:
    """Write sherpa bpe.vocab from a loaded SentencePieceProcessor. Returns piece count."""
    lines = []
    for i in range(int(sp.piece_size())):
        piece = sp.id_to_piece(i)
        lines.append(f"{piece}\t-1.0")
    vocab_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return len(lines)


def _write_vocab_from_tokenizer_vocab(src: Path, vocab_path: Path) -> int:
    """Adapt NeMo tokenizer.vocab (piece\\tscore) to sherpa piece\\t-1.0 lines."""
    lines = []
    for raw in src.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line:
            continue
        piece = line.split("\t", 1)[0]
        lines.append(f"{piece}\t-1.0")
    vocab_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return len(lines)


def extract_from_nemo(nemo_path: Path, out: Path) -> tuple[Path, Path, int]:
    """Pull SentencePiece model (+ optional vocab) from a `.nemo` tar; write bpe.*."""
    if not nemo_path.is_file():
        raise FileNotFoundError(f"--nemo not found: {nemo_path}")

    model_member = None
    vocab_member = None
    with tarfile.open(nemo_path, "r") as tf:
        for m in tf.getmembers():
            name = m.name.rsplit("/", 1)[-1]
            if name.endswith(_SP_MODEL_SUFFIX) and m.isfile():
                model_member = m
            elif name.endswith(_SP_VOCAB_SUFFIX) and m.isfile():
                vocab_member = m
        if model_member is None:
            raise RuntimeError(
                f"no *{_SP_MODEL_SUFFIX} member in {nemo_path}; "
                "is this the nvidia/parakeet-tdt-0.6b-v2 .nemo?"
            )

        with tempfile.TemporaryDirectory(prefix="narad-bpe-") as tmp:
            tmp_path = Path(tmp)
            tf.extract(model_member, path=tmp_path, filter="data")
            extracted_model = tmp_path / model_member.name
            # tar may nest under ./hash_tokenizer.model
            if not extracted_model.is_file():
                matches = list(tmp_path.rglob(f"*{_SP_MODEL_SUFFIX}"))
                if not matches:
                    raise RuntimeError("extracted tokenizer.model missing after tar extract")
                extracted_model = matches[0]

            model_path = out / "bpe.model"
            shutil.copy2(extracted_model, model_path)

            vocab_path = out / "bpe.vocab"
            piece_count = 0
            # Prefer regenerating from SentencePiece so piece set matches the model binary.
            try:
                import sentencepiece as spm

                sp = spm.SentencePieceProcessor()
                sp.Load(str(model_path))
                piece_count = _write_vocab_from_sentencepiece(sp, vocab_path)
            except ImportError:
                if vocab_member is None:
                    raise RuntimeError(
                        "sentencepiece not installed and no *_tokenizer.vocab in .nemo; "
                        "pip install sentencepiece or use a complete archive"
                    ) from None
                tf.extract(vocab_member, path=tmp_path, filter="data")
                extracted_vocab = tmp_path / vocab_member.name
                if not extracted_vocab.is_file():
                    matches = list(tmp_path.rglob(f"*{_SP_VOCAB_SUFFIX}"))
                    if not matches:
                        raise RuntimeError("extracted tokenizer.vocab missing")
                    extracted_vocab = matches[0]
                piece_count = _write_vocab_from_tokenizer_vocab(extracted_vocab, vocab_path)

    return model_path, vocab_path, piece_count


def extract_from_nemo_pretrained(out: Path) -> tuple[Path, Path, int]:
    """Load via NeMo ASRModel.from_pretrained and serialize SP model + vocab."""
    try:
        import nemo.collections.asr as nemo_asr
    except ImportError as e:
        raise RuntimeError(
            "NeMo not installed. Prefer --nemo /path/to.nemo (no NeMo pip), or "
            "pip install 'nemo_toolkit[asr]' sentencepiece"
        ) from e

    asr = nemo_asr.models.ASRModel.from_pretrained(
        model_name="nvidia/parakeet-tdt-0.6b-v2"
    )
    # NeMo wraps SentencePieceProcessor; attribute names vary slightly by version.
    sp = None
    tok = getattr(asr, "tokenizer", None)
    if tok is not None:
        sp = getattr(tok, "tokenizer", None) or getattr(tok, "sp_model", None) or tok
    if sp is None or not hasattr(sp, "serialized_model_proto"):
        raise RuntimeError(
            "could not locate SentencePieceProcessor on NeMo ASR tokenizer; "
            "use --nemo instead"
        )

    model_path = out / "bpe.model"
    model_path.write_bytes(sp.serialized_model_proto())

    vocab_path = out / "bpe.vocab"
    if not hasattr(sp, "piece_size") or not hasattr(sp, "id_to_piece"):
        raise RuntimeError("NeMo tokenizer lacks piece_size/id_to_piece; use --nemo")
    piece_count = _write_vocab_from_sentencepiece(sp, vocab_path)
    return model_path, vocab_path, piece_count


def main() -> None:
    ap = argparse.ArgumentParser(
        description="Extract Parakeet TDT v2 SentencePiece into sherpa bpe.model + bpe.vocab"
    )
    ap.add_argument(
        "--out",
        type=Path,
        required=True,
        help="Output directory (writes bpe.model and bpe.vocab)",
    )
    ap.add_argument(
        "--nemo",
        type=Path,
        default=None,
        help="Path to parakeet-tdt-0.6b-v2.nemo (POSIX tar). Preferred; no NeMo pip needed.",
    )
    args = ap.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)

    if args.nemo is not None:
        model_path, vocab_path, n = extract_from_nemo(args.nemo, args.out)
    else:
        model_path, vocab_path, n = extract_from_nemo_pretrained(args.out)

    print(f"wrote {model_path} ({model_path.stat().st_size} bytes)")
    print(f"wrote {vocab_path} ({vocab_path.stat().st_size} bytes, {n} pieces)")


if __name__ == "__main__":
    try:
        main()
    except Exception as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(1)
