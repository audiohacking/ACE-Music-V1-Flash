"""Which program renders audio and which samples the music tokens: the two are chosen apart."""

from argparse import ArgumentParser
import json
from pathlib import Path
import subprocess
import sys
import unittest
from tempfile import TemporaryDirectory
from unittest import mock
from unittest.mock import patch

from acemusic import backend
from acemusic.backend import DRAFT_MUSIC, DRAFT_TEXT, add_model_arguments, worker_commands


def options(folder, *arguments):
    parser = ArgumentParser()
    add_model_arguments(parser)
    return parser.parse_args(["--models", str(folder), *arguments])


def module(command):
    """The Python module a worker command starts, or None for a program run directly."""
    return command[command.index("-m") + 1] if "-m" in command else None


def value(command, name):
    return command[command.index(name) + 1]


class BackendSelectionTest(unittest.TestCase):
    def setUp(self):
        self.folder = TemporaryDirectory()
        self.models = Path(self.folder.name)
        (self.models / "gguf").mkdir()
        for name in ("lm.gguf", "lm-Q8_0.gguf", "lm-Q4_K_M.gguf", "dit.gguf", "decoder.gguf"):
            (self.models / "gguf" / name).touch()
        # worker_commands names a model folder it cannot find before choosing a backend.
        for name in ("lm", "dit", "decoder"):
            (self.models / name).mkdir()
            (self.models / name / "config.json").write_text("{}", encoding="utf-8")

    def tearDown(self):
        self.folder.cleanup()

    def test_mlx_starts_from_the_folder_quantized_for_its_width(self):
        """Without --target, MLX loads lm-mlx-4bit and the worker chooses again at each width."""
        (self.models / "lm").rename(self.models / "lm-mlx-4bit")
        commands = worker_commands(options(self.models, "--backend", "mlx", "--lm-backend", "mlx"))
        self.assertEqual(value(commands["lm"], "--checkpoint"), str(self.models / "lm-mlx-4bit"))
        self.assertEqual(value(commands["lm"], "--models"), str(self.models))
        # A folder the user names is loaded as it is.
        named = worker_commands(
            options(self.models, "--backend", "mlx", "--lm-backend", "mlx", "--target", str(self.models / "lm-mlx-4bit"))
        )
        self.assertNotIn("--models", named["lm"])

    def test_mlx_names_both_folders_when_neither_is_installed(self):
        (self.models / "lm" / "config.json").unlink()
        with self.assertRaisesRegex(FileNotFoundError, "lm-mlx-4bit or .*lm"):
            worker_commands(options(self.models, "--backend", "mlx", "--lm-backend", "mlx"))

    def test_cpp_rejects_partial_refiner_source(self):
        """An incomplete set of refiner buffers is rejected before the C++ worker starts."""
        import numpy as np
        from safetensors.numpy import save_file

        path = self.models / "dit" / "weights.safetensors"
        save_file({"model.transformer.layers.18.refiner_scale": np.array(0.1, dtype=np.float32)}, str(path))
        with self.assertRaisesRegex(ValueError, "Incomplete or unexpected refiner buffers"):
            worker_commands(options(self.models, "--backend", "cpp"))

    def test_cpp_rejects_dit_without_refiner(self):
        """DiT weights without a refiner are refused: the audio would sound wrong."""
        import numpy as np
        from safetensors.numpy import save_file

        path = self.models / "dit" / "weights.safetensors"
        save_file({"model.norm.weight": np.zeros(4, dtype=np.float32)}, str(path))
        with self.assertRaisesRegex(ValueError, "no refiner.*audio sounds wrong"):
            worker_commands(options(self.models, "--backend", "cpp"))

    def test_cpp_passes_complete_refiner_digest_to_native_loader(self):
        from hashlib import sha256
        import numpy as np
        from safetensors import TensorSpec, serialize

        # The safetensors serializer borrows these arrays until it finishes.
        zeros = np.zeros((16, 2048), dtype=np.uint16)
        scalar = np.array(0, dtype=np.float32)
        tensors = {}
        for layer in range(18, 24):
            for field in ("key", "value", "scale"):
                buf = scalar if field == "scale" else zeros
                tensors[f"model.transformer.layers.{layer}.refiner_{field}"] = TensorSpec(
                    dtype="float32" if field == "scale" else "bfloat16",
                    shape=buf.shape,
                    data_ptr=buf.ctypes.data,
                    data_len=buf.nbytes,
                )
        path = self.models / "dit/weights.safetensors"
        path.write_bytes(serialize(tensors))
        commands = worker_commands(options(self.models, "--backend", "cpp"))
        self.assertEqual(value(commands["audio"], "--expected-refiner"), sha256(bytes(6 * (131072 + 4))).hexdigest())

        tensors["model.transformer.layers.18.unknown_key"] = tensors["model.transformer.layers.18.refiner_key"]
        path.write_bytes(serialize(tensors))
        with self.assertRaisesRegex(ValueError, "Incomplete or unexpected refiner buffers"):
            worker_commands(options(self.models, "--backend", "cpp"))

    def test_cpp_converter_rejects_partial_refiner_before_writing(self):
        """Protect exports as well as service startup, including a partially exported refiner."""
        import numpy as np
        from safetensors.numpy import save_file

        dit = self.models / "dit"
        output = self.models / "converted.gguf"
        save_file(
            {"model.transformer.layers.18.refiner_key": np.zeros((16, 2048), np.float32)},
            str(dit / "weights.safetensors"),
        )
        converter = Path(__file__).resolve().parents[1] / "cpp" / "convert" / "convert_dit.py"
        result = subprocess.run(
            [sys.executable, str(converter), "--dit", str(dit), "--out", str(output)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("Incomplete or unexpected refiner buffers", result.stderr)
        self.assertFalse(output.exists())

    def test_default_linux_worker_starts_without_a_drafter_checkpoint(self):
        # Exercise first launch with no CLI overrides or optional checkpoint on disk.
        # The environment has vLLM, as the one `acemusic setup` prepares on Linux does.
        with (
            patch("acemusic.backend.platform.system", return_value="Linux"),
            mock.patch.dict(backend.VLLM_INSTALLED, {sys.executable: True}),
        ):
            commands = worker_commands(options(self.models))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm")
        self.assertNotIn("--drafter", commands["lm"])
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")

    def test_cpp_language_model_with_pytorch_audio(self):
        """--backend pytorch --lm-backend cpp: PyTorch renders audio, acemusic-lm samples tokens."""
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.cpp.lm")
        # Without --bits the smallest converted model is loaded: it shares the card with audio.
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm-Q4_K_M.gguf")
        self.assertEqual(Path(value(commands["lm"], "--checkpoint")), self.models / "lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")
        # The audio worker keeps the released weights, not the converted ones.
        self.assertEqual(Path(value(commands["audio"], "--dit")), self.models / "dit")
        self.assertEqual(Path(value(commands["audio"], "--decoder")), self.models / "decoder")

    def test_converted_draft_model_joins_the_cpp_language_model(self):
        """The draft model is passed when it was converted, and left out when it was not."""
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertNotIn("--drafter", commands["lm"])
        (self.models / "gguf" / "drafter.gguf").touch()
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertEqual(Path(value(commands["lm"], "--drafter")), self.models / "gguf/drafter.gguf")

    def test_the_draft_model_never_goes_below_eight_bits(self):
        """8 bits is the floor: the tighter conversion cost more speed than it freed.

        A 4-bit language model therefore still drafts from the 8-bit file; only --bits 16
        loads the full-precision one.
        """
        for name in ("drafter.gguf", "drafter-Q8_0.gguf", "drafter-Q4_K_M.gguf"):
            (self.models / "gguf" / name).touch()
        for arguments in ((), ("--bits", "4"), ("--bits", "8")):
            commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp", *arguments))
            self.assertEqual(
                Path(value(commands["lm"], "--drafter")), self.models / "gguf/drafter-Q8_0.gguf", arguments
            )

    def test_sixteen_bits_loads_the_full_precision_draft_model(self):
        """--bits 16 asks for the unquantized pair, so the drafter follows the language model."""
        (self.models / "gguf" / "drafter.gguf").touch()
        (self.models / "gguf" / "drafter-Q8_0.gguf").touch()
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp", "--bits", "16"))
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm.gguf")
        self.assertEqual(Path(value(commands["lm"], "--drafter")), self.models / "gguf/drafter.gguf")

    def test_an_eight_bit_conversion_still_drafts(self):
        """A conversion that wrote just the 8-bit file runs without any other drafter."""
        (self.models / "gguf" / "drafter-Q8_0.gguf").touch()
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertEqual(Path(value(commands["lm"], "--drafter")), self.models / "gguf/drafter-Q8_0.gguf")

    def test_a_four_bit_draft_model_is_left_unused(self):
        """Below the floor the file is skipped: drafting from it was slower than not."""
        (self.models / "gguf" / "drafter-Q4_K_M.gguf").touch()
        for arguments in ((), ("--bits", "4")):
            commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp", *arguments))
            self.assertNotIn("--drafter", commands["lm"], arguments)

    def test_bits_pick_the_quantized_language_model(self):
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp", "--bits", "8"))
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm-Q8_0.gguf")
        with TemporaryDirectory() as empty:
            # The model folders exist; only the converted GGUF file is missing.
            Path(empty, "gguf").mkdir()
            for name in ("lm", "dit", "decoder"):
                Path(empty, name).mkdir()
                Path(empty, name, "config.json").write_text("{}", encoding="utf-8")
            with self.assertRaises(ValueError) as raised:
                worker_commands(options(Path(empty), "--backend", "pytorch", "--lm-backend", "cpp"))
            self.assertIn("lm-Q4_K_M.gguf", str(raised.exception))

    def test_the_smallest_converted_model_is_the_default(self):
        """The 4-bit file when it exists, else the next smallest, so an old conversion still runs."""
        (self.models / "gguf" / "lm-Q4_K_M.gguf").unlink()
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm-Q8_0.gguf")
        (self.models / "gguf" / "lm-Q8_0.gguf").unlink()
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm.gguf")

    def test_cpp_audio_keeps_its_own_language_model(self):
        """--backend cpp pairs with acemusic-lm unless --lm-backend names another runtime."""
        commands = worker_commands(options(self.models, "--backend", "cpp"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.cpp.lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.cpp.worker")
        self.assertEqual(Path(value(commands["audio"], "--lm")), self.models / "gguf/lm.gguf")

    def test_cpp_audio_with_another_language_model(self):
        commands = worker_commands(options(self.models, "--backend", "cpp", "--lm-backend", "vllm"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.cpp.worker")

    def test_the_captured_graph_runtime_is_a_language_model_choice(self):
        """--lm-backend nanovllm samples on the hand-written backbone, PyTorch renders audio."""
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm_nanovllm")
        self.assertEqual(Path(value(commands["lm"], "--checkpoint")), self.models / "lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")
        # It decodes one sequence in bfloat16, so the vLLM cache budget is not passed at all.
        self.assertNotIn("--kv-cache-memory-bytes", commands["lm"])
        # The width is not forced: a pack-quantized checkpoint runs at the width it was written
        # with, and a bfloat16 one keeps the worker's eight-bit default.
        self.assertNotIn("--bits", commands["lm"])
        four = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm", "--bits", "4"))
        self.assertEqual(value(four["lm"], "--bits"), "4")
        sixteen = worker_commands(
            options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm", "--bits", "16")
        )
        self.assertEqual(value(sixteen["lm"], "--bits"), "16")
        # 6 bits is not a width the kernel implements, and the parser says so.
        with mock.patch("sys.stderr"), self.assertRaises(SystemExit):
            options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm", "--bits", "6")

    def test_the_captured_graph_runtime_takes_a_device(self):
        commands = worker_commands(
            options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm", "--lm-device", "cuda")
        )
        self.assertEqual(value(commands["lm"], "--device"), "cuda")

    def test_rendering_audio_in_cpp_warns_that_it_is_the_slow_path(self):
        """acemusic-audio is a fallback: the same card renders it several times faster in torch."""
        with mock.patch.object(backend.log, "warning") as warned:
            worker_commands(options(self.models, "--backend", "cpp"))
        self.assertTrue(any("slower" in str(call) for call in warned.call_args_list), warned.call_args_list)
        with mock.patch.object(backend.log, "warning") as quiet:
            worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "cpp"))
        quiet.assert_not_called()

    def test_a_machine_without_vllm_samples_on_the_captured_graph_runtime(self):
        """An AMD GPU on Windows has no vLLM build, so the released weights run in torch."""
        with (
            patch("acemusic.backend.platform.system", return_value="Linux"),
            mock.patch.dict(backend.VLLM_INSTALLED, {sys.executable: False}),
            mock.patch.dict(backend.TORCH_INSTALLED, {sys.executable: True}),
        ):
            commands = worker_commands(options(self.models, "--backend", "pytorch"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm_nanovllm")
        self.assertEqual(Path(value(commands["lm"], "--checkpoint")), self.models / "lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")
        # The width is the worker's own eight-bit default, so --bits is not forced.
        self.assertNotIn("--bits", commands["lm"])

    def test_a_machine_with_neither_vllm_nor_torch_samples_on_llama_cpp(self):
        """Without a torch environment the C++ model is the only program left."""
        with (
            patch("acemusic.backend.platform.system", return_value="Linux"),
            mock.patch.dict(backend.VLLM_INSTALLED, {sys.executable: False}),
            mock.patch.dict(backend.TORCH_INSTALLED, {sys.executable: False}),
        ):
            commands = worker_commands(options(self.models, "--backend", "pytorch"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.cpp.lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")
        self.assertEqual(Path(value(commands["lm"], "--model")), self.models / "gguf/lm-Q4_K_M.gguf")

    def test_the_captured_graph_runtime_says_it_does_not_draft(self):
        """A drafter the worker cannot use is named, not silently ignored."""
        with mock.patch.object(backend.log, "warning") as warned:
            worker_commands(
                options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm", "--draft-text", "7")
            )
        self.assertTrue(any("draft model" in str(call) for call in warned.call_args_list), warned.call_args_list)
        with mock.patch.object(backend.log, "warning") as quiet:
            worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "nanovllm"))
        quiet.assert_not_called()

    def test_an_installed_vllm_keeps_the_native_language_model(self):
        with (
            patch("acemusic.backend.platform.system", return_value="Linux"),
            mock.patch.dict(backend.VLLM_INSTALLED, {sys.executable: True}),
        ):
            commands = worker_commands(options(self.models, "--backend", "pytorch"))
        self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm")
        self.assertEqual(module(commands["audio"]), "acemusic.backend.pytorch.worker")

    def quantized_checkpoint(self, name, bits, kind="int", layout="pack-quantized"):
        """A compressed-tensors language model folder, shaped like the released ones."""
        folder = self.models / name
        folder.mkdir()
        group = {"format": layout, "weights": {"num_bits": bits, "type": kind}}
        config = {"quantization_config": {"format": layout, "config_groups": {"group_0": group}}}
        (folder / "config.json").write_text(json.dumps(config), encoding="utf-8")
        return folder

    def test_eight_bit_checkpoints_are_told_apart_by_format(self):
        """lm-int8, lm-fp8 and lm-mxfp8 all store 8-bit weights; only the format separates them."""
        cases = {
            self.quantized_checkpoint("lm-int4", 4): "int4",
            self.quantized_checkpoint("lm-int8", 8): "int8",
            self.quantized_checkpoint("lm-fp8", 8, "float", "float-quantized"): "fp8",
            self.quantized_checkpoint("lm-mxfp8", 8, "float", "mxfp8-quantized"): "mxfp8",
            self.models / "lm": "bf16",
        }
        for folder, scheme in cases.items():
            self.assertEqual(backend.checkpoint_scheme(folder), scheme, folder)

    def test_bits_pick_the_quantized_vllm_checkpoint(self):
        """vLLM reads the width a checkpoint stores, so --bits selects MODELS/lm-int{bits}."""
        four = self.quantized_checkpoint("lm-int4", 4)
        eight = self.quantized_checkpoint("lm-int8", 8)
        for bits, folder in (("4", four), ("8", eight)):
            commands = worker_commands(
                options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", bits)
            )
            self.assertEqual(module(commands["lm"]), "acemusic.backend.pytorch.lm")
            self.assertEqual(Path(value(commands["lm"], "--checkpoint")), folder)
            self.assertNotIn("--bits", commands["lm"])
        sixteen = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", "16"))
        self.assertEqual(Path(value(sixteen["lm"], "--checkpoint")), self.models / "lm")

    def test_a_target_of_the_requested_width_is_kept(self):
        self.quantized_checkpoint("lm-int4", 4)
        mine = self.quantized_checkpoint("my-int4", 4)
        commands = worker_commands(
            options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", "4", "--target", str(mine))
        )
        self.assertEqual(Path(value(commands["lm"], "--checkpoint")), mine)

    def test_bits_eight_is_not_satisfied_by_fp8(self):
        """--bits 8 means INT8: an FP8 or MXFP8 folder is neither loaded nor swapped for lm-int8."""
        self.quantized_checkpoint("lm-int8", 8)
        for name, layout, label in (("lm-fp8", "float-quantized", "FP8"), ("lm-mxfp8", "mxfp8-quantized", "MXFP8")):
            folder = self.quantized_checkpoint(name, 8, "float", layout)
            with self.assertRaises(ValueError) as raised:
                worker_commands(
                    options(
                        self.models,
                        "--backend",
                        "pytorch",
                        "--lm-backend",
                        "vllm",
                        "--bits",
                        "8",
                        "--target",
                        str(folder),
                    )
                )
            self.assertIn(label, str(raised.exception))
            # Without --bits the folder loads as it is.
            commands = worker_commands(
                options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--target", str(folder))
            )
            self.assertEqual(Path(value(commands["lm"], "--checkpoint")), folder)

    def test_only_fp8_installed_says_how_to_load_it(self):
        self.quantized_checkpoint("lm-fp8", 8, "float", "float-quantized")
        with self.assertRaises(ValueError) as raised:
            worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", "8"))
        self.assertIn("FP8", str(raised.exception))
        self.assertIn("--target", str(raised.exception))

    def test_a_missing_vllm_checkpoint_names_the_quantize_command(self):
        with self.assertRaises(ValueError) as raised:
            worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", "4"))
        self.assertIn("quantize_lm.py", str(raised.exception))
        self.assertIn("lm-int4", str(raised.exception))
        self.assertNotIn("MLX", str(raised.exception))

    def test_a_quantized_vllm_checkpoint_does_not_need_the_bf16_one(self):
        (self.models / "lm" / "config.json").unlink()
        (self.models / "lm").rmdir()
        four = self.quantized_checkpoint("lm-int4", 4)
        commands = worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "vllm", "--bits", "4"))
        self.assertEqual(Path(value(commands["lm"], "--checkpoint")), four)

    def test_the_transformers_baseline_still_refuses_bits(self):
        with self.assertRaises(ValueError) as raised:
            worker_commands(options(self.models, "--backend", "pytorch", "--lm-backend", "transformers", "--bits", "4"))
        self.assertNotIn("MLX quantization", str(raised.exception))

    def test_device_reaches_only_the_workers_that_take_one(self):
        commands = worker_commands(
            options(self.models, "--backend", "pytorch", "--lm-backend", "cpp", "--audio-device", "cuda")
        )
        self.assertEqual(value(commands["audio"], "--device"), "cuda")
        self.assertNotIn("--device", commands["lm"])

    def test_draft_lengths_reach_the_cpp_language_model(self):
        """The defaults and the requested lengths both reach acemusic-lm's worker."""
        commands = worker_commands(options(self.models, "--backend", "cpp"))
        self.assertEqual(value(commands["lm"], "--draft-text"), str(DRAFT_TEXT))
        self.assertEqual(value(commands["lm"], "--draft-music"), str(DRAFT_MUSIC))
        commands = worker_commands(options(self.models, "--backend", "cpp", "--draft-text", "4", "--draft-music", "2"))
        self.assertEqual(value(commands["lm"], "--draft-text"), "4")
        self.assertEqual(value(commands["lm"], "--draft-music"), "2")

    def test_no_draft_model_when_no_stage_drafts(self):
        """A length of 0 for both classes leaves the converted draft model unloaded."""
        (self.models / "gguf" / "drafter.gguf").touch()
        commands = worker_commands(options(self.models, "--backend", "cpp", "--draft-text", "0", "--draft-music", "0"))
        self.assertNotIn("--drafter", commands["lm"])
        # One class drafting is enough to load it.
        commands = worker_commands(options(self.models, "--backend", "cpp", "--draft-text", "0", "--draft-music", "4"))
        self.assertEqual(Path(value(commands["lm"], "--drafter")), self.models / "gguf/drafter.gguf")

    def test_draft_length_out_of_range_is_rejected(self):
        with self.assertRaises(SystemExit):
            options(self.models, "--backend", "cpp", "--draft-text", "9")


if __name__ == "__main__":
    unittest.main()
