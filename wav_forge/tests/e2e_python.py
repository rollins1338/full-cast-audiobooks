#!/usr/bin/env python3
"""The Python engine on the same three tracks, for the Rust end-to-end comparison.

    python3 tests/e2e_python.py <fixtures dir> <output dir>

Prints {"wav": ..., "m4b": ...}.
"""

import json
import os
import sys
import types

try:
    import audioop  # noqa: F401
except ModuleNotFoundError:
    sys.modules["audioop"] = types.ModuleType("audioop")

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(HERE)), "wav_merger"))
import wav_merge_engine as E  # noqa: E402

base = sys.argv[1]
out_dir = sys.argv[2]
os.makedirs(out_dir, exist_ok=True)

inputs = []
for n, (rate, channels, seconds) in enumerate(
        [(24000, 1, 20.0), (24000, 1, 15.0), (44100, 2, 10.0)], start=1):
    name = f"Chapter {n:02d}.wav"
    inputs.append(dict(name=name, path=os.path.join(base, name), duration=seconds,
                       channels=channels, sampwidth=2, framerate=rate))

options = dict(tgt_framerate=24000, tgt_channels=1, tgt_sampwidth=2,
               auto_convert=True, normalize_master=False, trim_silence=False,
               trim_threshold_db=-55, headroom_db=-1.0, gain_db=0.0,
               fade_in_ms=0, fade_out_ms=0, silence_ms=500, crossfade_ms=0,
               acx_master=True, speed=1.0)

output = os.path.join(out_dir, "merged_output.wav")
ok, wav, _stats = E.do_merge(inputs, output, options, lambda *a, **k: None,
                             lambda *a, **k: None)
if not ok:
    print(json.dumps({"error": wav}))
    sys.exit(1)
m4b_ok, m4b = E.export_m4b(wav, inputs, 64, lambda *a, **k: None, merge_options=options)
if not m4b_ok:
    print(json.dumps({"error": "m4b failed", "wav": wav}))
    sys.exit(1)
print(json.dumps({"wav": wav, "m4b": m4b}))
