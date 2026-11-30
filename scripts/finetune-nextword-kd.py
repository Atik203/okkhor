"""Fine-tune the student on cached teacher top-k targets.

Stage 1 taught the student the corpus with hard labels. This pass replays the
teacher's top-8 distribution over a 10 M-pair cache (CE + KL, temperature 1.5,
alpha 0.5) so the smaller model inherits the teacher's smoothing, then scores
it on the same 200k-pair protocol the teachers used.

Usage:
    python scripts/finetune-nextword-kd.py --lang bn --epochs 2
"""

import argparse
import json
import time
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

PAD, EOS = 0, 2
ROOT = Path(__file__).resolve().parents[1]
TRAIN = ROOT.parent

LANGS = {
    "bn": {
        "student": TRAIN / "artifacts/nextword-student-bn.pt",
        "cache": TRAIN / "artifacts/teacher-topk-bn",
        "vocab": TRAIN / "datasets/bangla-1b-shards/vocab.json",
        "eval": TRAIN / "datasets/bangla-1b-shards/eval.bin",
        "out": TRAIN / "artifacts/nextword-student-bn-kd.pt",
    },
    "en": {
        "student": TRAIN / "artifacts/nextword-student-en.pt",
        "cache": TRAIN / "artifacts/teacher-topk-en",
        "vocab": TRAIN / "datasets/english-1b-shards/vocab.json",
        "eval": TRAIN / "datasets/english-1b-shards/eval.bin",
        "out": TRAIN / "artifacts/nextword-student-en-kd.pt",
    },
}


class Model(nn.Module):
    def __init__(self, vocab: int, embed: int, d_model: int, layers: int, heads: int, ff: int, dropout: float):
        super().__init__()
        self.emb = nn.Embedding(vocab, embed, padding_idx=PAD)
        self.proj = nn.Linear(embed, d_model)
        layer = nn.TransformerEncoderLayer(
            d_model=d_model,
            nhead=heads,
            dim_feedforward=ff,
            dropout=dropout,
            batch_first=True,
            norm_first=True,
        )
        self.encoder = nn.TransformerEncoder(layer, layers)
        self.out = nn.Linear(d_model, vocab)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        return self.out(self.encoder(self.proj(self.emb(x)))[:, -1])


def sample_pairs(path: Path, context: int, batch: int, samples: int, seed: int):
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


def evaluate(model: nn.Module, x: np.ndarray, y: np.ndarray, device: torch.device, batch: int) -> dict:
    model.eval()
    top1 = top3 = top5 = 0
    with torch.no_grad():
        for start in range(0, len(y), batch):
            batch_x = torch.from_numpy(x[start : start + batch].astype(np.int64)).to(device)
            batch_y = torch.from_numpy(y[start : start + batch].astype(np.int64)).to(device)
            with torch.autocast("cuda", dtype=torch.bfloat16, enabled=device.type == "cuda"):
                logits = model(batch_x)
            top = logits.topk(5, dim=1).indices
            top1 += int((top[:, 0] == batch_y).sum())
            top3 += int((top[:, :3] == batch_y.unsqueeze(1)).any(dim=1).sum())
            top5 += int((top == batch_y.unsqueeze(1)).any(dim=1).sum())
    total = max(len(y), 1)
    return {"top1": round(top1 / total, 4), "top3": round(top3 / total, 4), "top5": round(top5 / total, 4), "pairs": len(y)}


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--lang", choices=sorted(LANGS), required=True)
    parser.add_argument("--student", default="", help="override the stage-1 checkpoint")
    parser.add_argument("--cache", default="", help="override the teacher top-k cache prefix")
    parser.add_argument("--out", default="", help="override the output checkpoint")
    parser.add_argument("--epochs", type=int, default=2)
    parser.add_argument("--batch", type=int, default=512)
    parser.add_argument("--lr", type=float, default=1e-4)
    parser.add_argument("--temperature", type=float, default=1.5)
    parser.add_argument("--alpha", type=float, default=0.5)
    parser.add_argument("--eval-samples", type=int, default=200_000)
    parser.add_argument("--log-every", type=int, default=250)
    parser.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
    args = parser.parse_args()

    paths = dict(LANGS[args.lang])
    if args.student:
        paths["student"] = Path(args.student)
    if args.cache:
        paths["cache"] = Path(args.cache)
    if args.out:
        paths["out"] = Path(args.out)
    cache = Path(paths["cache"])
    device = torch.device(args.device)

    ckpt = torch.load(Path(paths["student"]), map_location="cpu", weights_only=False)
    state = ckpt["state"]
    metrics = ckpt.get("metrics") or {}
    vocab_size = int(state["out.weight"].shape[0])
    embed = int(state["emb.weight"].shape[1])
    d_model = int(state["proj.weight"].shape[0])
    layers = 1 + max(int(n.split(".")[2]) for n in state if n.startswith("encoder.layers."))
    ff = int(state["encoder.layers.0.linear1.weight"].shape[0])
    heads = int(metrics.get("heads", 8))

    model = Model(vocab_size, embed, d_model, layers, heads, ff, dropout=0.1)
    model.load_state_dict(state)
    model.to(device)
    model.train()
    print(
        f"{args.lang}: student {Path(paths['student']).name} vocab {vocab_size:,} "
        f"layers {layers} d_model {d_model} heads {heads} epochs {args.epochs}",
        flush=True,
    )

    x = np.load(cache.with_suffix(".x.npy"), mmap_mode="r")
    y = np.load(cache.with_suffix(".y.npy"), mmap_mode="r")
    top_ids = np.load(cache.with_suffix(".ids.npy"), mmap_mode="r")
    top_probs = np.load(cache.with_suffix(".probs.npy"), mmap_mode="r")
    print(f"cache pairs {len(y):,} topk {top_ids.shape[1]}", flush=True)

    optimizer = torch.optim.AdamW(model.parameters(), lr=args.lr, fused=device.type == "cuda")
    rng = np.random.default_rng(0x4B444B44)
    started = time.time()
    step = 0
    history = []
    for epoch in range(args.epochs):
        order = rng.permutation(len(y))
        epoch_ce = epoch_kl = epoch_n = 0.0
        for start in range(0, len(order), args.batch):
            index = order[start : start + args.batch]
            batch_x = torch.from_numpy(x[index].astype(np.int64)).to(device)
            batch_y = torch.from_numpy(y[index].astype(np.int64)).to(device)
            batch_ids = torch.from_numpy(top_ids[index].astype(np.int64)).to(device)
            batch_p = torch.from_numpy(top_probs[index].astype(np.float32)).to(device)
            batch_p = batch_p / batch_p.sum(dim=1, keepdim=True).clamp_min(1e-12)

            optimizer.zero_grad(set_to_none=True)
            with torch.autocast("cuda", dtype=torch.bfloat16, enabled=device.type == "cuda"):
                logits = model(batch_x)
                ce = F.cross_entropy(logits, batch_y)
            teacher = torch.log(batch_p.clamp_min(1e-12))
            student = torch.log_softmax(logits.gather(1, batch_ids).float() / args.temperature, dim=1)
            kl = (batch_p * (teacher - student)).sum(dim=1).mean()
            loss = ce + args.alpha * args.temperature**2 * kl
            loss.backward()
            optimizer.step()

            epoch_ce += float(ce.detach())
            epoch_kl += float(kl.detach())
            epoch_n += 1
            step += 1
            if step % args.log_every == 0:
                elapsed = time.time() - started
                rate = step * args.batch / max(elapsed, 1e-9)
                print(
                    f"epoch {epoch} step {step} ce {epoch_ce / epoch_n:.4f} "
                    f"kl {epoch_kl / epoch_n:.4f} tok/s {rate:,.0f} elapsed {elapsed / 60:.0f}m",
                    flush=True,
                )
        history.append({"epoch": epoch, "ce": round(epoch_ce / max(epoch_n, 1), 4), "kl": round(epoch_kl / max(epoch_n, 1), 4)})
        print(f"epoch {epoch} done ce {history[-1]['ce']} kl {history[-1]['kl']}", flush=True)

    vocab: list[str] = json.loads(Path(paths["vocab"]).read_text(encoding="utf-8"))
    eval_x, eval_y = sample_pairs(Path(paths["eval"]), int(metrics.get("context", 8)), 3072, args.eval_samples, 0x4F4B4B49)
    scores = evaluate(model, eval_x, eval_y, device, args.batch)
    print(f"eval {scores}", flush=True)

    final = {
        "language": args.lang,
        "arch": "transformer",
        "vocab": vocab_size,
        "context": int(metrics.get("context", 8)),
        "d_model": d_model,
        "layers": layers,
        "heads": heads,
        "embed": embed,
        "ff": ff,
        "eval_pairs": scores["pairs"],
        "top1": scores["top1"],
        "top3": scores["top3"],
        "top5": scores["top5"],
        "kd": {
            "pairs": int(len(y)),
            "epochs": args.epochs,
            "temperature": args.temperature,
            "alpha": args.alpha,
            "lr": args.lr,
            "history": history,
        },
        "minutes": round((time.time() - started) / 60, 1),
    }
    torch.save(
        {"state": model.state_dict(), "vocab": {word: index for index, word in enumerate(vocab)}, "metrics": final},
        Path(paths["out"]),
    )
    Path(paths["out"]).with_suffix(".metrics.json").write_text(json.dumps(final, indent=2), encoding="utf-8")
    print(f"wrote {paths['out']}", flush=True)


if __name__ == "__main__":
    main()
