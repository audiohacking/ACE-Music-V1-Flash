# Install and models

English · [简体中文](i18n/zh/docs/INSTALL.md) · [日本語](i18n/ja/docs/INSTALL.md) · [한국어](i18n/ko/docs/INSTALL.md)

The [README](../README.md#install) has the one-line install. This page covers what each machine needs, working from source, packaging the `acemusic` program and the models directory.

## What you need

| Machine | Backend chosen for you | Memory, as measured |
| --- | --- | --- |
| Mac with Apple silicon | MLX for all three models | 4-bit language model with draft model: 7.9 GB. DiT and audio decoder: 17 GB, which includes MLX's buffer cache. Read on an M5 Max after a song. |
| NVIDIA GPU, Linux | vLLM for the language model, PyTorch for the DiT and audio decoder | Both workers stay on the GPU. vLLM's cache and memory share are sized to the card (`--kv-cache-memory-bytes`, `--gpu-memory-utilization`). |
| AMD GPU, Windows | the captured-graph runtime for the language model, PyTorch for the DiT and audio decoder | Language model 2.5 GiB at 4 bits, measured on an RX 9060 XT with the ROCm build of PyTorch; no C++ build and no GGUF conversion. |
| AMD GPU, Linux | vLLM for the language model, PyTorch for the DiT and audio decoder | Both workers share the card. The service sizes vLLM's KV cache and memory share to the card (2 GiB and 0.5 of a 16 GiB one); `--lm-backend nanovllm` runs without the ROCm wheel. |
| Moore Threads GPU, Linux | the MUSA build of vLLM for the language model, PyTorch for the DiT and audio decoder | Both workers share the card, and the released DSpark drafter is used by default. Language model weights 3.95 GiB at bfloat16 and 2.49 GiB at FP8, plus the 2.9 GB drafter, on an MTT S5000; no C++ build and no GGUF conversion. [Steps and precisions](MUSA.md). |
| NVIDIA GPU with 10 GB, Windows or Linux | the same, with `ACEMUSIC_LOW_VRAM=1` and an INT8 language model | 4.2 GiB + 4.2 GiB at once on an RTX 3080 |
| GPU with 8 GB | the same, with `--staged` | 4.2 GiB, one worker at a time (emulated on an RTX 3080) |
| Anything else: other GPUs through Vulkan, or CPU | `--backend cpp` (you ask for it) | On an M5 Max, with the draft model: language model 6.6 GB at F16, 4.9 GB at 8-bit, 4.3 GB at 4-bit; DiT and audio decoder 5.2 GB of their own, plus up to 4.5 GB of weight-file pages the system can drop. Other devices not measured. |

With an NVIDIA GPU the service picks the precision and the memory switches from the GPU's memory by itself, and on Apple silicon whether the song is streamed or written first and rendered afterwards; `acemusic hardware` shows the choice and [the service guide](../skills/acemusic/references/service.md#launch-configuration-chosen-for-the-gpu) how to change it.

The backend is picked from the platform: Apple silicon gets MLX, and everything else gets PyTorch with vLLM where the environment has vLLM. `--backend` and `--lm-backend` override the choice. The C++ package workflow builds Metal, Vulkan and CPU worker programs. `--lm-backend transformers` runs the language model in stock Transformers instead of vLLM or MLX, on any device Transformers supports (`--lm-device`, default `cuda`, then `mps`, then `cpu`); it is a slower, portable baseline that keeps Transformers' own attention-backend selection. `--lm-backend nanovllm` runs a hand-written Qwen3.5 backbone whose decode step is a single captured HIP graph (AOTriton for the prefill, a Triton kernel that reads the live cache length for the decode), with the linear layers packed to 4 bits as it loads (`--bits 8` keeps a rounding closer to bfloat16, `--bits 16` keeps bfloat16); it is the fastest option on an AMD GPU under ROCm — 1.2× llama.cpp at the same weight width — and keeps the same sampling recipe. An AMD GPU has no vLLM build for Windows, so there the service pins `--lm-backend nanovllm`, which needs no C++ build and no GGUF conversion; on Linux it pins `--lm-backend vllm`, the ROCm wheel installed below. `ACEMUSIC_AUTO_CONFIG=0` hands every choice back to you, and `--lm-backend nanovllm` or `cpp` still run where you prefer them. On Linux, automatic `acemusic setup` installs the ROCm vLLM build below for an AMD GPU; on Windows it stops on an AMD GPU, naming the environment to prepare instead (see [AMD GPU on Windows](#amd-gpu-on-windows)); that path was checked with `torch 2.14.0+rocm10.1.0` and the `rocm-sdk-*` 10.1.0 wheels on CPython 3.14 x64. See the backend README for measurements.

A Moore Threads GPU has no automatic plan and no `acemusic setup` path: the service recognises NVIDIA, Apple and AMD cards only, so it stops and points at [Moore Threads GPU (MUSA)](MUSA.md). That page installs PyTorch's MUSA build, vLLM's MUSA build and the MATE kernels with pip in an environment you own; this page has no uv or requirements step for it. Start the service from that environment with `ACEMUSIC_PYTHON` set: the service starts vLLM and PyTorch and uses the released drafter in `drafter/` by default. bfloat16 has the best support on that platform; FP8 also runs, and INT4 is not supported on an MTT S5000.

Native clients prepare their Python environment with uv. Developers need Python 3.12 or later (Windows vLLM: 3.13, ROCm on Linux or Windows: 3.14); building the CLI needs Rust 1.89 or later (the desktop app 1.90). Disk: about 13 GB for the four model directories, plus the inference environment.

## Install

One line installs the `acemusic` program, its Python environment and the models for your GPU, the same steps the desktop client runs on first start:

```sh
curl -fsSL https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/latest/download/install.sh | sh    # macOS (Apple silicon), Linux (x86-64)
```

```powershell
irm https://github.com/ACE-Music/ACE-Music-V1-Flash/releases/latest/download/install.ps1 | iex         # Windows
```

Then `acemusic run "Warm jazz piano" -o piano.flac`. The scripts are [install.sh](../src/tools/install.sh) and [install.ps1](../src/tools/install.ps1); they check the download against its published checksum and leave PATH and shell startup files alone.

The desktop client lives in `src/desktop/` and reuses the current web page. The CLI and desktop share one Rust service and one uv-managed Python environment. See [desktop and environment setup](desktop.md) for native installation, first launch, supported platforms and developer builds.

The following steps are for developers working from source.

```sh
git clone https://github.com/ACE-Music/ACE-Music-V1-Flash.git
cd ACE-Music-V1-Flash
```

Then install the part that matches your machine. With [uv](https://docs.astral.sh/uv/):

| Machine | Command |
| --- | --- |
| Mac with Apple silicon | `uv sync --extra mlx` |
| Linux with an NVIDIA GPU | `uv sync --extra pytorch --extra vllm` |
| Windows with an NVIDIA GPU | `uv sync --extra vllm` (Python 3.13) |
| Linux with an AMD GPU | the three commands below (Python 3.14) |
| Windows with an AMD GPU | [AMD GPU on Windows](#amd-gpu-on-windows) below (Python 3.14) |
| Linux with a Moore Threads GPU | no uv extra: prepare the MUSA environment with pip first, see [Moore Threads GPU (MUSA)](MUSA.md) |
| C++ backend | `uv sync`, then install the matching [prebuilt C++ programs](../acemusic/backend/README.md#run-the-c-backend) and prepare the GGUF weights. |

With pip, the same extras work: `pip install -e ".[mlx]"`.

`uv.lock` is universal across Linux (x86-64 and aarch64), Apple silicon macOS, and Windows x64 on Python 3.13 — the machines every dependency publishes wheels for. `[tool.uv] environments` in `pyproject.toml` keeps the resolution to those, since `torch` and `bitsandbytes` have no s390x and no Intel-Mac candidates; an Intel Mac is outside the lock. Within them, Python 3.12 and newer still works.

On Linux with an AMD GPU, install the ROCm build of vLLM the release was checked with (it brings its ROCm PyTorch), then the package without removing them. This is the runtime the service picks for the language model on that machine:

```sh
uv venv --python 3.14
uv pip install "vllm==0.34.0rc1.dev1108+gf8b29fab4.rocm100" \
  --extra-index-url https://wheels.vllm.ai/rocm/f8b29fab414884206460fe63b983ca34fc6e3e9b/rocm100/
uv sync --inexact
```

The command finds the card itself: the kernel publishes it under `/sys/class/drm`, where the same values the benchmark uses are read (`vendor`, `mem_info_vram_total`, `product_name`), so no ROCm tool has to be on `PATH` first. With no `--backend` or `--lm-backend` of your own the service pins `--backend pytorch --lm-backend vllm`, sizes the KV cache and vLLM's memory share to the card, and `acemusic hardware` shows the plan it chose. `acemusic setup` (and so the one-line install and the desktop app) prepares the same environment by itself on this machine; from a checkout, point `ACEMUSIC_PYTHON` at the environment above, or run the command from the checkout whose `.venv` is that environment. No system ROCm is needed: the worker sets `ROCM_HOME` to the ROCm SDK inside the PyTorch wheel when neither `ROCM_HOME` nor `ROCM_PATH` is set, which AITER reads when vLLM imports it.

These commands install the Python inference package only; they do not compile or install Rust. Build the command separately with `cargo build --release --locked`. Activate the Python environment and use `./target/release/acemusic`, or explicitly set `ACEMUSIC_PYTHON` to its interpreter. On Windows the binary is `target\release\acemusic.exe` and Python is `.venv\Scripts\python.exe`.

### AMD GPU on Windows

Windows has no vLLM build, so the language model runs on the captured-graph runtime and the DiT and decoder on PyTorch, both from the ROCm build of PyTorch. Prepare that environment yourself: `acemusic setup` installs the NVIDIA CUDA set and stops on an AMD card instead of downloading it, because the locked Windows resolution carries neither ROCm PyTorch nor a Python 3.14 build.

The combination the release was checked with: `torch 2.14.0+rocm10.1.0` with `torchvision`/`torchaudio` at the same ROCm version, the `rocm-sdk-*` 10.1.0 wheels, CPython 3.14 x64, and `triton-windows` 3.9. Install PyTorch from the ROCm wheels for your card, then the package into the same environment:

```sh
uv venv --python 3.14
# install the ROCm build of PyTorch (torch, torchvision, torchaudio) into .venv here
uv pip install -e ".[pytorch]"
```

The extra adds `flash-linear-attention` for the DiT's gated delta rule. `causal_conv1d` is optional and reaches both the DiT's convolution and the language model's short convolution; without it both run the slower PyTorch path, and `src/tools/install_causal_conv1d_rocm_win.py` builds it against the ROCm SDK in the environment.

Then point the program at that interpreter and start the service:

```powershell
$env:ACEMUSIC_PYTHON = "$PWD\.venv\Scripts\python.exe"
./target/release/acemusic.exe service start --models /path/to/models --out /path/to/songs
```

With no `--backend` or `--lm-backend` of your own, the service pins `--backend pytorch --lm-backend nanovllm` on this machine, so the ROCm environment above is all it needs; `acemusic hardware` shows the plan it chose. Running `python -m acemusic.generate` directly leaves the choice to the interpreter instead: vLLM when it imports, else this runtime when it imports PyTorch. Loading the language model is what checks the environment: `python -c "import torch; print(torch.version.hip, torch.cuda.get_device_name(0))"` should print the HIP version and the Radeon's name.

### The `acemusic` program

`acemusic` is distributed as a native program written in Rust, separately from the Python package. It is the command line and the service: HTTP, the web page, the queue, song state, the library, prompts, settings, and starting and stopping the model processes. The models, their options and the audio work run in Python, in the environment the package is installed into. Songs and their events are JSON/JSONL files; each song also has a `session.json` beside its computation files.

```sh
acemusic service start --models /path/to/models --out /path/to/songs
# Once the models are ready, the command returns:
acemusic run "Warm jazz piano" -o piano.flac --json
```

`acemusic setup` installs the matching inference environment with uv without loading models. Local startup also prepares it when needed. `ACEMUSIC_PYTHON=/path/to/env/bin/python` selects a developer-managed interpreter. Talking to an existing service, checking status, and listing built-in examples require no local Python or setup. On Linux an AMD GPU gets the ROCm vLLM build above instead of the CUDA environment. On Windows an AMD GPU is refused: follow [AMD GPU on Windows](#amd-gpu-on-windows) and set `ACEMUSIC_PYTHON`. For that ROCm environment setup first checks for a C compiler with the C library headers, which Triton needs to build the language model's kernels; `sudo apt install gcc` provides both on Ubuntu and Debian. If the automatic installation fails, the manual route above with `ACEMUSIC_PYTHON` still works.

Building the native program needs Rust 1.89 or later ([rustup](https://rustup.rs)). End users install a prebuilt program. After `cargo build --release --locked`, package it with `python src/tools/build_native_archive.py` and install the archive with its checksum file beside it:

```sh
sh src/tools/install.sh --archive /path/to/acemusic-darwin-arm64.tar.gz   # Linux: acemusic-linux-x86_64.tar.gz
sh src/tools/install.sh --rollback      # put back the program the last install replaced
```

On Windows the archive is a zip holding `acemusic.exe`, and `install.ps1` installs it (Windows PowerShell 5.1 or PowerShell 7):

```powershell
powershell -ExecutionPolicy Bypass -File src/tools/install.ps1 -Archive C:/path/to/acemusic-windows-amd64.zip
powershell -ExecutionPolicy Bypass -File src/tools/install.ps1 -Rollback
```

Run from a source checkout without `-Archive`, `install.ps1` builds the program with `cargo build --release --locked` (Rust and the MSVC build tools) and installs the result.

Both scripts write to `~/.local/bin` (`%USERPROFILE%/.local/bin`; `--prefix DIR`, `-Prefix DIR` or `ACEMUSIC_INSTALL_DIR` choose another directory), keep the previous program, and do not touch `PATH`, shell configuration, models or songs. They install the program; `acemusic setup` prepares Python and dependencies. Supply the model files separately. A service that is running during an installation keeps the program it was started with until it is stopped and started again.

`acemusic service start` always starts a detached background process. It waits for
model readiness, then returns the terminal; Ctrl-C during that wait only exits the
client, leaving the service running. Use `acemusic serve` for foreground logs and
Ctrl-C to close that foreground service. `acemusic service stop` closes either mode.

See the [command reference](../skills/acemusic/references/cli.md) and the [service guide](../skills/acemusic/references/service.md).

## Models

All backends read one models directory: the saved setting, otherwise `models/` in a source checkout or `~/.local/share/acemusic/models/` in a package installation. `--models` overrides it. You can also set it from the page, under the directory settings.

To choose a model set and LM precision explicitly, start the service before running a song:

```sh
acemusic service start --models /path/to/models --backend mlx --bits 4
```

MLX and PyTorch/vLLM also accept individual `--target`, `--drafter`, `--dit` and `--decoder` paths. `run` uses the models loaded by that service. The [service guide](../skills/acemusic/references/service.md) covers compatible weights, backend-specific precision, ports, settings and shutdown. `acemusic download` fetches the models this computer's configuration loads, from Hugging Face or ModelScope.

| Directory | What it holds |
| --- | --- |
| `lm/` | the language model, its tokenizer and the loop weights |
| `drafter/` | the DSpark draft model that speeds the language model up |
| `dit/` | the DiT and its text tokenizer |
| `decoder/` | the audio decoder |
| `gguf/` | the converted files for the C++ backend |

On Apple silicon, MLX uses the full `drafter/`. On NVIDIA, the default vLLM configuration generates songs with the language model alone. To enable optional drafting, run `acemusic setup --with-drafter`. Setup prepares the music vocabulary locally from the full drafter and enables it for the matching language model at the next automatic service start. The reviewed release supplies the BF16 drafter in `drafter/` for these target precisions.
