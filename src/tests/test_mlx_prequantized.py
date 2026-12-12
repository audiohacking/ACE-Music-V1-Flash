"""A language model quantized ahead of time by MLX loads at its own width and nowhere else."""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from acemusic.backend import checkpoint_scheme, mlx_checkpoint_bits, vllm_checkpoint


def checkpoint(directory, **config):
    path = Path(directory)
    (path / "config.json").write_text(json.dumps({"model_type": "qwen3_5", **config}), encoding="utf-8")
    return path


class MlxPrequantized(unittest.TestCase):
    def test_bf16_checkpoint_takes_any_bits(self):
        with TemporaryDirectory() as directory:
            path = checkpoint(directory)
            for bits in (4, 8, 16):
                self.assertIsNone(mlx_checkpoint_bits(path, bits))

    def test_quantized_checkpoint_loads_at_its_own_width(self):
        with TemporaryDirectory() as directory:
            path = checkpoint(directory, quantization={"group_size": 64, "bits": 8, "mode": "affine"})
            self.assertEqual(mlx_checkpoint_bits(path, 8), 8)
            for bits in (4, 16):
                with self.assertRaisesRegex(ValueError, "--bits 8"):
                    mlx_checkpoint_bits(path, bits)

    def test_vllm_refuses_an_mlx_checkpoint(self):
        with TemporaryDirectory() as directory:
            path = checkpoint(directory, quantization={"group_size": 64, "bits": 4, "mode": "affine"})
            self.assertEqual(checkpoint_scheme(path), "mlx")
            with self.assertRaisesRegex(ValueError, "MLX-quantized"):
                vllm_checkpoint(Path(directory), path, 4)


if __name__ == "__main__":
    unittest.main()
