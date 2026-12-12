# Desktop client and Python environment

English · [简体中文](i18n/zh/docs/desktop.md) · [日本語](i18n/ja/docs/desktop.md) · [한국어](i18n/ko/docs/desktop.md)

ACE Music keeps its desktop client, CLI, service and inference code in one repository.
The Tauri 2 client opens the existing web page from the local Rust service. The page,
HTTP API, queue, song state and model parameters are shared with browser and CLI users.

This page is about installation, the Python environment and building the client. Using the app is described in [the app guide](APP.md).

## First launch

Install the native desktop application or CLI built for your platform. The desktop
checks for a running local service first. If one is available, it connects without
installing an environment or loading another set of models.

The first time, the desktop shows its setup steps before starting anything:

1. **This computer**: the graphics card, its memory and the system memory, found without Python.
2. **How the models will run**: the configuration chosen for the card (language-model precision, streamed or staged, the memory switches), with a note when it has not been run on a card of that size. On Apple silicon the only choice is streamed or staged. "Choose my own" opens the choices; a changed choice is saved as your own and "Back to the recommendation" drops it.
3. **Model files**: the folder that holds `lm` (or `lm-int8`, `lm-int4`, `lm-fp8`, `lm-mxfp8`), `dit` and `decoder`; on Apple silicon `lm-mlx-4bit` (or `lm`), `drafter`, `dit` and `decoder`. The page says what it found there and, when the chosen precision is not installed, which one will be loaded instead. **Download the models** on the same step fetches what the chosen configuration loads, from Hugging Face or ModelScope, into that folder (or a default one when none is chosen); it shows the size first, can be stopped, and continues where it stopped. A private repository asks for an access token, which is used for the download and not saved.

"Start" saves the choices to `settings.json` (`models`, `launch`, `onboarded`) and starts the service with them; the service applies them as described in [the service guide](../skills/acemusic/references/service.md#launch-configuration-chosen-for-the-gpu). Later launches go straight to the service. The fourth step, **Start**, shows the environment setup and the service start with the time taken and the log.

Afterwards the same choices are changed from **Settings** at the top of the music page, in the desktop and in a browser alike: how the models run and the model and audio folders, saved together; the service restarts with them. **Setup…** in the application menu opens the steps again; applying them stops a running service and starts it with the new choices. The setup steps and the application menus follow the system language; the language menu at the top right of the setup steps changes both and is remembered. The music page opens in the language chosen there, and its own language menu changes the page alone.

When a local service needs to start, the native program prepares its Python runtime:

1. Find uv 0.13.12 or newer on PATH or in `~/.local/bin`.
2. If no compatible uv exists, install uv 0.13.12 privately using Astral's installer.
   This leaves shell profiles, PATH and existing uv installations unchanged.
3. Use uv to install managed Python 3.13 and the platform's dependencies from `uv.lock`.
4. Verify package imports, mark the environment ready, then start the service.

The first setup downloads Python and dependencies. Later launches reuse the verified
environment. A failed setup displays the underlying command output and can be retried.
Two clients preparing the same runtime share an installation lock.

If an installation finished but its `ready` marker was not saved, setup first checks the
existing interpreter: the executor and its core dependencies import and the backend
packages are installed. A working environment is marked ready and reused without running
uv. An incomplete one is repaired by the normal installation.

Step 3 installs the NVIDIA CUDA dependency set, except on a Linux machine whose GPU is an AMD
card: there setup installs CPython 3.14, the ROCm build of vLLM that [INSTALL.md](INSTALL.md)
names (it brings its ROCm PyTorch and AITER), then the locked packages with `--inexact` so the
CUDA builds do not replace them. No system ROCm is needed; the language model worker points
AITER at the ROCm SDK inside the PyTorch wheel. On Windows an AMD Radeon still stops setup
before anything is downloaded: there is no vLLM build for Windows and the locked Windows
resolution carries neither ROCm PyTorch nor Python 3.14. Prepare that environment once by hand
([AMD GPU on Windows](INSTALL.md#amd-gpu-on-windows)), set `ACEMUSIC_PYTHON` to its
interpreter, and both clients skip setup entirely and use it: `service start` hands the
variable to the model processes, and a desktop program launched from a shell that sets it
inherits the same choice. `acemusic setup` itself still reports the refusal there, because it
only ever prepares the managed environment.

For an AMD GPU on Linux, setup also stops before downloading when no C compiler can build a C
file that includes `<stdlib.h>`: the language model's kernels are Triton kernels, and Triton compiles a
small C launcher with `CC`, gcc or clang the first time one runs. `sudo apt install gcc`
(Ubuntu, Debian) provides both the compiler and the C library headers.

The desktop displays setup output until the service is available, then opens the
normal music page. That page displays model loading, warmup and directory settings.
Model weights are not downloaded by the environment setup; the setup steps and `acemusic download` fetch them.
GPU drivers, enough memory, and a supported OS remain necessary.

| Automatic setup | Dependencies |
| --- | --- |
| Apple silicon macOS | MLX extra |
| Windows x64 with NVIDIA GPU | vLLM extra, Windows Python 3.13/CUDA 13 package sources |
| Linux x64 with NVIDIA GPU | PyTorch and vLLM extras |
| Linux x64 with an AMD GPU | CPython 3.14, the ROCm vLLM wheel (with its ROCm PyTorch), then the locked packages with `--inexact`; the language model runs on `--lm-backend vllm` |
| Windows x64 with an AMD GPU | refused on purpose: prepare the ROCm environment and set `ACEMUSIC_PYTHON` ([AMD GPU on Windows](INSTALL.md#amd-gpu-on-windows)); the language model then runs on `--lm-backend nanovllm` |

For ROCm on Linux, mixed MLX/PyTorch, or C++, follow the [backend guide](../acemusic/backend/README.md)
and explicitly set `ACEMUSIC_PYTHON`. Automatic setup preserves the existing dependency
versions and default backend choices; it does not convert weights or choose a new model.
Optional MIDI/MusicXML converters and SheetSage2 still need their documented installation.

## Terminal use

The desktop installer includes the `acemusic` executable beside the desktop program.
It can also be installed independently with `install.sh` or `install.ps1`. Desktop
installation does not modify the shell PATH; invoke the bundled executable by its full
path, add its directory to PATH, or install the standalone CLI archive.

```sh
acemusic setup                         # prepare dependencies; no models are loaded
acemusic setup --json                  # {"ready": true, "python": "..."}
acemusic service start --models /path/to/models
acemusic run "Warm jazz piano" -o piano.flac
acemusic service stop
```

`src/tools/setup_runtime.sh` and `src/tools/setup_runtime.ps1` invoke the same setup command.
Set `ACEMUSIC_BIN` when the executable is not on PATH. `ps`, built-in examples, service
shutdown, and connections to an already running service do not run setup.

GUI and CLI share one service, on port 23765 by default; when another program holds that port the next free one up to 23784 is taken, and both find it through the address the service writes to `service.json` beside `settings.json`. `ACEMUSIC_HOST` selects another service address;
the desktop accepts only a loopback HTTP origin. CLI connections to remote services
retain their existing behavior. A service started from either client holds the models
between requests; each song does not reinstall dependencies or reload ready models.

## Desktop controls

- Closing the window stops the service when this client started it, releasing the
  models' memory, and leaves a service alone that was already running when the client
  connected (started by the CLI, for example). If the service cannot be stopped, a
  message says so and the service keeps running.
- With **Minimize to the tray when closed** (Settings on the music page, shown in the
  desktop only; saved as `close_to_tray` in `settings.json`), closing the window hides it
  instead, and the client and the service keep running.
- The tray icon is always there. A click shows the window; its menu has **Show ACE Music**,
  **Quit** (the same rule as closing the window without the tray option),
  **Quit (keep service running)** and **Stop service and quit**.
- **Close client (keep service running)** closes the app while the detached service
  remains available to the CLI or browser.
- **Stop service and quit** calls the existing graceful shutdown command. If shutdown
  fails, the client stays open and shows the error.
- **Reconnect to service** returns to the setup screen and connects or starts again.
- Audio and score downloads use the native Save As dialog. **Show last saved file**
  reveals the most recent completed download. Failed downloads preserve existing files.
- External web links open in the system browser. The served music page receives no
  native setup permissions.

## Environment locations and upgrades

| Platform | Runtime root |
| --- | --- |
| macOS | `~/Library/Application Support/acemusic/runtime` |
| Windows | `%LOCALAPPDATA%/acemusic/runtime` |
| Linux | `$XDG_DATA_HOME/acemusic/runtime`, default `~/.local/share/acemusic/runtime` |

`ACEMUSIC_RUNTIME_DIR` overrides this location for both clients. `ACEMUSIC_UV` selects
an existing uv executable explicitly; an incompatible value produces an error.

Each native build embeds its corresponding Python source and lockfile. Their content
hash names the environment directory. Upgrading a client prepares a new environment
instead of changing packages beneath an existing model process. Old environments stay
on disk; after stopping services that use them, developers may remove unused revision
directories. Songs, models and service settings keep their existing locations.

`ACEMUSIC_PYTHON` explicitly overrides managed setup for developers. Otherwise a verified
managed environment takes precedence over an unrelated activated shell environment.
Earlier installations with Python beside the native executable, and source checkouts
with `.venv`/an activated environment, retain their existing interpreter discovery.

## Build from source

Installing the Python package requires no Rust toolchain and does not install a CLI.
For Python development, use the existing platform extra, for example:

```sh
uv sync --locked --extra mlx
cargo build --locked
ACEMUSIC_PYTHON="$PWD/.venv/bin/python" ./target/debug/acemusic serve
```

Desktop developers also need the platform dependencies listed in
[Tauri prerequisites](https://v2.tauri.app/start/prerequisites/). No Node frontend build
is required: the music page and small installation screen are plain HTML/CSS/JavaScript.

```sh
cargo install tauri-cli --version '^2' --locked
python src/tools/build_desktop.py --debug --no-bundle   # compile a local development build
python src/tools/build_desktop.py                     # build native installers
```

The script builds `acemusic`, stages the target-specific Tauri sidecar, and builds the
desktop app from the same checkout. `--target` selects a Rust target. Build installers
on their target OS; a successful macOS build does not validate Windows or Linux.
The desktop has its own Cargo workspace, lockfile and target directory. This keeps
Tauri's sidecar staging from overwriting standalone CLI build products. The root
`cargo build --locked` builds only the CLI and needs no desktop/WebView dependencies.

Local Windows builds include the WebView2 offline installer. macOS uses its system
WebView; Linux requires the corresponding WebKitGTK runtime. Public releases still
need platform signing/notarization and clean-machine testing. See
[Tauri distribution](https://v2.tauri.app/distribute/).

When Python dependencies change, run `uv lock` and commit `uv.lock`. The Windows
resolution is restricted to Python 3.13 x64 because its vLLM wheel supports that target.
That lock is the NVIDIA one: it carries neither ROCm PyTorch nor the CPython 3.14 build
the Windows ROCm wheels need, which is why an AMD GPU is outside the managed environment
and uses `ACEMUSIC_PYTHON` instead of a second lock. Changing the Windows AMD route (a
different ROCm PyTorch, another Python) therefore means changing that hand-prepared
environment, not `pyproject.toml`.

## Download a CI build

In **Actions → Desktop and CLI packages → Run workflow**, select the branch,
platform and product. Each download contains one product for one platform.

| Download | Contents |
| --- | --- |
| `desktop-<target>` | macOS DMG, Windows NSIS setup EXE, or Linux DEB |
| `cli-<target>` | Native CLI archive and its matching SHA-256 file for `install.sh` or `install.ps1` |
| `cli-installer-<target>` | When the archive builder produces a single-file shell installer for macOS or Linux, it gets its own download. Extract the Actions ZIP before running the script. |

A Windows trial installer downloads WebView2 if the machine needs it. Select
**Include the offline WebView2 installer** for a machine without that access.
Its desktop artifact name ends in `-offline-webview`. **Full formats** also
produces separate MSI, RPM and AppImage downloads on the corresponding platforms.
A `v*` tag builds and checks all three platforms with full formats and offline
WebView2. The workflow uploads review artifacts; publication is separate.

### Signed installers

The desktop installers are signed when the repository that runs the workflow has the
signing secrets; without them the same workflow builds unsigned installers.

| Platform | Repository settings |
| --- | --- |
| macOS signing | secrets `APPLE_CERTIFICATE` (the Developer ID Application certificate as base64 `.p12`), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY` |
| macOS notarization | secrets `APPLE_API_ISSUER`, `APPLE_API_KEY` and `APPLE_API_PRIVATE_KEY` (the `.p8` contents) of an App Store Connect API key, or `APPLE_ID`, `APPLE_PASSWORD` (an app-specific password) and `APPLE_TEAM_ID` |
| Windows signing | variable `WINDOWS_SIGN_COMMAND`, a command that signs the file given as `%1`, and the `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_TENANT_ID` secrets it uses |

Tauri signs the application, its `acemusic` sidecar and the installer, and staples the
notarization ticket. Check a downloaded DMG with `spctl -a -vv -t install` and the app
inside it with `codesign --verify --deep --strict`; check a Windows installer with
`Get-AuthenticodeSignature`.

PRs and pushes to main run checks for the changed components. Launcher-only
changes check desktop integration on Linux. Changes to the CLI or its embedded
Python and web assets check both native consumers on all three platforms.
Installer-script changes exercise archive installation with a fixture. Desktop
packaging changes also build trial installers. The **plan** job lists the selected
tasks. Each platform caches Rust dependencies and reuses a standalone CLI only
when its build inputs, compiler, runner image, target and profile match.

## Checks before distribution

Run the repository's existing Rust, Python and HTTP compatibility tests. The runtime
tests use a fake uv and isolated temporary directories, without downloading dependencies
or starting models. Desktop Rust tests do not open a window.

Also validate each actual installer on a clean supported machine: initial setup with
and without uv; setup retry; model selection and warmup; browser/desktop/CLI sharing;
streaming audio; score/audio export; shutdown; and upgrades preserving existing songs.
The GitHub desktop workflow produces build artifacts; those artifacts are not a claim
of successful GPU or model acceptance testing.



### Publish a version

Push a version tag such as `v0.1.0` on the commit to release. The tag workflow
builds the desktop installers, CLI archives and C++ backend archives, then creates
one GitHub Release containing those files, their checksums and both install scripts.
It works in the repository where the tag is pushed. Check the Release assets before
sharing the one-line installer.
