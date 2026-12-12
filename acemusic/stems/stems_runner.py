"""Split one song into stems with demucs, running in the tools folder's own Python.

ACE Music V1 Flash does not import demucs: the daemon runs this file with the Python
of the folder named by the "tools" setting (default ``~/acemusic-tools``), whose
``.venv`` carries demucs and torch, so the two dependency sets never meet — the same
isolation the SheetSage2 runner uses. This file imports nothing from the repository.

    python stems_runner.py --song SONG.wav --out DIR [--result FILE]

Writes DIR/<stem>.wav for every stem the model produces and one JSON object
(stdout, or to --result):

    {"stems": {name: path}, "device": "...", "model": "htdemucs",
     "seconds": float, "split_seconds": float}

Weights come from the local Hugging Face cache (demucs resolves ``htdemucs`` on the
hub first); nothing is downloaded when ``adefossez/HTDemucs`` is already present.
"""

import argparse
import json
import shutil
import subprocess
import sys
import time
from pathlib import Path


def audio_seconds(path):
    """The song's length, read the way demucs reads it: FFmpeg through torchaudio."""
    try:
        import torchaudio

        info = torchaudio.info(str(path), backend="ffmpeg")
        return info.num_frames / info.sample_rate
    except Exception:
        probe = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1", str(path)],
            capture_output=True, text=True,
        )
        return float(probe.stdout.strip())


def main():
    parser = argparse.ArgumentParser(description="Split one song into stems with demucs.")
    parser.add_argument("--song", type=Path, required=True, help="the audio to separate")
    parser.add_argument("--out", type=Path, required=True, help="where the stem wav files land")
    parser.add_argument("--device", help="cuda, mps or cpu (default: the best available)")
    parser.add_argument("--model", default="htdemucs", help="demucs model name (htdemucs_6s adds guitar and piano)")
    parser.add_argument("--result", type=Path, help="write the JSON result here instead of stdout")
    args = parser.parse_args()

    import torch

    if args.device:
        device = args.device
    elif torch.cuda.is_available():
        device = "cuda"
    elif getattr(torch.backends, "mps", None) and torch.backends.mps.is_available():
        device = "mps"
    else:
        device = "cpu"

    demucs = Path(sys.executable).parent / "demucs"
    if not demucs.is_file():
        raise SystemExit(f"demucs is not installed in {demucs.parent}")
    args.out.mkdir(parents=True, exist_ok=True)

    started = time.perf_counter()
    done = subprocess.run(
        [str(demucs), "-n", args.model, "--device", device, "-o", str(args.out), str(args.song)],
        capture_output=True, text=True,
    )
    if done.returncode != 0:
        lines = (done.stderr or done.stdout or "").strip().splitlines()
        raise SystemExit("demucs failed: " + (" ".join(lines[-3:]) if lines else f"exit {done.returncode}"))

    # demucs writes OUT/<model>/<song-stem>/<name>.wav; flatten to OUT/<name>.wav so the
    # daemon can serve them without knowing the model's layout. Any stem set works.
    produced = args.out / args.model / args.song.stem
    stems = {}
    if produced.is_dir():
        for wav in sorted(produced.glob("*.wav")):
            target = args.out / wav.name
            shutil.move(str(wav), str(target))
            stems[wav.stem] = str(target)
    shutil.rmtree(args.out / args.model, ignore_errors=True)
    if not stems:
        raise SystemExit("demucs produced no stems")

    result = {
        "stems": stems,
        "device": device,
        "model": args.model,
        "seconds": audio_seconds(args.song),
        "split_seconds": round(time.perf_counter() - started, 1),
    }
    text = json.dumps(result, ensure_ascii=False)
    if args.result:
        args.result.write_text(text, encoding="utf-8")
    else:
        print(text)


if __name__ == "__main__":
    main()