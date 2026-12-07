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
import signal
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
                  win_online=True, win_disabled=False, win_check=None, retry_s=0.01,
                  handover_poll=D.HANDOVER_POLL, linux_start=D.LINUX_MODEL_LOAD, stop_pc=None):
    state = fresh_state(chapters, weights)
    sched = D.Scheduler(state, weights, {c: 1 for c in chapters}, linux_cps, win_cps,
                        run_linux, run_win, win_check=win_check, retry_s=retry_s,
                        stop_pc=stop_pc, handover_poll=handover_poll, linux_start=linux_start)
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


def test_done_chunks_tracks_progress():
    """State.done_chunks must follow the run: cached + live, never counted twice."""
    tmp = Path(tempfile.mkdtemp(prefix="dual-done-"))
    out = tmp / "out"
    (out / ".chunks").mkdir(parents=True)
    voice = tmp / "v.mp3"
    voice.write_bytes(b"voice clip" * 100)
    jobs = []
    for ch, texts in ((1, ("first line of one.", "second line of one.")),
                      (2, ("first line of two.", "second line of two."))):
        for text in texts:
            jobs.append({"chapter": ch, "id": f"{ch}-{len(jobs)}".ljust(24, "x"),
                         "text": text, "speaker": "Ann", "voice": voice, "voice_sha": "0" * 64})
    ids = {ch: [j["id"] for j in jobs if j["chapter"] == ch] for ch in (1, 2)}

    class Args:
        chapters = None
        out = None
        max_chars = 200
        retries = 2
        local_only = False
        plain = True
        no_blend = True

    dual = D.Dual(Args(), {"book": "Done", "chapters": []}, jobs, out, tmp / "plan.json")
    dual.status_file = str(tmp / "status.json")
    fresh_state([1, 2], {1: 100, 2: 100})
    D.STATE.total_chunks = dual.total_chunks()
    lin = D.STATE.machines["linux"]

    lin.chapter, lin.ch_total_chunks, lin.ch_done_chunks = 1, 2, 0
    assert dual.sync_done() == 0
    lin.ch_done_chunks = 1
    assert dual.sync_done() == 1, "a chunk the PC reports must move the book bar"
    assert D.STATE.done_chunks == 1
    lin.ch_done_chunks = 2
    assert dual.sync_done() == 2

    # chapter 1 finished here: its chunks are cached, the machine is idle -> same number
    for cid in ids[1]:
        make_wav(out / ".chunks" / f"{cid}.wav")
    dual.refresh_have(None)
    lin.chapter, lin.ch_done_chunks = None, 0
    assert dual.sync_done() == 2, "finishing a chapter must not drop or double the count"

    # chapter 2 runs again with a chunk already cached: that chunk is not counted twice
    make_wav(out / ".chunks" / f"{ids[2][0]}.wav")
    dual.refresh_have(2)
    lin.chapter, lin.ch_total_chunks, lin.ch_done_chunks = 2, 2, 1
    assert dual.sync_done() == 3, D.STATE.done_chunks
    lin.ch_done_chunks = 2
    assert dual.sync_done() == 4

    # a machine can never push the book past its total
    lin.ch_done_chunks = 99
    assert dual.sync_done() == dual.total_chunks() == 4

    # render.sh reads the same number
    dual.write_status()
    status = json.loads(Path(dual.status_file).read_text())
    assert status == {"out": str(out), "done": dual.total_chunks(), "total": 4}, status
    return "0 -> 1 -> 2 -> (finished) 2 -> 3 -> 4, capped at total, same number in the status file"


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
    seen_done = []
    real_linux, real_final = D.Dual.run_linux, D.Dual.final_pass

    # the same ids main() will compute: the plan and --max-chars are identical
    _, plan_jobs, *_ = D.load_plan(str(plan_path), {}, 200, None)
    D.assign_ids(plan_jobs)
    ids = {}
    for j in plan_jobs:
        ids.setdefault(j["chapter"], []).append(j["id"])

    def fake_linux(self, ch):
        rendered.append(ch)
        for cid in ids.get(ch, []):          # what a real chapter leaves behind
            make_wav(self.chunks_dir / f"{cid}.wav")
        seen_done.append(D.STATE.done_chunks)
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
        assert D.STATE.done_chunks == D.STATE.total_chunks > 0, (D.STATE.done_chunks, D.STATE.total_chunks)
    assert any(n > 0 for n in seen_done), f"done_chunks never moved during the run: {seen_done}"
    return (f"main finished by itself, {len(rendered)} chapters, exit {code}, "
            f"done_chunks {seen_done} -> {D.STATE.done_chunks}/{D.STATE.total_chunks}")


def test_windows_failure_fetches_the_log_tail():
    """Exit 5 on the PC: streamed output, the PC's run.log tail, and the reason must all land."""
    import types
    tmp = Path(tempfile.mkdtemp(prefix="dual-winlog-"))
    out = tmp / "out"
    (out / ".chunks").mkdir(parents=True)
    voice = tmp / "v.mp3"
    voice.write_bytes(b"voice clip" * 100)
    plan = {"book": "LogTest", "chapters": [{"title": "One", "segments": [
        {"speaker": "Ann", "voice_ref": str(voice), "text": "A line of chapter six."}]}]}
    plan_path = tmp / "plan.json"
    plan_path.write_text(json.dumps(plan))
    loaded, jobs, *_ = D.load_plan(str(plan_path), {}, 200, None)
    D.assign_ids(jobs)
    fresh_state([1], {1: 1000})

    class Args:
        chapters = None
        out = None
        max_chars = 200
        retries = 2
        local_only = False
        plain = True
        no_blend = True

    dual = D.Dual(Args(), loaded, jobs, out, plan_path)
    dual.fetch_report = lambda ch: None
    dual.pull = lambda ch: False
    dual.ssh_cmd = lambda remote: ["bash", "-c", "echo streamed-stdout-line; echo streamed-stderr-line >&2; exit 5"]
    asked = []

    def fake_win_ps(script, timeout=180):
        asked.append(script)
        return types.SimpleNamespace(returncode=0, stdout=(
            "=== 2026-12-07 16:01:21 run_chapter.ps1\n"
            "command: python render_engine.py --chapters 6\n"
            "missing plan_win.json: C:\\fullcast\\books\\nobook\\plan_win.json\n"), stderr="")

    dual.win_ps = fake_win_ps

    result = dual.run_win(1)
    assert result == "fail", result
    log = (out / "dual_winpc.log").read_text()
    assert "chapter 1 on the PC" in log, log
    assert "streamed-stdout-line" in log, "ssh stdout must be in the log"
    assert "streamed-stderr-line" in log, "ssh stderr must be in the log too"
    assert "--- PC log tail ---" in log, log
    assert "run_chapter.ps1" in log and "missing plan_win.json" in log, log
    assert asked and "run.log" in asked[0] and "-Tail 25" in asked[0], asked
    machine = D.STATE.machines["winpc"]
    assert "chapter 1: exited 5" in machine.error, machine.error
    assert "missing plan_win.json" in machine.error, machine.error
    assert any("exited 5" in text and "missing plan_win.json" in text
               for _, _, text in D.STATE.events), list(D.STATE.events)

    # no log on the PC at all: it must say so instead of inventing a reason
    dual.win_ps = lambda script, timeout=180: types.SimpleNamespace(returncode=1, stdout="", stderr="")
    assert dual.run_win(1) == "fail"
    assert "no log on the PC" in D.STATE.machines["winpc"].error, D.STATE.machines["winpc"].error
    return "exit 5: streamed out+err, PC log tail appended, reason in event/error"


def test_real_book_prediction_never_past_this_pc_alone():
    """15 chapters of 26k-50k at 17.1 vs 2.2 chars/s: two PCs must not be slower than one."""
    weights = {ch: 26000 + (ch - 1) * 1700 for ch in range(1, 16)}
    alone = sum(weights.values()) / 17.1
    split, lin_s, win_s = D.simulate_split(list(weights), weights, 17.1, 2.2)
    assert sorted(split) == list(weights), sorted(split)
    assert max(lin_s, win_s) <= alone, (max(lin_s, win_s), alone)
    win = sorted(ch for ch, who in split.items() if who == "winpc")
    assert win == list(range(16 - len(win), 16)), f"the PC must take the tail, got {win}"
    assert win, "at 2.2 chars/s it still gets one chapter"

    # the old wrong starting guess (6 chars/s): it takes more than it can finish, and the
    # endgame handover is what keeps the book from waiting on it
    split6, lin6, win6 = D.simulate_split(list(weights), weights, 17.1, 6.0)
    win6_chapters = sorted(ch for ch, who in split6.items() if who == "winpc")
    assert len(win6_chapters) > len(win), (win6_chapters, win)
    assert max(lin6, win6) <= alone + D.LINUX_MODEL_LOAD, (max(lin6, win6), alone)
    return (f"2.2: finish {max(lin_s, win_s) / 3600:.2f}h vs {alone / 3600:.2f}h alone, "
            f"PC takes {win}; 6.0 (wrong): handover keeps it at {max(lin6, win6) / 3600:.2f}h")


class ScaledWorld:
    """A scaled-down replica of the real book for the running scheduler (real threads,
    real sleeps): same speed ratio, so the decisions are the ones the real run makes."""

    def __init__(self, chapters, weights, ids, linux_cps, pc_rate, start_cps,
                 salvage=None, handover_poll=0.05, linux_start=0.2):
        self.chapters, self.weights, self.ids = chapters, weights, ids
        self.linux_cps, self.pc_rate, self.start_cps = linux_cps, pc_rate, start_cps
        self.salvage = salvage
        self.handover_poll, self.linux_start = handover_poll, linux_start
        self.track = Tracker()
        self.rendered = {}
        self.sched = None
        self.state = None
        self.chunks = D.Path(tempfile.mkdtemp(prefix="dual-hand-"))

    def run_linux(self, ch):
        self.track.enter("linux", ch)
        time.sleep(self.weights[ch] / self.linux_cps)
        self.rendered.setdefault("linux", {})[ch] = list(self.ids[ch])
        self.track.leave(ch)
        return True

    def run_win(self, ch):
        self.track.enter("winpc", ch)
        m = self.state.machines["winpc"]
        m.status = "rendering"
        total = len(self.ids[ch])
        end = time.monotonic() + self.weights[ch] / self.pc_rate
        while time.monotonic() < end:
            if self.sched.stopping == ch:      # asked to let go: like a killed child
                if self.salvage:
                    self.salvage(ch, total // 2)
                self.track.leave(ch)
                return "stopped"
            done = min(total, int(total * (1 - (end - time.monotonic()) * self.pc_rate / self.weights[ch])))
            with D.LOCK:
                m.ch_done_chunks = max(m.ch_done_chunks, done)
            time.sleep(0.01)
        self.rendered.setdefault("winpc", {})[ch] = list(self.ids[ch])
        self.track.leave(ch)
        return "ok"

    def run(self):
        self.state = fresh_state(self.chapters, self.weights)
        self.sched = D.Scheduler(self.state, self.weights, {c: len(self.ids[c]) for c in self.chapters},
                                 self.linux_cps, self.start_cps, self.run_linux, self.run_win,
                                 stop_pc=lambda: None, handover_poll=self.handover_poll,
                                 linux_start=self.linux_start)
        t0 = time.monotonic()
        self.sched.start()
        self.sched.join()
        self.elapsed = time.monotonic() - t0
        return self


def make_ids(chapters, per=5):
    return {ch: [f"c{ch}-{i}".ljust(24, "0") for i in range(per)] for ch in chapters}


def took_back_chapters(world):
    """Chapters both machines touched: the PC started them, this PC finished them."""
    by = {}
    for machine, ch in world.track.calls:
        by.setdefault(ch, set()).add(machine)
    return sorted(ch for ch, who in by.items() if who == {"linux", "winpc"})


def test_endgame_handover_when_the_pc_is_too_slow():
    """A PC that is slower than we thought must not decide the finish time.

    The starting guess says 3000 chars/s, the PC really does 150. Until it reports its
    first chunk there is nothing better to go on, so the handover can only fire once its
    live speed is known: that is one PC chunk, not a whole chapter.
    """
    chapters = list(range(1, 7))
    weights = {1: 300, 2: 300, 3: 300, 4: 300, 5: 300, 6: 6000}   # a long last chapter
    ids = make_ids(chapters, per=20)
    world = ScaledWorld(chapters, weights, ids, linux_cps=3000.0, pc_rate=150.0,
                        start_cps=3000.0).run()          # wildly optimistic start
    assert not world.track.errors, world.track.errors
    assert world.sched.exit_code() == 0, world.sched.exit_code()
    owned = Counter(ch for _, ch in world.track.calls)
    assert sorted(owned) == chapters, sorted(owned)
    handed = took_back_chapters(world)
    assert 6 in handed, handed
    assert all(n <= 2 for n in owned.values()), owned
    assert world.state.machines["winpc"].status == "done"
    assert world.sched.inflight == {}, world.sched.inflight
    alone = sum(weights.values()) / 3000.0
    first_chunk = weights[6] / 150.0 / len(ids[6])      # how long until its speed is known
    assert world.elapsed <= alone + world.linux_start + first_chunk + 1.0, (
        world.elapsed, alone, world.linux_start, first_chunk)
    return (f"finish {world.elapsed:.1f}s vs {alone:.1f}s alone + {first_chunk:.1f}s to learn "
            f"its speed + {world.linux_start}s load; took back {handed}")


def test_right_rate_means_no_handover_at_all():
    """With the PC's real speed from the start it takes only what it can finish."""
    chapters = list(range(1, 7))
    weights = {1: 300, 2: 300, 3: 300, 4: 300, 5: 300, 6: 6000}
    ids = make_ids(chapters, per=20)
    world = ScaledWorld(chapters, weights, ids, linux_cps=3000.0, pc_rate=150.0,
                        start_cps=150.0).run()
    assert not world.track.errors, world.track.errors
    assert world.sched.exit_code() == 0, world.sched.exit_code()
    assert took_back_chapters(world) == [], took_back_chapters(world)
    assert sorted(world.rendered.get("winpc", {})) == [], "it cannot finish it in time, so no"
    assert sorted(world.rendered["linux"]) == chapters
    return "correct speed: the PC claims nothing it would lose, no handover needed"


def test_handover_reuses_the_chunks_the_pc_finished():
    """Taking a chapter back must reuse what the PC already rendered, not redo it."""
    chapters = list(range(1, 4))
    weights = {1: 300, 2: 300, 3: 6000}
    ids = make_ids(chapters, per=6)
    tmp = Path(tempfile.mkdtemp(prefix="dual-hand-pull-"))
    out = tmp / "out"
    out.mkdir()
    (out / ".chunks").mkdir()
    pcside = tmp / "pcside"
    pcside.mkdir()

    class Args:
        chapters = None
        out = None
        max_chars = 200
        retries = 2
        local_only = False
        plain = True
        no_blend = True

    jobs = [{"chapter": ch, "id": cid, "text": "x" * 10, "speaker": "Ann",
             "voice": tmp / "v.mp3", "voice_sha": "0" * 64} for ch in chapters for cid in ids[ch]]
    make_wav(tmp / "v.mp3")
    dual = D.Dual(Args(), {"book": "Hand", "chapters": []}, jobs, out, tmp / "plan.json")
    dual.ssh_cmd = lambda remote: ["tar", "-cf", "-", "-C", str(pcside), "."]

    def salvage(ch, how_many):
        for cid in ids[ch][:how_many]:          # what the PC got through before it was stopped
            make_wav(pcside / f"{cid}.wav")
        dual.pull(ch)                           # the real, validated pull (tar pipe)

    world = ScaledWorld(chapters, weights, ids, linux_cps=3000.0, pc_rate=150.0,
                        start_cps=3000.0, salvage=salvage)
    world.state = fresh_state(chapters, weights)
    world.sched = D.Scheduler(world.state, world.weights, {c: len(ids[c]) for c in chapters},
                              world.linux_cps, world.start_cps,
                              lambda ch: _linux_here(dual, ids, world, ch), world.run_win,
                              stop_pc=lambda: None, handover_poll=0.05, linux_start=0.2)
    t0 = time.monotonic()
    world.sched.start()
    world.sched.join()
    world.elapsed = time.monotonic() - t0
    assert not world.track.errors, world.track.errors
    assert world.sched.exit_code() == 0, world.sched.exit_code()
    handed = took_back_chapters(world)
    assert handed == [3], handed
    kept = len(ids[3]) // 2
    assert kept == 3, kept
    assert all(cid in dual.have for cid in ids[3][:kept]), "the PC's chunks are kept, not redone"
    assert all((dual.chunks_dir / f"{cid}.wav").is_file() for cid in ids[3]), "the chapter ends up whole"
    return f"chapter 3: {kept} chunks salvaged and kept, the rest rendered here"


def _linux_here(dual, ids, world, ch):
    """This PC's runner for the salvage test: skips the chunks that are already cached."""
    world.track.enter("linux", ch)
    already = [cid for cid in ids[ch] if (dual.chunks_dir / f"{cid}.wav").is_file()]
    world.rendered.setdefault("linux", {})[ch] = list(ids[ch])
    for cid in ids[ch]:
        if cid not in already:
            make_wav(dual.chunks_dir / f"{cid}.wav")
        dual.have.add(cid)
    world.rendered.setdefault("skipped", {})[ch] = already
    world.track.leave(ch)
    return True


def test_handover_when_the_pc_is_unreachable():
    """No salvage comes back (PC gone): this PC renders it from scratch, never both at once."""
    chapters = list(range(1, 4))
    weights = {1: 300, 2: 300, 3: 6000}
    ids = make_ids(chapters, per=20)
    world = ScaledWorld(chapters, weights, ids, linux_cps=3000.0, pc_rate=150.0,
                        start_cps=3000.0, salvage=None).run()   # nothing comes back
    assert not world.track.errors, world.track.errors
    assert world.sched.exit_code() == 0, world.sched.exit_code()
    handed = took_back_chapters(world)
    assert handed == [3], handed
    assert world.rendered["linux"][3] == ids[3], "nothing was salvageable: all of it here"
    assert 3 not in world.rendered.get("winpc", {}), "the PC never finished it"
    owned = Counter(ch for _, ch in world.track.calls)
    assert all(n <= 2 for n in owned.values()), owned
    assert world.sched.inflight == {} and world.sched.stopping is None
    return f"PC gone: chapter 3 rendered here from scratch ({len(ids[3])} chunks), no overlap"


def test_saved_second_pc_rate_and_startup_order():
    tmp = Path(tempfile.mkdtemp(prefix="dual-rate-"))
    path = tmp / "speed_second_pc.json"
    assert D.saved_rate(path) is None, "nothing measured yet"
    D.save_rate(2.17, path)
    assert abs(D.saved_rate(path) - 2.17) < 1e-6
    payload = json.loads(path.read_text())
    assert payload["chars_per_sec"] == 2.17 and payload["updated"], payload
    assert D.initial_win_cps({}, path) == (2.17, "file")
    assert D.initial_win_cps({"FULLCAST_WIN_CPS": "3.5"}, path) == (3.5, "env")
    assert D.initial_win_cps({"FULLCAST_WIN_CPS": "junk"}, path) == (2.17, "file")
    empty = tmp / "nope.json"
    assert D.initial_win_cps({}, empty) == (D.DEFAULT_WIN_CPS, "default")
    assert D.DEFAULT_WIN_CPS == 2.0, "the old 6 chars/s guess was 3x too kind"
    assert D.rate_label("file") == "(measured)" and D.rate_label("default") == "(default guess)"
    return "env > measured file > 2.0 default, with (measured)/(default guess) labels"


def main():
    tests = [test_ten_chapters_no_overlap, test_windows_failure_requeues,
             test_windows_offline_at_start, test_linux_fails_out, test_both_down_exits_1,
             test_second_pc_joins_later, test_pull_keeps_only_valid_expected_chunks,
             test_predicted_split_covers_every_chapter, test_predicted_split_beats_this_pc_alone,
             test_win_plan_ids_match, test_windows_failure_fetches_the_log_tail,
             test_done_chunks_tracks_progress,
             test_real_book_prediction_never_past_this_pc_alone,
             test_endgame_handover_when_the_pc_is_too_slow,
             test_right_rate_means_no_handover_at_all,
             test_handover_reuses_the_chunks_the_pc_finished,
             test_handover_when_the_pc_is_unreachable,
             test_saved_second_pc_rate_and_startup_order,
             test_main_loop_completes]
    failed = 0
    for test in tests:
        signal.alarm(120)          # a hung scheduler must fail the test, not the run
        try:
            note = test()
            print(f"PASS  {test.__name__}  {note or ''}")
        except AssertionError as e:
            failed += 1
            print(f"FAIL  {test.__name__}  {e}")
        finally:
            signal.alarm(0)
    print(f"\n{len(tests) - failed}/{len(tests)} passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
