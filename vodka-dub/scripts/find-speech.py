"""Find the dumped English lines that are speech.

Most voices the dump saves are effects and ambience. This ranks the WAV files
of a folder by how much of them Silero VAD hears as speech, and can copy the
speech files to another folder for translation. Stereo files are skipped: the
game's dialogue is mono, and stereo voices with singing are radio music.

Requires: pip install silero-vad   (it brings PyTorch)

The folder is the dump's en folder, in the VODKA install the game ran from:

    python scripts/find-speech.py <VODKA folder>/mods/vodka-dub/en
    python scripts/find-speech.py <VODKA folder>/mods/vodka-dub/en --copy-to speech --min-share 0.5
"""

import argparse
import os
import shutil
import sys
import warnings
import wave

import numpy as np

RATE = 16_000


def channels_of(path):
    with wave.open(path) as w:
        return w.getnchannels()


def load(path):
    """Mono float samples at 16 kHz, and the length in seconds."""
    with wave.open(path) as w:
        frames, channels, width, rate = w.getnframes(), w.getnchannels(), w.getsampwidth(), w.getframerate()
        raw = w.readframes(frames)
    if width == 2:
        samples = np.frombuffer(raw, "<i2").astype(np.float32) / 32768
    elif width == 4:
        samples = np.frombuffer(raw, "<f4").astype(np.float32)
    else:
        return None, 0.0
    samples = samples.reshape(-1, channels).mean(axis=1)
    count = int(len(samples) * RATE / rate)
    if count == 0:
        return None, 0.0
    samples = np.interp(np.linspace(0, len(samples) - 1, count), np.arange(len(samples)), samples)
    return samples.astype(np.float32), count / RATE


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("folder", help="folder of WAV files (the dump's en folder)")
    parser.add_argument("--top", type=int, default=50, help="how many files to list")
    parser.add_argument("--min-share", type=float, default=0.3, help="share of a file that must be speech")
    parser.add_argument("--min-speech", type=float, default=0.5, help="seconds of speech a file must have")
    parser.add_argument("--stereo", action="store_true", help="also rank stereo files (music, mostly)")
    parser.add_argument("--copy-to", help="copy the files that pass to this folder")
    args = parser.parse_args()
    if not os.path.isdir(args.folder):
        sys.exit(f"no folder {args.folder}: give the dump's en folder, <VODKA folder>/mods/vodka-dub/en")

    try:
        import torch
        from silero_vad import get_speech_timestamps, load_silero_vad
    except ImportError:
        sys.exit("silero-vad is not installed: pip install silero-vad")
    warnings.filterwarnings("ignore", category=FutureWarning)
    torch.set_num_threads(max(1, (os.cpu_count() or 2) // 2))
    model = load_silero_vad()

    rows = []
    stereo = 0
    for name in sorted(os.listdir(args.folder)):
        if not name.lower().endswith(".wav"):
            continue
        if not args.stereo and channels_of(os.path.join(args.folder, name)) > 1:
            stereo += 1
            continue
        samples, seconds = load(os.path.join(args.folder, name))
        if samples is None or seconds < 0.3:
            continue
        # Quiet lines still count: VAD sees each file at the same level.
        peak = float(np.abs(samples).max()) or 1.0
        spans = get_speech_timestamps(torch.from_numpy(samples / peak * 0.9), model, sampling_rate=RATE, threshold=0.6)
        speech = sum(s["end"] - s["start"] for s in spans) / RATE
        rows.append((speech / seconds, speech, seconds, name))

    passed = [r for r in rows if r[0] >= args.min_share and r[1] >= args.min_speech]
    passed.sort(key=lambda r: -r[1])
    if stereo:
        print(f"{stereo} stereo files skipped (music); --stereo ranks them too")
    print(f"{len(rows)} files, {len(passed)} with speech ({sum(r[1] for r in passed):.0f} s of speech)")
    for share, speech, seconds, name in passed[: args.top]:
        print(f"{share:4.0%} {speech:6.1f} s of {seconds:6.1f} s  {name}")
    if args.copy_to:
        os.makedirs(args.copy_to, exist_ok=True)
        for *_, name in passed:
            shutil.copy2(os.path.join(args.folder, name), os.path.join(args.copy_to, name))
        print(f"copied {len(passed)} files to {args.copy_to}")


if __name__ == "__main__":
    main()
