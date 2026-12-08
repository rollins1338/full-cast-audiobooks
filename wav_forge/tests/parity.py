#!/usr/bin/env python3
"""Command parity: the FFmpeg argv the Python engine builds, as JSON.

The Rust backend must build byte-identical commands. This script runs the real
`wav_merge_engine.py` against a capture harness (FFmpeg is never executed) and
prints every command line it would have run, per case, plus the M4B chapter
metadata. `cargo test` compares the two.

    python3 tests/parity.py [--dir <base>]

Base directory: $HOME/.cache/wav-forge-test/parity (the Rust test uses the same).
"""

import json
import os
import struct
import subprocess
import sys
import types

try:
    import audioop  # noqa: F401  (Python <= 3.12)
except ModuleNotFoundError:  # Python 3.13 dropped it; the merge path never calls it
    sys.modules["audioop"] = types.ModuleType("audioop")

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))  # the checkout root
sys.path.insert(0, os.path.join(REPO, "wav_merger"))
import wav_merge_engine as E  # noqa: E402

BASE = os.path.join(os.path.expanduser("~"), ".cache", "wav-forge-test", "parity")
if "--dir" in sys.argv:
    BASE = sys.argv[sys.argv.index("--dir") + 1]
os.makedirs(BASE, exist_ok=True)

# The same three tracks the Rust side uses: all 44.1k stereo, which is also the
# target format, so the Rust backend has nothing to convert and the argv must stay
# byte-identical to Python's. The names exercise the "Chapter N" / "Chapter N_2" rule.
FILES = [
    ("Chapter 01.wav", 44_100, 2, 20.0),
    ("Chapter 01_2.wav", 44_100, 2, 15.0),
    ("Chapter 02.wav", 44_100, 2, 10.0),
]


def ensure_wav(path, rate, channels, seconds):
    """A real, parseable file: only its header and duration matter here."""
    if os.path.exists(path) and os.path.getsize(path) > 44:
        with open(path, "rb") as fh:
            head = fh.read(28)
        if struct.unpack_from("<H", head, 22)[0] == channels and \
                struct.unpack_from("<I", head, 24)[0] == rate:
            return
    frames = int(rate * min(seconds, 0.05))
    data = b"\x00\x00" * frames * channels
    header = b"RIFF" + struct.pack("<I", 36 + len(data)) + b"WAVE"
    header += b"fmt " + struct.pack("<IHHIIHH", 16, 1, channels, rate,
                                    rate * channels * 2, channels * 2, 16)
    header += b"data" + struct.pack("<I", len(data))
    with open(path, "wb") as fh:
        fh.write(header + data)


INPUTS = []
for name, rate, channels, seconds in FILES:
    path = os.path.join(BASE, name)
    ensure_wav(path, rate, channels, seconds)
    INPUTS.append(dict(name=name, path=path, duration=seconds, channels=channels,
                       sampwidth=2, framerate=rate))

OUTPUT = os.path.join(BASE, "merged_output.wav")
LOUDNORM_LINES = [
    "[Parsed_loudnorm_0 @ 0x55d0]",
    "{",
    '  "input_i" : "-23.50",',
    '  "input_tp" : "-2.30",',
    '  "input_lra" : "7.10",',
    '  "input_thresh" : "-33.90",',
    '  "target_offset" : "0.20"',
    "}",
]

captured = []


def _touch_output(cmd):
    last = cmd[-1]
    if isinstance(last, str) and not last.startswith("-"):
        os.makedirs(os.path.dirname(os.path.abspath(last)) or ".", exist_ok=True)
        open(last, "wb").write(b"\x00" * 64)


def _fake_run(cmd, **kwargs):
    captured.append(list(cmd))
    _touch_output(cmd)
    return types.SimpleNamespace(returncode=0, stdout=b"", stderr=b"")


def _fake_live(cmd, total_dur, progress_cb, log_cb, pct_start=20, pct_end=98,
               cancel_event=None):
    run_cmd = [cmd[0], "-hide_banner", "-nostats", "-loglevel", "error",
               "-progress", "pipe:1"] + list(cmd[1:])
    captured.append(run_cmd)
    _touch_output(cmd)
    return 0, []


def _fake_capture_live(cmd, total_dur, progress_cb, log_cb, pct_start=0, pct_end=100,
                       cancel_event=None):
    run_cmd = [cmd[0], "-hide_banner", "-nostats", "-progress", "pipe:1"] + list(cmd[1:])
    captured.append(run_cmd)
    return 0, list(LOUDNORM_LINES)


E.ffmpeg_cmd = lambda *args: ["ffmpeg", *args]
E._run_ffmpeg_live = _fake_live
E._run_ffmpeg_capture_live = _fake_capture_live
E.subprocess.run = _fake_run          # _create_silence_wav


def options(**over):
    base = dict(tgt_framerate=44100, tgt_channels=2, tgt_sampwidth=2,
                auto_convert=True, normalize_master=False, trim_silence=False,
                trim_threshold_db=-55, headroom_db=-1.0, gain_db=0.0,
                fade_in_ms=0, fade_out_ms=0, silence_ms=0, crossfade_ms=0,
                acx_master=False, speed=1.0)
    base.update(over)
    return base


CASES = {
    "plain": options(),
    "gap500": options(silence_ms=500),
    "crossfade500": options(crossfade_ms=500),
    "speed_gain_trim_fades_normalize": options(
        speed=1.25, gain_db=3.0, trim_silence=True,
        fade_in_ms=1000, fade_out_ms=1000, normalize_master=True),
    "acx": options(acx_master=True),
}

RESULT = {}


def run_case(name, opts):
    del captured[:]
    ok, result, _stats = E.do_merge(INPUTS, OUTPUT, opts, lambda *a, **k: None,
                                    lambda *a, **k: None)
    RESULT[name] = {"ok": bool(ok), "output": os.path.basename(result),
                    "commands": [list(c) for c in captured]}


for case_name, case_options in CASES.items():
    run_case(case_name, case_options)

# M4B: the encode command and the exact chapter metadata text
acx = CASES["acx"]
chapters, total = E._chapter_timeline(INPUTS, acx)
meta_lines = [";FFMETADATA1\n"]
for title, start_ms, end_ms in chapters:
    meta_lines += ["[CHAPTER]\n", "TIMEBASE=1/1000\n", f"START={start_ms}\n",
                   f"END={end_ms}\n", f"title={title}\n", "\n"]

del captured[:]
wav_for_m4b = os.path.join(BASE, "merged_output_ACX_Mastered.wav")
open(wav_for_m4b, "wb").write(b"\x00" * 64)
ok_m4b, m4b_path = E.export_m4b(wav_for_m4b, INPUTS, 64, lambda *a, **k: None,
                                merge_options=acx)
RESULT["m4b"] = {
    "ok": bool(ok_m4b),
    "output": os.path.basename(m4b_path or ""),
    "commands": [list(c) for c in captured],
    "metadata": "".join(meta_lines),
    "chapters": [[title, start, end] for title, start, end in chapters],
}

print(json.dumps({"base": BASE, "cases": RESULT}, indent=1))
