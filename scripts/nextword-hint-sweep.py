"""Confidence sweep for the ghost-hint gate.

The daemon only shows a next-word hint when the top probability clears a
per-language threshold. This computes, on the same 200k eval pairs the models
were scored on, how much would be shown and how often the top word would be
right at each threshold.

Usage:
    python scripts/nextword-hint-sweep.py --lang bn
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
        "model": TRAIN / "artifacts/nextword-student-bn-kd.pt",
        "eval": TRAIN / "datasets/bangla-1b-shards/eval.bin",
        "out": TRAIN / "artifacts/hint-sweep-bn.json",
    },
    "en": {
        "model": TRAIN / "artifacts/nextword-student-en-kd.pt",
        "eval": TRAIN / "datasets/english-1b-shards/eval.bin",
        "out": TRAIN / "artifacts/hint-sweep-en.json",
    },
}
THRESHOLDS = [0.02, 0.04, 0.06, 0.08, 0.10, 0.12, 0.15, 0.18, 0.20, 0.25, 0.30, 0.40, 0.50]


class Model(nn.Module):
    def __init__(self, vocab, embed, d_model, layers, heads, ff):
        super().__init__()
        self.emb = nn.Embedding(vocab, embed, padding_idx=PAD)
        self.proj = nn.Linear(embed, d_model)
        layer = nn.TransformerEncoderLayer(
            d_model=d_model, nhead=heads, dim_feedforward=ff, dropout=0.0,
            batch_first=True, norm_first=True,
        )
        self.encoder = nn.TransformerEncoder(layer, layers)
        self.out = nn.Linear(d_model, vocab)

    def forward(self, x):
        return self.out(self.encoder(self.proj(self.emb(x)))[:, -1])


def sample_pairs(path, context, batch, samples, seed):
    data = np.memmap(path, dtype="<u4", mode="r")
    rng = np.random.default_rng(seed)
    xs, ys = [], []
    remaining = samples
    while remaining > 0:
        take = min(batch, remaining)
        picks = []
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


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--lang", choices=sorted(LANGS), required=True)
    parser.add_argument("--samples", type=int, default=200_000)
    parser.add_argument("--batch", type=int, default=512)
    args = parser.parse_args()
    paths = LANGS[args.lang]

    ckpt = torch.load(Path(paths["model"]), map_location="cpu", weights_only=False)
    state = ckpt["state"]
    metrics = ckpt.get("metrics") or {}
    vocab = int(state["out.weight"].shape[0])
    embed = int(state["emb.weight"].shape[1])
    d_model = int(state["proj.weight"].shape[0])
    layers = 1 + max(int(n.split(".")[2]) for n in state if n.startswith("encoder.layers."))
    ff = int(state["encoder.layers.0.linear1.weight"].shape[0])
    heads = int(metrics.get("heads", 8))
    context = int(metrics.get("context", 8))

    device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
    model = Model(vocab, embed, d_model, layers, heads, ff)
    model.load_state_dict(state)
    model.to(device)
    model.eval()
    print(f"{args.lang}: {len(state)} tensors, context {context}, device {device}", flush=True)

    x, y = sample_pairs(Path(paths["eval"]), context, 3072, args.samples, 0x4F4B4B49)
    print(f"pairs {len(y):,}", flush=True)

    shown = {t: 0 for t in THRESHOLDS}
    hit = {t: 0 for t in THRESHOLDS}
    correct = 0
    with torch.no_grad():
        for start in range(0, len(y), args.batch):
            batch_x = torch.from_numpy(x[start : start + args.batch].astype(np.int64)).to(device)
            batch_y = torch.from_numpy(y[start : start + args.batch].astype(np.int64)).to(device)
            with torch.autocast("cuda", dtype=torch.bfloat16, enabled=device.type == "cuda"):
                logits = model(batch_x)
            probs = torch.softmax(logits.float(), dim=1)
            top = probs.max(dim=1)
            best = top.values.cpu().numpy()
            ids = top.indices.cpu().numpy()
            targets = batch_y.cpu().numpy()
            correct += int((ids == targets).sum())
            for threshold in THRESHOLDS:
                mask = best >= threshold
                shown[threshold] += int(mask.sum())
                hit[threshold] += int(((ids == targets) & mask).sum())

    total = len(y)
    table = []
    for threshold in THRESHOLDS:
        coverage = shown[threshold] / total
        precision = hit[threshold] / shown[threshold] if shown[threshold] else 0.0
        table.append({"threshold": threshold, "coverage": round(coverage, 4), "precision": round(precision, 4)})
        print(f"  {threshold:4.2f}  coverage {coverage:6.1%}  precision {precision:6.1%}", flush=True)
    result = {
        "language": args.lang,
        "pairs": total,
        "top1": round(correct / total, 4),
        "thresholds": table,
    }
    Path(paths["out"]).write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(f"wrote {paths['out']}", flush=True)


if __name__ == "__main__":
    main()
