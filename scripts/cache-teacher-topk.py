"""Cache a teacher's top-k next-word distribution over sampled corpus pairs.

The KD pass cannot afford a teacher forward on every training batch: the
teacher runs at ~1.7k pairs/s, the student at ~12k tokens/s. So score a fixed
random sample of contexts once, store top-k ids/probs in memmaps, and let the
student replay them cheaply.

Usage:
    python scripts/cache-teacher-topk.py --lang bn --samples 10000000
"""

import argparse
import json
import time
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
        "tokens": TRAIN / "datasets/bangla-1b-shards/train.bin",
        "out": TRAIN / "artifacts/teacher-topk-bn",
    },
    "en": {
        "teacher": TRAIN / "artifacts/nextword-1b-en.pt",
        "tokens": TRAIN / "datasets/english-1b-shards/train.bin",
        "out": TRAIN / "artifacts/teacher-topk-en",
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


def sample_windows(data: np.ndarray, context: int, batch: int, rng: np.random.Generator):
    picks: list[np.ndarray] = []
    while sum(len(chunk) for chunk in picks) < batch:
        draw = rng.integers(context, len(data), size=batch * 2)
        target = data[draw]
        draw = draw[(target != EOS) & (target != PAD)]
        picks.append(draw)
    index = np.concatenate(picks)[:batch]
    offsets = np.arange(-context, 1)
    window = data[index[:, None] + offsets]
    window = np.where(window == EOS, PAD, window)
    return window[:, :-1].astype(np.uint32), window[:, -1].astype(np.uint32)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--lang", choices=sorted(LANGS), required=True)
    parser.add_argument("--samples", type=int, default=10_000_000)
    parser.add_argument("--context", type=int, default=8)
    parser.add_argument("--topk", type=int, default=8)
    parser.add_argument("--chunk", type=int, default=200_000)
    parser.add_argument("--batch", type=int, default=1024)
    parser.add_argument("--seed", type=int, default=0x4B444331)
    parser.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
    parser.add_argument("--out", default="")
    args = parser.parse_args()

    paths = dict(LANGS[args.lang])
    if args.out:
        paths["out"] = Path(args.out)
    prefix = Path(paths["out"])

    ckpt = torch.load(Path(paths["teacher"]), map_location="cpu", weights_only=False)
    state = ckpt["state"]
    metrics = ckpt.get("metrics") or {}
    vocab = int(state["out.weight"].shape[0])
    embed = int(state["emb.weight"].shape[1])
    d_model = int(state["proj.weight"].shape[0])
    layers = 1 + max(int(n.split(".")[2]) for n in state if n.startswith("encoder.layers."))
    ff = int(state["encoder.layers.0.linear1.weight"].shape[0])
    heads = int(metrics.get("heads", 12))

    device = torch.device(args.device)
    model = Model(vocab, embed, d_model, layers, heads, ff)
    model.load_state_dict(state)
    model.to(device)
    model.eval()
    print(
        f"{args.lang}: teacher {Path(paths['teacher']).name} vocab {vocab:,} "
        f"context {args.context} samples {args.samples:,} topk {args.topk} device {device}",
        flush=True,
    )

    data = np.memmap(Path(paths["tokens"]), dtype="<u4", mode="r")
    prefix.parent.mkdir(parents=True, exist_ok=True)
    x_out = np.lib.format.open_memmap(prefix.with_suffix(".x.npy"), mode="w+", dtype=np.uint32, shape=(args.samples, args.context))
    y_out = np.lib.format.open_memmap(prefix.with_suffix(".y.npy"), mode="w+", dtype=np.uint32, shape=(args.samples,))
    id_out = np.lib.format.open_memmap(prefix.with_suffix(".ids.npy"), mode="w+", dtype=np.uint32, shape=(args.samples, args.topk))
    p_out = np.lib.format.open_memmap(prefix.with_suffix(".probs.npy"), mode="w+", dtype=np.float16, shape=(args.samples, args.topk))

    rng = np.random.default_rng(args.seed)
    begin = time.time()
    done = 0
    while done < args.samples:
        take = min(args.chunk, args.samples - done)
        x, y = sample_windows(data, args.context, take, rng)
        x_out[done : done + take] = x
        y_out[done : done + take] = y
        for start in range(0, take, args.batch):
            batch_x = torch.from_numpy(x[start : start + args.batch].astype(np.int64)).to(device)
            with torch.no_grad(), torch.autocast("cuda", dtype=torch.bfloat16, enabled=device.type == "cuda"):
                logits = model(batch_x)
            probs = torch.softmax(logits.float(), dim=1)
            top = torch.topk(probs, args.topk, dim=1)
            id_out[done + start : done + start + batch_x.shape[0]] = top.indices.cpu().numpy()
            p_out[done + start : done + start + batch_x.shape[0]] = top.values.cpu().numpy().astype(np.float16)
        done += take
        rate = done / max(time.time() - begin, 1e-9)
        print(
            f"{done:,}/{args.samples:,} pairs  {rate:,.0f}/s  "
            f"eta {(args.samples - done) / max(rate, 1e-9) / 60:.0f}m",
            flush=True,
        )

    for array in (x_out, y_out, id_out, p_out):
        array.flush()
    meta = {
        "language": args.lang,
        "teacher": str(paths["teacher"]),
        "samples": args.samples,
        "context": args.context,
        "topk": args.topk,
        "vocab": vocab,
        "heads": heads,
        "seed": args.seed,
        "minutes": round((time.time() - begin) / 60, 1),
    }
    prefix.with_suffix(".json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    print(f"wrote {prefix}.json", flush=True)


if __name__ == "__main__":
    main()
