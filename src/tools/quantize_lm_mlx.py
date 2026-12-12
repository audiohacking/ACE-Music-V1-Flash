"""Quantize the looped language model ahead of time for the MLX worker.

Run in the MLX environment:

    python src/tools/quantize_lm_mlx.py --source WEIGHTS/lm --out WEIGHTS/lm-mlx-4bit --bits 4
    python src/tools/quantize_lm_mlx.py --source WEIGHTS/lm --out WEIGHTS/lm-mlx-8bit --bits 8

Pass the output directory to generate or the service as --target, with the same --bits.

The MLX worker quantizes the BF16 checkpoint every time it loads it. This writes the result of
that same call once: ``nn.quantize`` with affine round-to-nearest in groups of 64 on every
Linear and the tied embedding, applied to the 24 decoder layers before the loop is built. The
output holds the quantized model.safetensors, a config.json with mlx-lm's ``quantization``
block, and copies of the tokenizer, processor and loop files. mlx-lm builds the quantized
layers from that block as it loads, so the worker loads the same parameters it would have
made itself, bit for bit. The download is smaller, and loading no longer holds the BF16
weights next to the quantized ones.

The DSpark drafter is not touched: mlx-dspark reads only BF16 drafters and quantizes them to
the target's width as it loads.
"""

import argparse
import json
from pathlib import Path
import shutil
from time import perf_counter

import mlx.core as mx
import mlx.nn as nn
from mlx.utils import tree_flatten
from mlx_lm import load

GROUP_SIZE = 64
MODE = "affine"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--source", type=Path, required=True, help="BF16 language model directory (MODELS/lm)")
    parser.add_argument("--out", type=Path, required=True, help="Directory to write")
    parser.add_argument("--bits", type=int, choices=(4, 8), required=True)
    args = parser.parse_args()
    source, out = args.source.resolve(), args.out.resolve()
    config = json.loads((source / "config.json").read_text(encoding="utf-8"))
    if config.get("quantization") or config.get("quantization_config"):
        raise SystemExit(f"{source} is already quantized; pass the BF16 language model")
    if out == source:
        raise SystemExit("--out must differ from --source")

    started = perf_counter()
    # The stock mlx-lm Qwen3.5 model: the 24 physical layers, without the loop expansion,
    # which lists the shared layers once per visit and must not be saved.
    model, _ = load(str(source))
    nn.quantize(model, group_size=GROUP_SIZE, bits=args.bits, mode=MODE)
    weights = dict(tree_flatten(model.parameters()))
    mx.eval(weights)

    out.mkdir(parents=True, exist_ok=True)
    mx.save_safetensors(str(out / "model.safetensors"), weights, metadata={"format": "mlx"})
    config["quantization"] = {"group_size": GROUP_SIZE, "bits": args.bits, "mode": MODE}
    (out / "config.json").write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    for item in source.iterdir():
        if item.name in ("model.safetensors", "config.json") or item.name.startswith("."):
            continue
        if item.is_dir():
            shutil.copytree(item, out / item.name, dirs_exist_ok=True)
        else:
            shutil.copy2(item, out / item.name)

    quantized = sum(1 for name in weights if name.endswith(".scales"))
    size = (out / "model.safetensors").stat().st_size / 2**30
    print(
        f"{out}: {quantized} layers at {args.bits} bits (group {GROUP_SIZE}, {MODE}), "
        f"{size:.2f} GiB, {perf_counter() - started:.1f} s"
    )


if __name__ == "__main__":
    main()
