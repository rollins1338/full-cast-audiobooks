#!/usr/bin/env python3
"""Unit tests for dual_render's scheduler, split prediction and pull logic.

    .venv/bin/python tests/test_dual_render.py

No ssh, no torch, no rendering. The scheduler is driven with fake chapter runners:
a chapter is claimed by one machine at a time and finished exactly once, a second-PC
failure puts the chapter back on the queue, a PC that is offline or not set up leaves
everything to this PC, a PC that is off at the start joins when it comes back, and a
this-PC that fails out hands everything left to the second PC. The pull test feeds a
real tar stream of good, truncated, foreign and missing chunks through the real
extraction path.
"""

import io
import json
import os
import sys
import tarfile
import tempfile
import threading
import time
import wave
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE))

# these tests must never talk to a real second PC or read the user's config
os.environ["FULLCAST_SECOND_PC_CONFIG"] = str(Path(tempfile.gettempdir()) / "no-such-second-pc.json")

import dual_render as D


# ------------------------------------------------------------------ helpers

def fresh_state(chapters, weights):
    state = D.State(book="test", out_dir="/tmp/test", started=time.monotonic(),
                    total_chapters=len(chapters), chapter_weight=dict(weights),
                    chapter_state={c: "pending" for c in chapters}, queue=list(chapters),
                    done_chunks=0, total_chunks=len(chapters))
    D.STATE = state
    D.PLAIN = False
    D.STOP.clear()
    D.INTERRUPTED = False
    return state


class Tracker:
    """Records which machine took which chapter, and refuses a second simultaneous owner."""

    def __init__(self):
        self.lock = threading.Lock()
        self.owned = {}          # chapter -> machine, while it is being rendered
        self.calls = []          # (machine, chapter) in order
        self.errors = []

    def enter(self, machine, ch):
        with self.lock:
            if ch in self.owned:
                self.errors.append(f"chapter {ch} owned by {self.owned[ch]} and {machine} at once")
            self.owned[ch] = machine
            self.calls.append((machine, ch))

    def leave(self, ch):
        with self.lock:
            self.owned.pop(ch, None)


def run_scheduler(chapters, weights, run_linux, run_win, linux_cps=20.0, win_cps=6.0,
                  win_online=True, win_disabled=False, win_check=None, retry_s=0.01):
    state = fresh_state(chapters, weights)
    sched = D.Scheduler(state, weights, {c: 1 for c in chapters}, linux_cps, win_cps,
                        run_linux, run_win, win_check=win_check, retry_s=retry_s)
    sched.win_online = win_online
    sched.win_disabled = win_disabled
    sched.start()
    sched.join()
    return state, sched


def wav_bytes(seconds=0.25):
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(24000)
        w.writeframes(b"\x00\x00" * int(24000 * seconds))
    return buf.getvalue()


def write_chunk(path, good=True):
    path.parent.mkdir(parents=True, exist_ok=True)
    data = wav_bytes() if good else wav_bytes()[:2000]     # truncated: header claims more
    path.write_bytes(data)


# ------------------------------------------------------------------ tests

def test_ten_chapters_no_overlap():
    chapters = list(range(1, 11))
    weights = {c: 1000 for c in chapters}
    track = Tracker()

    def run_linux(ch):
        track.enter("linux", ch)
        time.sleep(0.005)
        track.leave(ch)
        return True

    def run_win(ch):
        track.enter("winpc", ch)
        time.sleep(0.005)
        track.leave(ch)
        return "ok"

    state, sched = run_scheduler(chapters, weights, run_linux, run_win)
    assert not track.errors, track.errors
    assert sched.exit_code() == 0, sched.exit_code()
    assert not state.queue, state.queue
    done = Counter(ch for _, ch in track.calls)
    assert sorted(done) == chapters, sorted(done)
    assert all(n == 1 for n in done.values()), done
    assert set(state.chapter_state.values()) == {"done"}, state.chapter_state
    machines = {m for m, _ in track.calls}
    assert machines == {"linux", "winpc"}, machines
    return f"10 chapters, one render each, {Counter(m for m, _ in track.calls)}"


def test_windows_failure_requeues():
    chapters = list(range(1, 11))
    weights = {c: 1000 for c in chapters}
    track = Tracker()
    failed_once = []

    def run_linux(ch):
        track.enter("linux", ch)
        time.sleep(0.005)
        track.leave(ch)
        return True

    def run_win(ch):
        track.enter("winpc", ch)
        time.sleep(0.005)
        track.leave(ch)
        if not failed_once:                 # the first Windows chapter dies...
            failed_once.append(ch)
            return "fail"                   # ...and goes back on the queue
        return "ok"

    state, sched = run_scheduler(chapters, weights, run_linux, run_win,
                                 win_check=lambda: True, retry_s=0.01)
    assert not track.errors, track.errors
    assert sched.exit_code() == 0, sched.exit_code()
    assert not state.queue, state.queue
    bad = failed_once[0]
    attempts = [m for m, ch in track.calls if ch == bad]
    assert attempts[0] == "winpc", attempts                     # it failed on the PC
    assert len(attempts) == 2, attempts                         # then rendered once more
    done = Counter(ch for _, ch in track.calls)
    assert sorted(done) == chapters, sorted(done)
    for ch in chapters:
        if ch != bad:
            assert done[ch] == 1, (ch, done[ch])
    assert set(state.chapter_state.values()) == {"done"}, state.chapter_state
    return f"chapter {bad} failed on winpc, requeued, finished once by {attempts[1]}"


def test_windows_offline_at_start():
    chapters = list(range(1, 11))
    weights = {c: 1000 for c in chapters}
    track = Tracker()

    def run_linux(ch):
        track.enter("linux", ch)
        time.sleep(0.002)
        track.leave(ch)
        return True

    def run_win(ch):
        track.enter("winpc", ch)
        return "ok"

    state, sched = run_scheduler(chapters, weights, run_linux, run_win,
                                 win_online=False, win_check=lambda: False, retry_s=0.01)
    assert not track.errors, track.errors
    assert sched.exit_code() == 0, sched.exit_code()
    assert {m for m, _ in track.calls} == {"linux"}, track.calls
    assert sorted(ch for _, ch in track.calls) == chapters
    return f"PC never came back: all {len(chapters)} chapters here, exit 0"


def test_second_pc_joins_later():
    """Configured but off at the start: it must not be disabled, and it joins when it answers."""
    chapters = list(range(1, 11))
    weights = {c: 1000 for c in chapters}
    track = Tracker()
    checks = []

    def run_linux(ch):
        track.enter("linux", ch)
        time.sleep(0.05)                   # slow enough that the PC's two failed checks happen mid-book
        track.leave(ch)
        return True

    def run_win(ch):
        track.enter("winpc", ch)
        time.sleep(0.002)
        track.leave(ch)
        return "ok"

    def win_check():
        checks.append(1)
        return len(checks) >= 3            # it answers on the third look

    state, sched = run_scheduler(chapters, weights, run_linux, run_win, linux_cps=1.0, win_cps=100.0,
                                 win_online=False, win_disabled=False, win_check=win_check, retry_s=0.01)
    assert not track.errors, track.errors
    assert sched.exit_code() == 0, sched.exit_code()
    assert len(checks) >= 3, checks
    assert not state.queue, state.queue
    done = Counter(ch for _, ch in track.calls)
    assert sorted(done) == chapters, sorted(done)
    assert all(n == 1 for n in done.values()), done
    assert {m for m, _ in track.calls} == {"linux", "winpc"}, Counter(m for m, _ in track.calls)
    return f"PC off for 2 checks, then joined and rendered {done and sum(1 for m, _ in track.calls if m == 'winpc')} chapter(s)"


def test_linux_fails_out():
    chapters = list(range(1, 11))
    weights = {c: 1000 for c in chapters}
    track = Tracker()

    def run_linux(ch):
        track.enter("linux", ch)
        track.leave(ch)
        return False                    # Linux gives up on its first chapter

    def run_win(ch):
        track.enter("winpc", ch)
        time.sleep(0.002)
        track.leave(ch)
        return "ok"

    state, sched = run_scheduler(chapters, weights, run_linux, run_win,
                                 linux_cps=1.0, win_cps=100.0)
    assert not track.errors, track.errors
    assert sched.exit_code() == 0, sched.exit_code()
    assert not state.queue, state.queue
    done = Counter(ch for _, ch in track.calls)
    assert sorted(done) == chapters, sorted(done)
    win = {ch for m, ch in track.calls if m == "winpc"}
    assert win == set(chapters), win            # no tail rule once Linux is out
    assert sched.linux_dead is True
    return f"linux failed out: PC took all {len(win)} chapters"


def test_both_down_exits_1():
    chapters = [1, 2, 3]
    weights = {c: 1000 for c in chapters}
    track = Tracker()

    def run_linux(ch):
        track.enter("linux", ch)
        track.leave(ch)
        return False

    def run_win(ch):
        track.enter("winpc", ch)
        return "ok"

    state, sched = run_scheduler(chapters, weights, run_linux, run_win,
                                 win_online=False, win_check=lambda: False, retry_s=0.01)
    assert sched.exit_code() == 1, sched.exit_code()
    assert state.queue, "chapters should still be pending for the next run"
    return f"both machines down: exit 1 with {state.queue} still queued"


def test_pull_keeps_only_valid_expected_chunks():
    tmp = Path(tempfile.mkdtemp(prefix="dual-pull-"))
    out = tmp / "out"
    (out / ".chunks").mkdir(parents=True)
    ids = [f"{i:024x}" for i in range(1, 5)]
    jobs = [{"chapter": 3, "id": i, "text": "x" * 10, "voice": tmp / "v.wav",
             "voice_sha": "0" * 64} for i in ids]
    make_wav(tmp / "v.wav")

    class Args:
        chapters = None
        out = None
        max_chars = 200
        retries = 2
        local_only = False
        plain = True
        no_blend = True

    dual = D.Dual(Args(), {"book": "t", "chapters": []}, jobs, out, tmp / "plan.json")

    src = tmp / "remote"
    write_chunk(src / f"{ids[0]}.wav")                     # good
    write_chunk(src / f"{ids[1]}.wav", good=False)         # truncated
    (src / f"{'f' * 24}.wav").write_bytes(wav_bytes())     # someone else's chunk
    (src / "notes.txt").write_text("hello")                # not a chunk
    # ids[2] and ids[3] never arrive

    dual.ssh_cmd = lambda remote: ["tar", "-cf", "-", "-C", str(src), "."]

    ok = dual.pull(3)
    assert ok is False, "a chapter with missing chunks must not count as pulled"
    kept = sorted(p.name for p in (out / ".chunks").iterdir())
    assert kept == [f"{ids[0]}.wav"], kept
    assert not (out / ".incoming" / "ch003").exists(), "staging must be gone"

    write_chunk(src / f"{ids[1]}.wav")                     # now a good copy
    write_chunk(src / f"{ids[2]}.wav")
    write_chunk(src / f"{ids[3]}.wav")
    ok = dual.pull(3)
    assert ok is True, "every expected chunk arrived"
    kept = sorted(p.name for p in (out / ".chunks").iterdir())
    assert kept == sorted(f"{i}.wav" for i in ids), kept
    return f"pull kept exactly the valid expected chunks ({len(ids)} of {len(ids)})"


def make_wav(path, seconds=0.25):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(wav_bytes(seconds))


def test_predicted_split_covers_every_chapter():
    chapters = list(range(1, 11))
    weights = {c: 1000 + c for c in chapters}
    split, linux_s, win_s = D.simulate_split(chapters, weights, 20.0, 6.0)
    assert sorted(split) == chapters, sorted(split)
    assert set(split.values()) <= {"linux", "winpc"}, split
    split_off, linux_off, win_off = D.simulate_split(chapters, weights, 20.0, 6.0, win_ok=False)
    assert set(split_off.values()) == {"linux"} and win_off == 0
    assert linux_off > 0
    return f"dry-run split {Counter(split.values())}, no PC -> all linux"


def test_predicted_split_beats_this_pc_alone():
    """The 21 x ~23k book: two PCs must finish sooner than this one alone, and end together."""
    chapters = list(range(1, 22))
    weights = {c: 23000 + 100 * c for c in chapters}
    total = sum(weights.values())
    linux_cps, win_cps = 17.1, 6.0
    split, lin_s, win_s = D.simulate_split(chapters, weights, linux_cps, win_cps)
    alone = total / linux_cps
    assert sorted(split) == chapters, sorted(split)
    assert set(split.values()) == {"linux", "winpc"}, Counter(split.values())
    assert max(lin_s, win_s) < alone, (max(lin_s, win_s), alone)
    one_win_chapter = 23000 / win_cps
    assert abs(lin_s - win_s) <= one_win_chapter, (lin_s, win_s)
    win_chapters = sorted(ch for ch, who in split.items() if who == "winpc")
    assert win_chapters == list(range(len(chapters) - len(win_chapters) + 1, len(chapters) + 1)), \
        f"the second PC must take the tail, got {win_chapters}"
    return (f"finish {max(lin_s, win_s) / 3600:.2f}h vs {alone / 3600:.2f}h alone, "
            f"skew {abs(lin_s - win_s) / 60:.0f} min, winpc takes {len(win_chapters)} from the back")


def test_win_plan_ids_match():
    """plan_win.json must produce exactly the same chunk ids as the original plan."""
    tmp = Path(tempfile.mkdtemp(prefix="dual-plan-"))
    voice_a, voice_b = tmp / "Alpha.mp3", tmp / "Beta.mp3"
    voice_a.write_bytes(b"alpha voice clip" * 100)
    voice_b.write_bytes(b"beta voice clip" * 100)
    plan = {"book": "Parity", "cast": {"Ann": str(voice_a)},
            "chapters": [{"title": "One", "segments": [
                {"speaker": "Ann", "text": "Hello there, this is chapter one."},
                {"speaker": "Bob", "voice_ref": str(voice_b), "text": "And I reply at once."}]},
             {"title": "Two", "segments": [
                 {"speaker": "Ann", "text": "Later, quietly.", "pause_after": 1.0}]}]}
    plan_path = tmp / "plan.json"
    plan_path.write_text(json.dumps(plan))

    loaded, jobs, *_ = D.load_plan(str(plan_path), {}, 200, None)
    D.assign_ids(jobs)
    ids = {}
    for j in jobs:
        ids.setdefault(j["chapter"], []).append(j["id"])

    class Args:
        chapters = None
        out = None
        max_chars = 200
        retries = 2
        local_only = False
        plain = True
        no_blend = True

    out = tmp / "out"
    out.mkdir()
    dual = D.Dual(Args(), loaded, jobs, out, plan_path)
    win_plan, voices = dual.build_win_plan()
    assert win_plan["cast"] == {}
    by_name = {name: str(path) for path, name in voices.items()}
    for ch in win_plan["chapters"]:
        for seg in ch["segments"]:
            name = seg["voice_ref"].rsplit("/", 1)[-1]
            seg["voice_ref"] = by_name[name]        # stand in for the copy on the PC
    win_path = tmp / "plan_win.json"
    win_path.write_text(json.dumps(win_plan))
    _, win_jobs, *_ = D.load_plan(str(win_path), {}, 200, None)
    D.assign_ids(win_jobs)
    win_ids = {}
    for j in win_jobs:
        win_ids.setdefault(j["chapter"], []).append(j["id"])
    assert ids == win_ids, "plan_win.json changed the chunk ids; parity would fail"
    return f"plan_win keeps the same ids ({sum(len(v) for v in ids.values())} chunks)"


def test_main_loop_completes():
    """The whole main path (minus torch) must finish on its own and return 0."""
    tmp = Path(tempfile.mkdtemp(prefix="dual-main-"))
    voice = tmp / "v.mp3"
    voice.write_bytes(b"voice clip" * 100)
    plan = {"book": "MainLoop", "chapters": [{"title": "One", "segments": [
        {"speaker": "Ann", "voice_ref": str(voice), "text": "A line of the chapter."}]},
        {"title": "Two", "segments": [
            {"speaker": "Ann", "voice_ref": str(voice), "text": "Another line later.", "pause_after": 1.0}]}]}
    plan_path = tmp / "plan.json"
    plan_path.write_text(json.dumps(plan))
    out = tmp / "MainLoop"
    out.mkdir()
    D.STOP.clear()
    D.INTERRUPTED = False
    D.STATE = None

    rendered = []
    real_linux, real_final = D.Dual.run_linux, D.Dual.final_pass

    def fake_linux(self, ch):
        rendered.append(ch)
        return True

    def fake_final(self):
        with D.LOCK:
            D.STATE.final = "done"
        return 0

    D.Dual.run_linux, D.Dual.final_pass = fake_linux, fake_final
    def bail():
        print("FAIL  main did not finish within 60s (it hung)")
        os._exit(2)
    timer = threading.Timer(60, bail)
    timer.start()
    try:
        code = D.main([str(plan_path), "--local-only", "--plain", "--out", str(out)])
    finally:
        timer.cancel()
        D.Dual.run_linux, D.Dual.final_pass = real_linux, real_final
    assert code == 0, code
    assert sorted(rendered) == [1, 2], rendered
    with D.LOCK:
        assert D.STATE.final == "done"
        assert set(D.STATE.chapter_state.values()) == {"done"}, D.STATE.chapter_state
    return f"main finished by itself, {len(rendered)} chapters, exit {code}"


def main():
    tests = [test_ten_chapters_no_overlap, test_windows_failure_requeues,
             test_windows_offline_at_start, test_linux_fails_out, test_both_down_exits_1,
             test_second_pc_joins_later, test_pull_keeps_only_valid_expected_chunks,
             test_predicted_split_covers_every_chapter, test_predicted_split_beats_this_pc_alone,
             test_win_plan_ids_match, test_main_loop_completes]
    failed = 0
    for test in tests:
        try:
            note = test()
            print(f"PASS  {test.__name__}  {note or ''}")
        except AssertionError as e:
            failed += 1
            print(f"FAIL  {test.__name__}  {e}")
    print(f"\n{len(tests) - failed}/{len(tests)} passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
