"""Score a 1B next-word teacher against its bigram baseline on identical pairs.

Both models see exactly the windows the trainer used for evaluation: the same
eval shard, the same seed, the same batch size and the same 200k sample order.
The bigram prior can only answer when the previous word is in its table, so the
teacher is also reported on that covered subset — that is the fair comparison.

Usage:
    python scripts/compare-nextword-teachers.py --lang bn
    python scripts/compare-nextword-teachers.py --lang en
"""

import argparse
import json
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn

PAD, EOS = 0, 2
ROOT = Path(__file__).resolve().parents[1]
TRAIN = ROOT.parent

LANGS = {
    "bn": {
        "teacher": TRAIN / "artifacts/nextword-1b-bn.pt",
        "vocab": TRAIN / "datasets/bangla-1b-shards/vocab.json",
        "eval": TRAIN / "datasets/bangla-1b-shards/eval.bin",
        "bigram": TRAIN / "artifacts/nextword-bigram-v2.json",
        "out": TRAIN / "artifacts/compare-1b-bn-vs-bigram.json",
    },
    "en": {
        "teacher": TRAIN / "artifacts/nextword-1b-en.pt",
        "vocab": TRAIN / "datasets/english-1b-shards/vocab.json",
        "eval": TRAIN / "datasets/english-1b-shards/eval.bin",
        "bigram": TRAIN / "artifacts/nextword-bigram-en-v1.json",
        "out": TRAIN / "artifacts/compare-1b-en-vs-bigram.json",
    },
}


class Model(nn.Module):
    def __init__(self, vocab: int, embed: int, d_model: int, layers: int, heads: int, ff: int):
        super().__init__()
        self.emb = nn.Embedding(vocab, embed, padding_idx=PAD)
        self.proj = nn.Linear(embed, d_model)
        layer = nn.TransformerEncoderLayer(
            d_model=d_model,
            nhead=heads,
            dim_feedforward=ff,
            dropout=0.0,
            batch_first=True,
            norm_first=True,
        )
        self.encoder = nn.TransformerEncoder(layer, layers)
        self.out = nn.Linear(d_model, vocab)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        return self.out(self.encoder(self.proj(self.emb(x)))[:, -1])


def sample_pairs(path: Path, context: int, batch: int, samples: int, seed: int):
    """Mirror Windows.sample for the evaluation run."""
    data = np.memmap(path, dtype="<u4", mode="r")
    rng = np.random.default_rng(seed)
    xs: list[np.ndarray] = []
    ys: list[np.ndarray] = []
    remaining = samples
    while remaining > 0:
        take = min(batch, remaining)
        picks: list[np.ndarray] = []
        while sum(len(chunk) for chunk in picks) < take:
            draw = rng.integers(context, len(data), size=take * 2)
            target = data[draw]
            draw = draw[(target != EOS) & (target != PAD)]
            picks.append(draw)
        index = np.concatenate(picks)[:take]
        offsets = np.arange(-context, 1)
        window = data[index[:, None] + offsets]
        window = np.where(window == EOS, PAD, window)
        xs.append(window[:, :-1])
        ys.append(window[:, -1])
        remaining -= take
    return np.concatenate(xs), np.concatenate(ys)


def score_guesses(targets: np.ndarray, guesses: list[list[int]]) -> dict:
    top1 = top3 = top5 = 0
    for target, guess in zip(targets.tolist(), guesses):
        top1 += int(guess[0] == target)
        top3 += int(target in guess[:3])
        top5 += int(target in guess)
    total = max(len(guesses), 1)
    return {
        "top1": round(top1 / total, 4),
        "top3": round(top3 / total, 4),
        "top5": round(top5 / total, 4),
        "pairs": len(guesses),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--lang", choices=sorted(LANGS), required=True)
    parser.add_argument("--teacher", default="", help="override the model path (e.g. the KD student)")
    parser.add_argument("--samples", type=int, default=200_000)
    parser.add_argument("--context", type=int, default=8)
    parser.add_argument("--batch", type=int, default=3072)
    parser.add_argument("--eval-batch", type=int, default=512)
    parser.add_argument("--seed", type=int, default=0x4F4B4B49)  # eval seed
    parser.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
    parser.add_argument("--out", default="")
    args = parser.parse_args()

    paths = dict(LANGS[args.lang])
    if args.teacher:
        paths["teacher"] = Path(args.teacher)
    if args.out:
        paths["out"] = Path(args.out)

    vocab: list[str] = json.loads(Path(paths["vocab"]).read_text(encoding="utf-8"))
    ckpt = torch.load(Path(paths["teacher"]), map_location="cpu", weights_only=False)
    state = ckpt["state"]
    metrics = ckpt.get("metrics") or {}
    vocab_size = int(state["out.weight"].shape[0])
    embed = int(state["emb.weight"].shape[1])
    d_model = int(state["proj.weight"].shape[0])
    layers = 1 + max(int(n.split(".")[2]) for n in state if n.startswith("encoder.layers."))
    ff = int(state["encoder.layers.0.linear1.weight"].shape[0])

    device = torch.device(args.device)
    model = Model(vocab_size, embed, d_model, layers, int(metrics.get("heads", 12)), ff)
    model.load_state_dict(state)
    model.to(device)
    model.eval()
    print(
        f"{args.lang}: teacher {Path(paths['teacher']).name} vocab {vocab_size:,} "
        f"context {args.context} samples {args.samples:,} device {device}",
        flush=True,
    )

    x, y = sample_pairs(
        Path(paths["eval"]), args.context, args.batch, args.samples, args.seed
    )
    print(f"pairs {len(y):,}", flush=True)

    guesses: list[list[int]] = []
    with torch.no_grad():
        for start in range(0, len(x), args.eval_batch):
            batch_x = torch.from_numpy(x[start : start + args.eval_batch].astype(np.int64)).to(device)
            with torch.autocast("cuda", dtype=torch.bfloat16, enabled=device.type == "cuda"):
                logits = model(batch_x)
            guesses.extend(logits.topk(5, dim=1).indices.cpu().tolist())

    raw = json.loads(Path(paths["bigram"]).read_text(encoding="utf-8"))["model"]
    bigram = {
        previous: sorted(
            ((word, float(count)) for word, count in followers),
            key=lambda row: row[1],
            reverse=True,
        )
        for previous, followers in raw.items()
    }
    print(f"bigram previous words {len(bigram):,}", flush=True)

    covered_idx: list[int] = []
    bigram_guesses: list[list[int]] = []
    bigram_guesses_all: list[list[int]] = []
    word_to_id = {word: index for index, word in enumerate(vocab)}
    unknown = word_to_id.get("<unk>", 1)
    for index, (prev_id, target_id) in enumerate(zip(x[:, -1].tolist(), y.tolist())):
        previous = vocab[prev_id] if 0 <= prev_id < len(vocab) else ""
        followers = bigram.get(previous)
        if followers is None:
            bigram_guesses_all.append([unknown])
            continue
        covered_idx.append(index)
        guess = [word_to_id.get(word, unknown) for word, _count in followers[:5]]
        bigram_guesses.append(guess)
        bigram_guesses_all.append(guess)

    covered_targets = y[np.asarray(covered_idx, dtype=np.int64)]
    covered_teacher = [guesses[i] for i in covered_idx]
    results = {
        "language": args.lang,
        "samples": len(y),
        "coverage": round(len(covered_idx) / len(y), 4),
        "teacher": {
            "all": score_guesses(y, guesses),
            "covered": score_guesses(covered_targets, covered_teacher),
        },
        # The bigram cannot answer outside coverage, so its "all" row counts
        # those pairs as misses rather than hiding them.
        "bigram": {
            "covered": score_guesses(covered_targets, bigram_guesses),
            "all": score_guesses(y, bigram_guesses_all),
        },
        "teacher_metrics": metrics,
    }
    results["win"] = bool(
        results["teacher"]["covered"]["top1"] > results["bigram"]["covered"]["top1"]
        and results["teacher"]["covered"]["top5"] >= results["bigram"]["covered"]["top5"]
    )

    print(
        f"coverage {results['coverage']:.1%}  covered pairs {len(covered_idx):,}",
        flush=True,
    )
    print("model    subset   top1    top3    top5", flush=True)
    for name in ("teacher", "bigram"):
        for subset in ("all", "covered"):
            row = results[name][subset]
            print(
                f"{name:8s} {subset:8s} {row['top1']:.4f}  {row['top3']:.4f}  {row['top5']:.4f}",
                flush=True,
            )
    print(f"teacher wins: {results['win']}", flush=True)
    Path(paths["out"]).write_text(json.dumps(results, indent=2), encoding="utf-8")
    print(f"wrote {paths['out']}", flush=True)


if __name__ == "__main__":
    main()
