#!/usr/bin/env python3
"""PT-BR dubbing helper for the vodka-dub mod (README.md). Standard library only.

  dubtool.py trace <trace-*.jsonl>         phase 0: how speech lines pair with voices
  dubtool.py check <vodka-dub folder> [--max-stretch 1.25] [--todo todo.txt]
                                           phases 1-3: what the pack covers and what will be cut
"""

import argparse
import json
import statistics
import struct
import sys
from collections import Counter
from pathlib import Path


# ---------------------------------------------------------------- trace


def trace(path: Path) -> int:
    events = []
    with path.open(encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError:
                print(f"line {n}: not JSON, skipped", file=sys.stderr)
    kinds = Counter(e.get("ev") for e in events)
    print(f"{path.name}: {len(events)} events")
    for k in ("line", "start", "first", "onset", "match", "end"):
        print(f"  {k:6} {kinds.get(k, 0)}")

    firsts = [e for e in events if e.get("ev") == "first"]
    formats = Counter((e["codec"], e["channels"], e["rate"]) for e in firsts)
    print("\nvoices by codec, channels, rate:")
    for (codec, ch, rate), count in formats.most_common():
        print(f"  {codec:5} {ch} ch {rate:6} Hz  {count}")

    matches = [e for e in events if e.get("ev") == "match"]
    lines = kinds.get("line", 0)
    print(f"\nspeech lines paired with a voice: {len(matches)} of {lines}")
    for order, count in Counter(m["order"] for m in matches).most_common():
        delays = [m["delay_ms"] for m in matches if m["order"] == order]
        print(
            f"  {order:12} {count:5}  delay ms: median {statistics.median(delays):7.1f}"
            f"  max {max(delays):7.1f}"
        )
    paired = {(m["codec"], m["owner"], m["index"]) for m in matches}
    paired_formats = Counter(
        (e["codec"], e["channels"]) for e in firsts if (e["codec"], e["owner"], e["index"]) in paired
    )
    if paired_formats:
        print("  paired voices by codec and channels: " + ", ".join(
            f"{c} {ch} ch: {n}" for (c, ch), n in paired_formats.most_common()))

    ends = [e for e in events if e.get("ev") == "end"]
    outcomes = Counter(e.get("outcome", "?") for e in ends)
    print("\nvoice outcomes: " + ", ".join(f"{k} {v}" for k, v in outcomes.most_common()))
    onsets = [e["ms"] for e in events if e.get("ev") == "onset"]
    if onsets:
        print(f"first sound after voice start, ms: median {statistics.median(onsets):.1f}  max {max(onsets):.1f}")

    print("\nwhat to look at:")
    if lines and len(matches) < 0.8 * lines:
        print("  - fewer than 80% of lines paired: widen LARP_DUB_WINDOW_MS, or try LARP_DUB_SPEECH_CHANNELS=any")
    if any(m["order"] == "voice_first" for m in matches):
        print("  - some voices start before their line (prepare before play): expected, pairing handles both orders")
    if not lines:
        print("  - no speech lines: the speech hook is missing for this build (see the vodka log)")
    reused = Counter((e["codec"], e["owner"], e["index"]) for e in events if e.get("ev") == "start")
    if reused and kinds.get("end", 0) < 0.5 * sum(reused.values()):
        print("  - voices restart without stopping: one stream may carry several lines")
    return 0


# ---------------------------------------------------------------- check


def wav_info(path: Path):
    """(rate, channels, frames) of a PCM or float WAVE file."""
    data = path.read_bytes()
    if len(data) < 12 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise ValueError("not a RIFF/WAVE file")
    at, fmt, frames = 12, None, None
    while at + 8 <= len(data):
        cid, size = data[at:at + 4], struct.unpack_from("<I", data, at + 4)[0]
        body = data[at + 8:at + 8 + size]
        if cid == b"fmt ":
            tag, channels, rate = struct.unpack_from("<HHI", body, 0)
            bits = struct.unpack_from("<H", body, 14)[0]
            if tag == 0xFFFE and len(body) >= 26:
                tag = struct.unpack_from("<H", body, 24)[0]
            if (tag, bits) not in {(1, 8), (1, 16), (1, 24), (1, 32), (3, 32)}:
                raise ValueError(f"unsupported format {tag} with {bits} bits")
            fmt = (rate, channels, bits)
        elif cid == b"data":
            frames = len(body)
        at += 8 + size + (size & 1)
    if fmt is None or frames is None:
        raise ValueError("no fmt or data chunk")
    rate, channels, bits = fmt
    return rate, channels, frames // (channels * bits // 8)


def read_manifest(path: Path):
    rows = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        f = line.split("\t")
        if len(f) < 8 or f[0] == "id" or line.startswith("#"):
            continue
        try:
            row = {"id": f[0], "rate": int(f[2]), "channels": int(f[3]), "frames": int(f[4]),
                   "context": f[5], "other": f[6]}
        except ValueError:
            continue
        old = rows.get(row["id"])
        if old is None or row["frames"] > old["frames"]:
            rows[row["id"]] = row
    return rows


def check(folder: Path, max_stretch: float, todo: Path | None) -> int:
    manifest = folder / "manifest.tsv"
    if not manifest.exists():
        print(f"{manifest}: missing (play with mode = dump in dub.ini first)")
        return 1
    rows = read_manifest(manifest)
    ptbr = folder / "ptbr"
    files = {p.stem: p for p in ptbr.glob("*.wav")} if ptbr.is_dir() else {}
    missing, bad, fits, stretched, cut = [], [], [], [], []
    for row in rows.values():
        path = files.get(row["id"])
        if path is None:
            missing.append(row)
            continue
        try:
            rate, channels, frames = wav_info(path)
        except (ValueError, struct.error) as e:
            bad.append((row["id"], str(e)))
            continue
        english = row["frames"] / row["rate"]
        portuguese = frames / rate
        ratio = portuguese / english if english else float("inf")
        entry = (row["id"], english, portuguese, ratio)
        if ratio <= 1.01:
            fits.append(entry)
        elif ratio <= max_stretch:
            stretched.append(entry)
        else:
            cut.append(entry)
    extra = sorted(set(files) - set(rows))

    total = len(rows)
    done = total - len(missing)
    print(f"{folder}: {total} English lines, {done} with Portuguese ({100 * done / max(total, 1):.1f}%)")
    print(f"  fit as they are        {len(fits)}")
    print(f"  sped up (<= {max_stretch:.2f}x)    {len(stretched)}")
    print(f"  too long, end cut      {len(cut)}")
    print(f"  unreadable             {len(bad)}")
    print(f"  files not in manifest  {len(extra)}")
    for line_id, english, portuguese, ratio in sorted(cut, key=lambda e: -e[3])[:20]:
        print(f"    cut  {line_id}: {portuguese:.2f}s for {english:.2f}s ({ratio:.2f}x)")
    for line_id, error in bad[:20]:
        print(f"    bad  {line_id}: {error}")
    for line_id in extra[:20]:
        print(f"    extra {line_id}.wav")
    if todo is not None:
        todo.write_text("".join(f"{r['id']}\n" for r in missing), encoding="utf-8")
        print(f"  {len(missing)} lines still to translate listed in {todo}")
    return 0 if not bad else 2


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    t = sub.add_parser("trace", help="summarize a phase 0 trace log")
    t.add_argument("log", type=Path)
    c = sub.add_parser("check", help="check a dubbing folder")
    c.add_argument("folder", type=Path)
    c.add_argument("--max-stretch", type=float, default=1.25)
    c.add_argument("--todo", type=Path, help="write the ids without a Portuguese file here")
    args = parser.parse_args()
    if args.command == "trace":
        return trace(args.log)
    return check(args.folder, args.max_stretch, args.todo)


if __name__ == "__main__":
    sys.exit(main())
