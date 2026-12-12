<h1 align="center">ACE Music V1 Flash</h1>
<h3 align="center">The producer's edition — local-first song generation, a circular workflow, and collaboration over your local network</h3>
<p align="center">
    <a href="https://github.com/audiohacking/ACE-Music-V1-Flash/releases/latest"><img src="https://img.shields.io/github/v/release/audiohacking/ACE-Music-V1-Flash?label=release" alt="Release"></a>
    <a href="https://huggingface.co/ACE-Music/ACE-Music-V1-Flash"><img src="https://img.shields.io/badge/Hugging%20Face-model-FFD21E?logo=huggingface&logoColor=black" alt="Hugging Face model"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License"></a>
</p>

**ACE Music V1 Flash — Producer Edition** is a fork of [ACE Music V1 Flash](https://github.com/ACE-Music/ACE-Music-V1-Flash), the open-weights model that streams whole songs on your own machine faster than they play: up to 10 minutes of 48 kHz stereo, sung in 30 languages or instrumental, from one prompt. This fork keeps that engine and rebuilds everything around it for the way producers actually work — a circular workflow where every song is a starting point, collaboration between the machines on your network, and per-node control of how the models run. The research stays with the original: evaluations, architecture and benchmarks live in the [original project](https://github.com/ACE-Music/ACE-Music-V1-Flash); this README is about the app.

<p align="center">
  <a href="#the-producer-workflow"><b>Workflow</b></a> ·
  <a href="#collaboration-over-your-local-network"><b>LAN</b></a> ·
  <a href="#your-node-your-parameters"><b>Node control</b></a> ·
  <a href="#install"><b>Install</b></a> ·
  <a href="#docs"><b>Docs</b></a>
</p>

## The producer workflow

The app is two panes that are always both visible — **Generate** on the left, **Library** on the right — with the transport and whatever is in progress never more than a click away. Nothing hides at any window width.

**One prompt, a whole song.** A title you choose, a description, lyrics or an explicit instrumental switch, duration, tempo, key and metre; sampler, steps and guidance for the quality-minded; batch size, concurrency and seed for the tinkerer. Generate while something is already running: songs **queue**, and the in-progress strip shows every stage with a progress bar, plus pause and stop.

**Every song is a starting point.** From any library row:

- **New version** — the same song again with a fresh seed; instant variants to choose from.
- **Continue** — the song becomes its own reference and the form suggests a longer length: extend it from where it left off.
- **Cover** — any song as a reference, with or without a transcribed score, at a strength you choose: **Literal** (follow the score exactly), **Melody** (the melody only, the harmony free) or **Style-only** (the reference supplies the vibe, the lyrics and the length).
- **Retake** — keep the first seconds, write the rest again.
- **Stem split** — vocals, drums, bass and other, into separate files.
- **Download** (FLAC, MP3, WAV) and **Delete**.

**Bring your own music.** Import existing audio — MP3, FLAC, WAV and friends — into the library from the app or `acemusic upload`, and cover from your own tracks. `acemusic edit` sets the title, lyrics and description, so a reference knows what it is.

**The score is yours.** Flash writes melody and chords in ABC notation before the audio; edit it, transcribe a reference song's score with SheetSage2, and generate from a score at the cover strength you choose.

## Collaboration over your local network

Two or more ACE Music machines on the same network find each other and share work — no cloud, no accounts.

- **Discovery.** A UDP beacon plus a subnet scan — the scan survives routers that filter multicast — hears the other nodes within seconds; a rescan button and manual entry by **hostname only** cover the rest.
- **Pairing.** Sharing is opt-in per node; enabling it mints a token that the paired nodes remember. Requests without the token are refused — fail-closed, compared in constant time, loopback exempt. A client never shares itself: it can fetch models and ask for generations without opening anything.
- **Model sharing.** Copy a peer's models instead of downloading them: files transfer with SHA-256 verification and land in exactly the layout a download would produce — copy ≡ download, byte for byte. Already-installed models are skipped.
- **Remote generation.** The laptop asks the Studio: the song renders on the more powerful node and comes back imported into your library, caption and lyrics included.
- **Client-only mode.** The extreme case: the app and the library stay on this machine, while the models and the compute live on the paired node. Nothing is downloaded, nothing is loaded, no GPU or CPU is touched — generation is routed to the node. Chosen at setup ("Use this node — no local models") or later in settings.

## Your node, your parameters

Each machine chooses — and forces — how its models run, in **Settings → "How the models run"**:

- **Language model quantization.** Automatic picks the largest precision the memory fits (bfloat16, 8-bit or 4-bit); manual pins one. Apple silicon can load a language model quantized ahead of time instead of quantizing as it loads.
- **Core passes.** The looped transformer's recurrent block runs one, two or three times per token; the choice is yours per node.
- **Audio window.** Fixed 768-frame audio workers, or the adaptive timeline.

The node's choice governs everything it renders: a remote generation request carries no parameters of its own and can never override the host's configuration. Saving a choice restarts the service with it.

## The app

- **Guided setup.** The first launch detects the hardware, recommends a configuration, and downloads the models — or copies them from a peer node — into the folder you choose.
- **All or nothing.** The desktop app and the service it started live and die together: closing the window stops the service, or keeps it in the tray — your choice. No invisible background daemons.
- **Ten languages**, and one program for every use: desktop app, web page, command line, background service with an HTTP API, and an agent skill ([skills/acemusic](skills/acemusic/SKILL.md)).

The terminal keeps the whole workflow:

| Command | What it does |
| --- | --- |
| `acemusic run DESCRIPTION` | make a song; `--lyrics-file`, `--duration`, `--seed`, `--cover SONG_OR_FILE`, `-o FILE` |
| `acemusic retake SONG --at 30` | keep the first 30 s and write the rest again |
| `acemusic upload FILE` · `acemusic edit SONG` | add existing audio to the library; change titles, lyrics and descriptions |
| `acemusic score SONG` | read, transcribe or export a song's score |
| `acemusic export SONG -o song.mp3` | save as FLAC, MP3 or WAV |
| `acemusic pause` · `resume` · `stop` | control a running generation from anywhere |
| `acemusic service start` / `stop` · `acemusic ps` | the resident service; model and task status |
| `acemusic examples` | 200 example prompts in 30 languages |

[Command line](docs/CLI.md) and the [full reference](skills/acemusic/references/cli.md) cover every option.

## Install

**macOS (Apple silicon).** The [latest release](https://github.com/audiohacking/ACE-Music-V1-Flash/releases/latest) has a `.dmg`. The app is ad-hoc signed, not notarized by Apple: if macOS says it is damaged, move it to Applications and run:

```sh
xattr -cr "/Applications/ACE Music.app"
```

**Windows and Linux.** This fork publishes the macOS DMG from its release pipeline; Windows and Linux installers are not published — build from source ([Development](docs/DEVELOPMENT.md)) or take the artifacts of the latest [Desktop and CLI packages](https://github.com/audiohacking/ACE-Music-V1-Flash/actions/workflows/desktop.yml) run.

**First launch** picks the configuration for your machine and downloads the models — about 13 GB of disk, from 8 GB of GPU memory. Apple silicon runs the MLX backend, NVIDIA the vLLM one, AMD ROCm or the captured-graph runtime, plus Moore Threads MUSA ([guide](docs/MUSA.md)) and Vulkan/CPU fallbacks. The [install guide](docs/INSTALL.md) has every machine and precision.

## Under the hood — the original project

The engine is untouched science: a looped transformer built on [Qwen3.5 2B](https://huggingface.co/Qwen/Qwen3.5-2B-Base) (24 layers used as 32, in the prelude–recurrent-block–coda layout of [Towards Looped Models Done Right](https://arxiv.org/abs/2610.23036)), a DSpark draft model proposing tokens the language model keeps, and a 2B DiT with a convolutional decoder streaming audio in overlapping windows while the song is still being written. Evaluations, the architecture in depth, the speed tables and the citation live in the [original repository](https://github.com/ACE-Music/ACE-Music-V1-Flash) — that is where the science stays.

## Docs

| Document | What it covers |
| --- | --- |
| [Install and models](docs/INSTALL.md) | every machine and precision, the 8 GB mode, installing from source, where the models go |
| [Command line](docs/CLI.md) and the [command reference](skills/acemusic/references/cli.md) | every command by task, and every option |
| [App guide](docs/APP.md) and [desktop client](docs/desktop.md) | the page and the desktop app: making, editing and covering songs, the library, settings |
| [HTTP API](docs/API.md) | every request the service accepts, with examples |
| [Covers](docs/COVER.md) | covering a song from its transcribed score |
| [Writing prompts](docs/PROMPTING.md) | how to write the description and lyrics, and the settings that override them |
| [Moore Threads GPUs](docs/MUSA.md) | preparing a MUSA environment by hand |
| [Benchmark your machine](docs/PROFILE.md) | `acemusic profile` and how to read it |
| [Development](docs/DEVELOPMENT.md) | building from source, the folders, tests and the internal interfaces |

## License and credits

The source code is licensed under the [Apache License 2.0](LICENSE); the model weights are released under the [ACE Music v1 Flash Community License Agreement](https://huggingface.co/ACE-Music/ACE-Music-V1-Flash/blob/main/LICENSE). Third-party components retain their respective licenses, listed in [Acknowledgements](docs/ACKNOWLEDGEMENTS.md).

This fork is maintained by [lmangani](https://github.com/lmangani) in the [audiohacking](https://github.com/audiohacking) organization. ACE Music V1 Flash is the work of Junmin Gong and collaborators at the [ACE Music project](https://github.com/ACE-Music/ACE-Music-V1-Flash) — the original repository carries the paper and how to cite it.