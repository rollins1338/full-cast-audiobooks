#!/usr/bin/env python3
"""Render one book on two machines at once: this PC and the second PC.

Chapters are split by one scheduler: this PC takes from the front of the chapter
list, the second PC from the back, and a chapter is owned by exactly one machine at
a time. Both machines write the same chunk cache, so the second PC's chunks are
pulled back into <out>/.chunks and one local pass at the end assembles (and blends)
every chapter. Nothing is rendered twice and no chapter is ever half-Windows.

    dual_render.py PLAN [--chapters SPEC] [--out DIR] [--no-blend] [--plain]
                   [--max-chars N] [--retries N] [--dry-run] [--local-only]

Run it through `./render_dual.sh PLAN` (sleep inhibit, crash restart, preflight,
first-run setup). Ctrl+C stops both machines safely; running the same command again
resumes.

Env: FULLCAST_SECOND_PC_CONFIG (where the second PC is saved, see second_pc.py),
     FULLCAST_WIN_CPS (its speed in chars/s; overrides the measured speed),
     FULLCAST_WIN_RETRY (seconds between offline re-checks, default 300).
"""

import argparse, json, os, re, shutil, signal, subprocess, sys, threading, time
from collections import defaultdict, deque
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path

import render_engine as RE
import second_pc
from render_engine import assign_ids, chunk_ok, fmt_dur, find_voice, load_plan, slug

ROOT = RE.ROOT
ENGINE = ROOT / "render_engine.py"
WIN = "C:/fullcast"          # the second PC's root, replaced from the saved config

# The second PC's own measured speed, kept next to render_engine's speed.json.
SPEED_SECOND_PC = Path.home() / ".cache" / "full_cast_audiobooks" / "speed_second_pc.json"
DEFAULT_WIN_CPS = 2.0        # a CPU-only XTTS box; the 6 it used to assume was 3x too kind
WIN_RATE_TICK = 300.0        # while it renders, measure and save its speed this often
LIVE_MIN_SPAN = 2.0          # seconds of progress needed before a live rate is trusted
HANDOVER_POLL = 60.0         # how often the idle PC re-asks "is the second PC too slow?"
HANDOVER_FACTOR = 0.8        # take a chapter back only if clearly faster here
LINUX_MODEL_LOAD = 60.0      # the head start a chapter taken back needs on this PC


def wpath(*parts):
    """A path on the second PC for scp/tar/ssh (forward slashes are accepted there)."""
    root = str(WIN).replace("\\", "/").rstrip("/")
    return "/".join([root] + [str(p).replace("\\", "/") for p in parts])


def wps(path):
    """A Windows path for a powershell command line."""
    return path.replace("/", "\\")


# ------------------------------------------------------------------ live state

LOCK = threading.RLock()
STOP = threading.Event()
PLAIN = False
INTERRUPTED = False
STATE = None
LINUX_PROC = None


def now_ts():
    return time.strftime("%H:%M:%S")


def event(machine, text):
    """One line of history: shown in the dashboard and (plain mode) on the console."""
    entry = (now_ts(), machine, text)
    with LOCK:
        if STATE is not None:
            STATE.events.append(entry)
    if PLAIN:
        print(f"{entry[0]}  {machine:<5}  {text}", flush=True)


@dataclass
class Machine:
    status: str = "idle"          # idle · loading · rendering · pulling · offline · retry · disabled · failed · done
    device: str = ""
    chapter: int = None
    ch_done_chunks: int = 0
    ch_total_chunks: int = 0
    cps: float = None             # live, from the child's own progress line
    rate: float = None            # measured, chars per second for the last finished chapter
    last_line: str = ""
    chapters_done: list = field(default_factory=list)
    error: str = ""
    next_retry_at: float = None   # monotonic
    eta_s: float = None


@dataclass
class State:
    book: str
    out_dir: str
    started: float
    total_chapters: int
    chapter_weight: dict
    chapter_state: dict
    queue: list
    done_chunks: int
    total_chunks: int
    final: str = "waiting"        # waiting · running · done
    events: deque = field(default_factory=lambda: deque(maxlen=200))
    machines: dict = field(default_factory=lambda: {"linux": Machine(), "winpc": Machine()})


# ------------------------------------------------------------------ progress

PROG_RE = re.compile(r"\[\s*([\d.]+)%\]\s*(\d+)/(\d+) ch(\d+) (.+?) (\d+)ch ([\d.]+)s audio in ([\d.]+)s")
CPS_RE = re.compile(r"([\d.]+) chars/s")


def parse_line(line, name, ch):
    """Turn one line of a renderer's plain output into live status. Never logs book text."""
    line = line.rstrip("\n")
    if not line.strip() or STATE is None:
        return
    machine = STATE.machines[name]
    with LOCK:
        machine.last_line = line[:120]
    if "Loading XTTS-v2" in line:
        set_status(name, status="loading")
        event(name, f"chapter {ch}: loading the model")
        return
    if line.startswith("Device:"):
        set_status(name, device=line.split(":", 1)[1].strip())
        return
    m = PROG_RE.search(line)
    if m:
        pct, done, total, c, speaker, chars, audio, took = m.groups()
        took = max(float(took), 1e-3)
        with LOCK:
            machine.status = "rendering"
            machine.cps = round(int(chars) / took, 1)
            if int(c) == ch:
                machine.ch_done_chunks = min(int(done), machine.ch_total_chunks or int(total))
        event(name, f"chapter {ch}: {done}/{total} chunks, {speaker[:24]}")
        return
    m = CPS_RE.search(line)
    if m:
        set_status(name, cps=float(m.group(1)))
        return
    if line.startswith("Chapter ") and " written" in line:
        event(name, line[:100])


def machine_of(name):
    return STATE.machines[name]


def set_status(name, **kw):
    with LOCK:
        if STATE is None:
            return
        m = STATE.machines[name]
        for k, v in kw.items():
            setattr(m, k, v)


# ------------------------------------------------------------------ speeds

def saved_rate(path=None):
    """A speed file's chars_per_sec, or None."""
    try:
        return float(json.loads(Path(path or SPEED_SECOND_PC).read_text())["chars_per_sec"])
    except (OSError, ValueError, KeyError, TypeError):
        return None


def save_rate(cps, path=None):
    """Remember a measured speed, the way render_engine keeps this PC's own."""
    try:
        path = Path(path or SPEED_SECOND_PC)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps({"chars_per_sec": round(float(cps), 3),
                                    "updated": datetime.now().isoformat(timespec="seconds")}))
    except (OSError, ValueError, TypeError):
        pass


def initial_win_cps(env=None, path=None):
    """(chars/s, where it came from) for the second PC: env > measured file > default."""
    env = os.environ if env is None else env
    raw = (env.get("FULLCAST_WIN_CPS") or "").strip()
    if raw:
        try:
            value = float(raw)
            if value > 0:
                return value, "env"
        except ValueError:
            pass
    measured = saved_rate(path)
    if measured and measured > 0:
        return measured, "file"
    return DEFAULT_WIN_CPS, "default"


def rate_label(source):
    return {"file": "(measured)", "env": "(FULLCAST_WIN_CPS)"}.get(source, "(default guess)")


# ------------------------------------------------------------------ scheduler

def win_can_take(weight_ch, remaining_chars, win_cps, linux_cps, linux_dead=False):
    """Take a chapter only if the PC would finish it before Linux finishes what is left.

    `remaining_chars` is everything Linux still has to render: the queue plus the rest
    of the chapter it is on right now.
    """
    if linux_dead:
        return True
    return weight_ch / max(win_cps, 1e-6) <= remaining_chars / max(linux_cps, 1e-6)


def simulate_split(pending, weights, linux_cps, win_cps, linux_ok=True, win_ok=True,
                   linux_start=None):
    """Predict the split by simulating both clocks with the real rules.

    Two clocks, t_lin and t_win: the machine whose clock is lower acts next. Linux pops
    the front chapter and moves its clock on; the PC looks at the back chapter and takes
    it only if it would still be beating Linux to the end of the book (see win_can_take).
    When the PC may not take it, it takes nothing for the rest of the run. An endgame
    handover is modelled too: when this PC runs dry first, it may take the chapter the
    PC is still rendering, which is what keeps a slow PC from deciding the finish time.
    """
    linux_start = LINUX_MODEL_LOAD if linux_start is None else linux_start
    queue = list(pending)
    split = {}
    t_lin = t_win = 0.0
    lin_rate = max(linux_cps, 1e-6)
    win_rate = max(win_cps, 1e-6)
    pc_started = {}                        # chapter -> when the PC began it
    pc_done = not win_ok
    while queue:
        if not linux_ok and pc_done:
            break
        if linux_ok and (pc_done or t_lin <= t_win):
            ch = queue.pop(0)
            split[ch] = "linux"
            t_lin += weights[ch] / lin_rate
            continue
        ch = queue[-1]
        remaining = sum(weights[c] for c in queue)
        if linux_ok:                       # Linux's unfinished part of the chapter it is on
            remaining += max(0.0, t_lin - t_win) * lin_rate
        if win_can_take(weights[ch], remaining, win_rate, lin_rate, linux_dead=not linux_ok):
            queue.pop()
            split[ch] = "winpc"
            pc_started[ch] = t_win
            t_win += weights[ch] / win_rate
        else:
            pc_done = True                 # it would lose the race: nothing more for it
    # Endgame: this PC is free, the second PC is still on its last chapter. Is taking that
    # chapter back quicker than waiting? (Same rule the running scheduler uses.)
    if linux_ok and win_ok and pc_started and t_win > t_lin:
        ch = max(pc_started)
        began = pc_started[ch]
        if began < t_lin:                  # still rendering when this PC ran dry
            done = min(weights[ch], (t_lin - began) * win_rate)
            left = max(0.0, weights[ch] - done)
            pc_left = left / win_rate
            lin_take = left / lin_rate + linux_start
            if lin_take < pc_left * HANDOVER_FACTOR:
                split[ch] = "linux"
                freed = t_lin
                t_lin = freed + lin_take
                t_win = freed              # the PC goes idle at that moment
    return split, (t_lin if linux_ok else 0.0), (t_win if win_ok else 0.0)


def fmt_chapters(chapters):
    chapters = sorted(chapters)
    out, i = [], 0
    while i < len(chapters):
        j = i
        while j + 1 < len(chapters) and chapters[j + 1] == chapters[j] + 1:
            j += 1
        out.append(str(chapters[i]) if i == j else f"{chapters[i]}-{chapters[j]}")
        i = j + 1
    return ",".join(out) or "-"


class Scheduler:
    """Owns the queue. A chapter is removed from it the moment one machine claims it,
    so two machines can never hold the same chapter."""

    def __init__(self, state, weights, counts, linux_cps, win_cps, run_linux, run_win,
                 win_check=None, retry_s=300.0, stop_pc=None, win_secs=None,
                 win_rate_path=None, handover_poll=HANDOVER_POLL, linux_start=LINUX_MODEL_LOAD,
                 linux_ok=True):
        self.state, self.weights, self.counts = state, weights, counts
        self.linux_cps, self.win_cps = linux_cps, win_cps
        self.run_linux, self.run_win = run_linux, run_win
        self.win_check = win_check or (lambda: True)
        self.retry_s = retry_s
        self.stop_pc = stop_pc or (lambda: None)
        self.win_secs = win_secs               # render-only seconds of the last PC chapter
        self.win_rate_path = win_rate_path     # where to remember the PC's measured speed
        self.handover_poll = handover_poll
        self.linux_start = linux_start
        self.cond = threading.Condition(LOCK)
        self.inflight = {}            # chapter -> machine
        self.stopping = None          # chapter being taken back from the PC
        self.linux_dead = not linux_ok
        self.win_disabled = False
        self.win_online = True
        self.win_fails = 0
        self.threads = []
        self._marks = {}              # machine -> (time, chars of its chapter done, chapter)
        self._live = {}               # machine -> chars/s measured while it renders
        self._saved_at = 0.0

    # -- speeds --------------------------------------------------------
    def tick(self):
        """Turn each machine's chunk progress into a live speed, and save the PC's."""
        now = time.monotonic()
        with self.cond:
            for name in ("linux", "winpc"):
                m = self.state.machines[name]
                ch, total = m.chapter, m.ch_total_chunks
                if ch is None or not total:
                    self._marks.pop(name, None)
                    continue
                chars = self.weights.get(ch, 0) * min(1.0, m.ch_done_chunks / total)
                prev = self._marks.get(name)
                if prev is None or prev[2] != ch:
                    self._marks[name] = (now, chars, ch)
                    continue
                if chars > prev[1] and now - prev[0] >= LIVE_MIN_SPAN:
                    self._live[name] = (chars - prev[1]) / (now - prev[0])
                    self._marks[name] = (now, chars, ch)
            if (self.win_rate_path and self._live.get("winpc")
                    and now - self._saved_at >= WIN_RATE_TICK):
                self._saved_at = now
                save_rate(self._live["winpc"], self.win_rate_path)

    def rate(self, name):
        """What the machine is doing now, else what it last did, else the starting guess."""
        self.tick()
        live = self._live.get(name)
        if live:
            return live
        return self.state.machines[name].rate or (self.win_cps if name == "winpc" else self.linux_cps)

    # -- queue ---------------------------------------------------------
    def claim_linux(self):
        """The next chapter for this PC. When nothing is left to claim but the second PC
        is still on a chapter that would take it much longer than this PC would, that
        chapter is taken back: the PC is stopped, it releases the chapter, and it lands
        back at the front of the queue for this PC to finish (its chunks are salvaged)."""
        while True:
            stop_now = None
            with self.cond:
                if STOP.is_set() or self.linux_dead:
                    return None
                if self.state.queue:
                    ch = self.state.queue.pop(0)
                    self.inflight[ch] = "linux"
                    self.state.chapter_state[ch] = "linux"
                    self.cond.notify_all()
                    return ch
                if not self.inflight:
                    return None
                if self.stopping is not None:
                    self.cond.wait(0.5)          # the PC is letting go of it
                    continue
                stop_now = self.handover_plan()
                if stop_now is None:
                    self.cond.wait(self.handover_poll)
                    continue
                self.stopping = stop_now[0]
            ch, pc_secs, lin_secs = stop_now
            event("linux", f"chapter {ch} handed back to this pc "
                           f"(pc needed ~{fmt_dur(pc_secs)}, this pc ~{fmt_dur(lin_secs)})")
            try:
                self.stop_pc()
            except Exception as e:        # noqa: BLE001 - never let a stop kill the run
                event("linux", f"could not stop the second PC: {e}")

    def handover_plan(self):
        """(chapter, seconds the PC still needs, seconds this PC would need) or None."""
        with self.cond:
            if self.state.queue or self.linux_dead:
                return None
            ch = next((c for c, who in self.inflight.items() if who == "winpc"), None)
            if ch is None:
                return None
            m = self.state.machines["winpc"]
            if m.chapter != ch or m.status not in ("loading", "rendering") or not m.ch_total_chunks:
                return None
            left = self.weights.get(ch, 0) * (1 - min(1.0, m.ch_done_chunks / m.ch_total_chunks))
            pc_left = left / max(self.rate("winpc"), 1e-6)
            lin_take = left / max(self.rate("linux"), 1e-6) + self.linux_start
            if lin_take < pc_left * HANDOVER_FACTOR:
                return ch, pc_left, lin_take
            return None

    def linux_leftover(self):
        """Chars of the chapter Linux is rendering right now that are still missing."""
        m = self.state.machines["linux"]
        if m.chapter is None or not m.ch_total_chunks:
            return 0.0
        frac = min(1.0, max(0.0, m.ch_done_chunks / m.ch_total_chunks))
        return self.weights.get(m.chapter, 0) * (1 - frac)

    def remaining_for_pc(self):
        """What Linux still has to render: the queue plus the rest of its current chapter."""
        return sum(self.weights[c] for c in self.state.queue) + self.linux_leftover()

    def claim_win(self):
        with self.cond:
            while True:
                if STOP.is_set() or self.win_disabled or self.stopping is not None:
                    return None
                if self.state.queue:
                    ch = self.state.queue[-1]
                    if win_can_take(self.weights[ch], self.remaining_for_pc(),
                                    self.rate("winpc"), self.rate("linux"),
                                    linux_dead=self.linux_dead):
                        self.state.queue.pop()
                        self.inflight[ch] = "winpc"
                        self.state.chapter_state[ch] = "winpc"
                        self.cond.notify_all()
                        return ch
                if not self.inflight:
                    return None
                self.cond.wait(0.5)

    def finish(self, ch, machine, ok):
        with self.cond:
            self.inflight.pop(ch, None)
            if ok:
                self.state.chapter_state[ch] = "done"
                with LOCK:
                    self.state.machines[machine].chapters_done.append(ch)
            else:
                self.state.chapter_state[ch] = "pending"
                if machine == "winpc":
                    self.state.queue.append(ch)       # back of the queue
                else:
                    self.state.queue.insert(0, ch)    # front: keep going in book order
            self.cond.notify_all()

    def nothing_left(self):
        with self.cond:
            return not self.state.queue and not self.inflight

    # -- workers -------------------------------------------------------
    def _linux_loop(self):
        m = self.state.machines["linux"]
        while True:
            if STOP.is_set():
                break
            if self.linux_dead:
                set_status("linux", status="failed")
                break
            ch = self.claim_linux()
            if ch is None:
                set_status("linux", status="done", chapter=None)
                event("linux", "nothing left for this machine")
                break
            with LOCK:
                m.chapter, m.ch_done_chunks, m.ch_total_chunks = ch, 0, self.counts.get(ch, 0)
                m.status = "rendering"
            t0 = time.monotonic()
            ok = self.run_linux(ch)
            secs = max(time.monotonic() - t0, 0.1)
            if STOP.is_set():
                break
            if ok:
                self.finish(ch, "linux", True)
                self.linux_cps = self.weights[ch] / secs
                self._live.pop("linux", None)
                self._marks.pop("linux", None)
                set_status("linux", status="idle", chapter=None,
                           rate=round(self.linux_cps, 2), error="")
                event("linux", f"chapter {ch} done in {fmt_dur(secs)}")
            else:
                self.linux_dead = True
                self.finish(ch, "linux", False)
                set_status("linux", status="failed", chapter=None,
                           error="no new chunks after repeated attempts")
                event("linux", f"chapter {ch} failed; leaving everything to the Windows PC")
                break

    def _win_loop(self):
        m = self.state.machines["winpc"]
        while True:
            if STOP.is_set():
                break
            if self.win_disabled:
                set_status("winpc", status="disabled", chapter=None)
                event("winpc", "disabled for this run")
                break
            if not self.win_online:
                if self.nothing_left():
                    set_status("winpc", status="done", chapter=None)
                    break
                if self.linux_dead:      # both machines down: stop, a rerun resumes
                    set_status("winpc", status="offline", chapter=None)
                    break
                set_status("winpc", status="offline", chapter=None,
                           next_retry_at=time.monotonic() + self.retry_s)
                if STOP.wait(self.retry_s):
                    break
                if not self.win_check():
                    continue
                self.win_online = True
                set_status("winpc", status="idle", next_retry_at=None)
                event("winpc", "PC is back; resuming")
                continue
            ch = self.claim_win()
            if ch is None:
                set_status("winpc", status="done", chapter=None)
                event("winpc", "nothing left for this machine")
                break
            with LOCK:
                m.chapter, m.ch_done_chunks, m.ch_total_chunks = ch, 0, self.counts.get(ch, 0)
                m.status = "loading"
            t0 = time.monotonic()
            result = self.run_win(ch)
            secs = max(time.monotonic() - t0, 0.1)
            if STOP.is_set():
                break
            if result == "ok":
                self.finish(ch, "winpc", True)
                measured = self.win_secs() if self.win_secs else None
                secs = max(measured or secs, 0.1)
                self.win_cps = self.weights[ch] / secs
                self._live.pop("winpc", None)
                self._marks.pop("winpc", None)
                self.win_fails = 0
                if self.win_rate_path:
                    save_rate(self.win_cps, self.win_rate_path)
                set_status("winpc", status="idle", chapter=None, error="",
                           rate=round(self.win_cps, 2))
                event("winpc", f"chapter {ch} done in {fmt_dur(secs)}")
                if self.stopping == ch:          # it beat us to it: nothing to take back
                    self.stopping = None
            elif result == "stopped":
                # It let go of the chapter on request: back to the front of the queue for
                # this PC. Its chunks were salvaged by run_win, so only the rest is rendered.
                with self.cond:
                    self.inflight.pop(ch, None)
                    self.state.chapter_state[ch] = "pending"
                    if ch not in self.state.queue:
                        self.state.queue.insert(0, ch)
                    self.stopping = None
                    self._live.pop("winpc", None)
                    self._marks.pop("winpc", None)
                    self.cond.notify_all()
                set_status("winpc", status="done", chapter=None, error="")
                event("winpc", f"chapter {ch} released to this pc")
                break
            else:
                self.finish(ch, "winpc", False)
                self.win_online = False
                set_status("winpc", status="offline", chapter=None,
                           error="the PC stopped before finishing the chapter")
                event("winpc", f"chapter {ch} failed; back on the queue")
                if result == "fail":
                    self.win_fails += 1
                    if self.win_fails >= 3:
                        self.win_disabled = True
                        event("winpc", "3 failures in a row; Linux takes the rest")

    def start(self):
        for name, target in (("linux", self._linux_loop), ("winpc", self._win_loop)):
            t = threading.Thread(target=target, name=name, daemon=True)
            t.start()
            self.threads.append(t)

    def join(self):
        for t in self.threads:
            t.join()

    def exit_code(self):
        if INTERRUPTED:
            return 130
        with self.cond:
            if not self.state.queue:
                return 0
        return 1


# ------------------------------------------------------------------ the two machines

class Dual:
    def __init__(self, args, plan, jobs, out_dir, plan_path):
        self.args, self.plan, self.jobs = args, plan, jobs
        self.out_dir, self.plan_path = out_dir, plan_path
        self.book = out_dir.name
        self.max_chars = 200 if args.max_chars is None else args.max_chars
        self.retries = 2 if args.retries is None else args.retries
        self.chunks_dir = out_dir / ".chunks"
        self.incoming = out_dir / ".incoming"
        self.cfg = second_pc.load() or {}
        self.cfg.setdefault("root", "C:\\fullcast")
        self.label = self.cfg.get("label") or "second pc"
        global WIN
        WIN = self.cfg["root"]
        self.ip = None
        self.win_ok = False
        self.win_why = ""
        self.is_stopping = lambda: None    # main points this at the scheduler (handover)
        self.on_progress = None            # ... and this at scheduler.tick (live speeds)
        self.win_secs = None               # render-only seconds of the last PC chapter
        self.voice_sha = {Path(j["voice"]): j["voice_sha"] for j in jobs}
        self.chapter_jobs = defaultdict(list)
        for j in jobs:
            self.chapter_jobs[j["chapter"]].append(j)
        self.chapters = sorted(self.chapter_jobs)
        self.have = set()
        self.status_file = os.environ.get("FULLCAST_STATUS_FILE")
        self.child_env = {k: v for k, v in os.environ.items() if k != "FULLCAST_STATUS_FILE"}
        self.child_env.update({"COQUI_TOS_AGREED": "1", "PYTHONUNBUFFERED": "1"})

    # -- chunk bookkeeping ---------------------------------------------
    def refresh_have(self, ch=None):
        jobs = self.chapter_jobs[ch] if ch is not None else [j for cs in self.chapter_jobs.values() for j in cs]
        for j in jobs:
            if j["id"] not in self.have and chunk_ok(self.chunks_dir / f"{j['id']}.wav"):
                self.have.add(j["id"])
        return len(self.have)

    def chapter_done(self, ch):
        return all(j["id"] in self.have for j in self.chapter_jobs[ch])

    def total_chunks(self):
        return sum(len(v) for v in self.chapter_jobs.values())

    def done_chunks(self):
        """Chunks done: the cached ones plus the live progress of the chapters running now.

        A machine counts its own chunks (ch_done_chunks); the ones already in the cache
        for that chapter are subtracted, so a re-run or a pull can't count anything twice.
        """
        with LOCK:
            done = len(self.have)
            for name in ("linux", "winpc"):
                m = STATE.machines.get(name) if STATE is not None else None
                if m is None or m.chapter is None or not m.ch_done_chunks:
                    continue
                already = sum(1 for j in self.chapter_jobs.get(m.chapter, []) if j["id"] in self.have)
                done += max(0, m.ch_done_chunks - already)
            return min(done, self.total_chunks())

    def sync_done(self):
        """Publish the number the dashboard and render.sh read."""
        done = self.done_chunks()
        with LOCK:
            if STATE is not None:
                STATE.done_chunks = done
        return done

    def weights(self):
        return {ch: sum(len(j["text"]) for j in js if j["id"] not in self.have)
                for ch, js in self.chapter_jobs.items()}

    def write_status(self):
        if not self.status_file:
            return
        try:
            Path(self.status_file).write_text(json.dumps(
                {"out": str(self.out_dir), "done": self.done_chunks(),
                 "total": self.total_chunks()}))
        except OSError:
            pass

    # -- windows plumbing ----------------------------------------------
    def ssh_cmd(self, remote):
        return second_pc.ssh_cmd(self.cfg, self.ip) + [remote]

    def ssh(self, remote, timeout=None):
        return subprocess.run(self.ssh_cmd(remote), capture_output=True, text=True, timeout=timeout)

    def scp(self, local, remote, timeout=600):
        """Copy a file to a path inside the second PC's root, e.g. ['app', 'ids.py']."""
        if isinstance(remote, (list, tuple)):
            remote = wpath(*remote)
        target = second_pc.remote_path(self.cfg, self.ip, remote)
        return subprocess.run(second_pc.scp_cmd(self.cfg, self.ip) + [str(local), target],
                              capture_output=True, text=True, timeout=timeout)

    def win_ps(self, script, timeout=180):
        return second_pc.run_ps(self.cfg, self.ip, script, timeout=timeout)

    def win_log_tail(self, ch, lines=25):
        """The last lines of run_chapter.ps1's own log for this chapter, else ""."""
        path = wps(wpath("out", self.book, f"ch{ch:03d}", "run.log"))
        # OutputEncoding: the PC's console code page would otherwise turn the box-drawing
        # of the progress banner into bytes that are not valid UTF-8 here.
        script = ("try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch { }\n"
                  f"$p = '{path}'\n"
                  f"if (Test-Path -LiteralPath $p) {{ Get-Content -LiteralPath $p -Tail {int(lines)} -Encoding UTF8 }}")
        try:
            r = self.win_ps(script, timeout=60)
        except Exception:
            return ""
        if r.returncode != 0:
            return ""
        return "\n".join(l.rstrip() for l in (r.stdout or "").splitlines() if l.strip())

    def win_py(self):
        return wps(wpath(".venv", "Scripts", "python.exe"))

    def prepare(self):
        """Find the second PC and make it identical to us. Returns (state, reason).

        state: "ok" (it can render), "offline" (known but not answering: keep checking),
        "off" (no config / not installed: stay on this PC).
        """
        self.win_ok = False
        if self.args.local_only:
            return "off", "--local-only: rendering here"
        if not self.cfg.get("host"):
            return "off", "second PC not set up: run ./render_dual.sh --setup"
        ip = second_pc.find_host(self.cfg)
        if not ip:
            return "offline", f"{self.label} not found on the network"
        self.ip = ip
        r = self.win_ps(f"if (Test-Path '{self.win_py()}') {{ 'yes' }} else {{ 'no' }}", timeout=90)
        if r.returncode != 0:
            return "offline", f"{self.label} at {ip} is not answering ssh"
        if "yes" not in (r.stdout or ""):
            return "off", f"second PC at {ip} is not set up: run ./render_dual.sh --setup"
        ok, why = self.sync()
        if not ok:
            return "offline", why
        win_plan, voices = self.build_win_plan()
        ok, why = self.sync_voices(voices)
        if not ok:
            return "offline", why
        self.incoming.mkdir(parents=True, exist_ok=True)
        tmp = self.incoming / "plan_win.json"
        tmp.write_text(json.dumps(win_plan, indent=1, ensure_ascii=False), encoding="utf-8")
        r = self.scp(tmp, ["books", self.book, "plan_win.json"])
        tmp.unlink(missing_ok=True)
        if r.returncode != 0:
            return "offline", "cannot copy the plan to the second PC"
        ok, why = self.parity()
        event("winpc", f"parity: {why}")
        if not ok:
            return "off", why
        return "ok", f"{self.label} at {ip}, code and voices synced, parity {why}"

    def rejoin(self):
        """Called by the scheduler when the second PC may be back."""
        state, why = self.prepare()
        self.win_ok = state == "ok"
        self.win_why = why
        if self.win_ok:
            set_status("winpc", status="idle", device=self.label, error="")
            event("winpc", "second PC is back: " + why)
            return True
        if state == "off":
            event("winpc", why)
        return False

    # -- sync ----------------------------------------------------------
    def sync(self):
        dirs = "','".join(wps(p) for p in (wpath("app"), wpath("voices"),
                                           wpath("books", self.book), wpath("out", self.book)))
        r = self.win_ps(f"$null = New-Item -ItemType Directory -Force -Path '{dirs}'")
        if r.returncode != 0:
            told = " ".join((r.stderr or "").split())[:100]
            return False, f"cannot create the folders on the PC ({told or 'ssh failed'})"
        for name, local in (("render_engine.py", ROOT / "render_engine.py"),
                            ("voice_paths.py", ROOT / "voice_paths.py"),
                            ("ids.py", ROOT / "windows" / "ids.py"),
                            ("run_chapter.ps1", ROOT / "windows" / "run_chapter.ps1")):
            r = self.scp(local, ["app", name])
            if r.returncode != 0:
                told = " ".join((r.stderr or "").split())[:100]
                return False, f"cannot copy {name} to the PC ({told or 'scp failed'})"
        return True, "code synced"

    def voice_for_seg(self, seg, cast, cache):
        """Exactly render_engine.load_plan's resolve(): voice_ref, cast, voice, speaker."""
        speaker = seg.get("speaker") or "Unknown"
        for candidate in (seg.get("voice_ref"), cast.get(speaker), seg.get("voice"), speaker):
            if not candidate:
                continue
            key = str(candidate)
            if key not in cache:
                cache[key] = find_voice(key)
            if cache[key]:
                return cache[key]
            if candidate == seg.get("voice_ref"):
                break      # an explicit reference that is missing is an error, not a fallback
        raise SystemExit(f"no voice file for speaker {speaker!r} (voice_ref={seg.get('voice_ref')!r})")

    def build_win_plan(self):
        """plan_win.json: the same plan with every segment pointing at its copy on the PC."""
        plan = json.loads(json.dumps(self.plan))
        cast = plan.get("cast", {})
        cache, voices = {}, {}
        for ch in plan["chapters"]:
            for seg in ch.get("segments", []):
                voice = self.voice_for_seg(seg, cast, cache)
                sha = self.voice_sha.get(voice) or RE.file_sha(voice)
                name = f"{sha[:24]}{voice.suffix}"
                seg["voice_ref"] = wpath("voices", name)
                voices[voice] = name
        plan["cast"] = {}
        return plan, voices

    def sync_voices(self, voices):
        r = self.win_ps(f"Get-ChildItem -Name '{wps(wpath('voices'))}' -ErrorAction SilentlyContinue")
        there = set((r.stdout or "").split())
        copied = 0
        for voice, name in voices.items():
            if name in there:
                continue
            r = self.scp(voice, ["voices", name])
            if r.returncode != 0:
                return False, f"cannot copy voice {voice.name} to the PC"
            copied += 1
        return True, f"{len(voices)} voice(s), {copied} copied"

    def parity(self):
        """Mandatory: the PC must compute the same chunk ids we do, or nothing is rendered there."""
        remote = (f"{self.win_py()} {wpath('app', 'ids.py')} "
                  f"{wpath('books', self.book, 'plan_win.json')} --max-chars {self.max_chars}")
        r = self.ssh(remote, timeout=1800)
        if r.returncode != 0:
            told = " ".join(((r.stderr or "") + " " + (r.stdout or "")).split())[:160]
            return False, f"ids.py on the PC exited {r.returncode}: {told or 'no output'}"
        text = r.stdout or ""
        start = text.find("{")
        if start < 0:
            return False, "ids.py on the PC printed no JSON"
        try:
            theirs = json.loads(text[start:])
        except ValueError:
            return False, "ids.py on the PC printed unreadable JSON"
        mismatch = []
        for ch in self.chapters:
            mine = [j["id"] for j in self.chapter_jobs[ch]]
            if [str(x) for x in theirs.get(str(ch), [])] != mine:
                mismatch.append(ch)
        if mismatch:
            return False, f"parity check failed for chapters {fmt_chapters(mismatch)}"
        return True, f"{len(self.chapters)} chapter(s) match"

    # -- pulling chunks back -------------------------------------------
    def pull(self, ch):
        ids = [j["id"] for j in self.chapter_jobs.get(ch, [])]
        if not ids:
            return False
        stage = self.incoming / f"ch{ch:03d}"
        shutil.rmtree(stage, ignore_errors=True)
        stage.mkdir(parents=True, exist_ok=True)
        # `*`, not `.`: asking for `.` makes every entry start with `./`, and then the
        # `--exclude .*` pattern (which drops half-written dot-files) drops everything.
        remote = (f"tar -cf - -C {wpath('out', self.book, f'ch{ch:03d}', '.chunks')} "
                  f"--exclude .* *")
        src = dst = None
        try:
            src = subprocess.Popen(self.ssh_cmd(remote), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
            dst = subprocess.Popen(["tar", "-xf", "-", "-C", str(stage)], stdin=src.stdout,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            src.stdout.close()
            dst.wait(timeout=1800)
            src.wait(timeout=120)
        except (OSError, subprocess.SubprocessError):
            pass
        finally:
            for p in (src, dst):
                if p is not None and p.poll() is None:
                    p.kill()
        expected = set(ids)
        for f in sorted(stage.rglob("*")):
            if f.is_dir():
                continue
            name = f.name
            cid = name[:-4] if name.endswith(".wav") else None
            if not cid or cid not in expected or cid in self.have or not chunk_ok(f, deep=True):
                f.unlink(missing_ok=True)
                continue
            os.replace(f, self.chunks_dir / name)
        shutil.rmtree(stage, ignore_errors=True)
        self.refresh_have(ch)
        self.sync_done()
        missing = [i for i in ids if i not in self.have]
        return not missing

    def fetch_report(self, ch):
        """Pull the second PC's render report: its suspect chunks end up in ours."""
        tmp = self.incoming / f"ch{ch:03d}_report.json"
        try:
            self.incoming.mkdir(parents=True, exist_ok=True)
            remote = second_pc.remote_path(
                self.cfg, self.ip, wpath("out", self.book, f"ch{ch:03d}", "render_report.json"))
            r = subprocess.run(second_pc.scp_cmd(self.cfg, self.ip) + [remote, str(tmp)],
                               capture_output=True, text=True, timeout=600)
            if r.returncode != 0 or not tmp.is_file():
                return
            data = json.loads(tmp.read_text())
        except (OSError, ValueError):
            return
        finally:
            tmp.unlink(missing_ok=True)
        new = data.get("suspect_chunks") or {}
        if not new:
            return
        path = self.incoming / "winpc_suspects.json"
        try:
            cur = json.loads(path.read_text())
        except (OSError, ValueError):
            cur = {}
        for key, val in new.items():
            cur.setdefault(key, val)
        path.write_text(json.dumps(cur, indent=1, ensure_ascii=False))

    def salvage(self):
        """Anything valid an earlier run left on the PC is worth more than re-rendering it."""
        r = self.win_ps(f"Get-ChildItem -Directory -Name '{wps(wpath('out', self.book))}' "
                        f"-ErrorAction SilentlyContinue", timeout=120)
        found = 0
        for name in re.findall(r"ch(\d{3})", r.stdout or ""):
            ch = int(name)
            if ch not in self.chapter_jobs:
                continue
            if self.pull(ch):
                found += 1
                self.fetch_report(ch)
        if found:
            event("winpc", f"salvaged {found} chapter(s) from an earlier run")
        return found

    def stop_remote(self):
        """Stop only our own renderer on the PC. Nothing else is ever touched."""
        if not self.ip or not self.cfg.get("user"):
            return
        script = ("Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and "
                  "$_.CommandLine.Contains('C:\\fullcast\\app\\render_engine.py') } | "
                  "ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }")
        try:
            self.win_ps(script, timeout=60)
        except (OSError, subprocess.SubprocessError):
            pass

    # -- chapter runners ----------------------------------------------
    def linux_cmd(self, ch):
        cmd = [sys.executable, str(ENGINE), str(self.plan_path), "--chapters", str(ch), "--no-blend",
               "--plain", "--out", str(self.out_dir), "--max-chars", str(self.max_chars),
               "--retries", str(self.retries)]
        return cmd

    def run_linux(self, ch):
        """One chapter here, retried; False means Linux is out and Windows takes everything."""
        no_progress = 0
        for attempt in range(1, 4):
            before = len(self.have)
            ok = self.linux_attempt(ch)
            if ok:
                return True
            if STOP.is_set():
                return False
            self.refresh_have(ch)
            if len(self.have) > before:
                no_progress = 0
            else:
                no_progress += 1
                if no_progress >= 2:
                    event("linux", f"chapter {ch}: two attempts in a row added nothing")
                    return False
            if attempt < 3:
                event("linux", f"chapter {ch}: attempt {attempt} failed, retrying in 20s")
                if STOP.wait(20):
                    return False
                set_status("linux", status="retry")
        return False

    def linux_attempt(self, ch):
        global LINUX_PROC
        log = self.out_dir / "dual_linux.log"
        with open(log, "a", encoding="utf-8") as fh:
            fh.write(f"=== {now_ts()} chapter {ch} {self.plan_path}\n")
            fh.flush()
            try:
                proc = subprocess.Popen(self.linux_cmd(ch), stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, text=True, bufsize=1,
                                        encoding="utf-8", errors="replace",
                                        start_new_session=True, env=self.child_env)
            except OSError as e:
                event("linux", f"cannot start the renderer: {e}")
                return False
            LINUX_PROC = proc
            for line in proc.stdout:
                fh.write(line)
                fh.flush()
                parse_line(line, "linux", ch)
                self.sync_done()
                if self.on_progress:
                    self.on_progress()
                if line.strip().startswith("Chapter ") or "chunks, " in line:
                    self.write_status()
            code = proc.wait()
            LINUX_PROC = None
            fh.write(f"=== {now_ts()} chapter {ch} exit {code}\n")
        if code != 0:
            event("linux", f"chapter {ch}: renderer exited {code}")
        return code == 0

    def win_cmd(self, ch):
        return (f"powershell -NoProfile -ExecutionPolicy Bypass -File "
                f"{wps(wpath('app', 'run_chapter.ps1'))} "
                f"{self.book} {ch} {self.max_chars} {self.retries}")

    def run_win(self, ch):
        log = self.out_dir / "dual_winpc.log"
        with open(log, "a", encoding="utf-8") as fh:
            fh.write(f"=== {now_ts()} chapter {ch} on the PC\n")
            fh.flush()
            try:
                proc = subprocess.Popen(self.ssh_cmd(self.win_cmd(ch)), stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, text=True, bufsize=1,
                                        encoding="utf-8", errors="replace")
            except OSError as e:
                event("winpc", f"cannot reach the PC: {e}")
                return "offline"
            t_start = time.monotonic()
            render_start = None
            for line in proc.stdout:
                fh.write(line)
                fh.flush()
                parse_line(line, "winpc", ch)
                self.sync_done()
                if self.on_progress:
                    self.on_progress()
                if render_start is None and line.startswith("Device:"):
                    render_start = time.monotonic()      # the model is loaded: rendering now
            code = proc.wait()
            self.win_secs = max(time.monotonic() - (render_start or t_start), 1.0)
            fh.write(f"=== {now_ts()} chapter {ch} exit {code}\n")
            if code != 0:
                tail = self.win_log_tail(ch)
                if tail:
                    fh.write("--- PC log tail ---\n")
                    fh.write(tail + "\n")
                fh.flush()
        if code != 0 and self.is_stopping() == ch:
            self.pull(ch)             # salvage the chunks it did finish before letting go
            self.fetch_report(ch)
            return "stopped"
        self.fetch_report(ch)
        if code == 0:
            set_status("winpc", status="pulling")
            with LOCK:
                STATE.chapter_state[ch] = "pulling"
            event("winpc", f"chapter {ch} rendered; pulling its chunks")
            if self.pull(ch):
                self.write_status()
                return "ok"
            event("winpc", f"chapter {ch}: chunks did not all arrive")
            return "fail"
        why = tail.strip().splitlines()[-1].strip() if tail.strip() else "no log on the PC"
        if len(why) > 120:
            why = why[:117] + "..."
        set_status("winpc", error=f"chapter {ch}: exited {code} · {why}")
        event("winpc", f"chapter {ch}: exited {code} · {why}")
        self.pull(ch)          # keep what it did finish
        return "offline" if code == 255 else "fail"

    # -- final pass ----------------------------------------------------
    def merge_suspects(self):
        path = self.incoming / "winpc_suspects.json"
        try:
            new = json.loads(path.read_text())
        except (OSError, ValueError):
            return 0
        report_path = self.out_dir / "render_report.json"
        try:
            report = json.loads(report_path.read_text())
        except (OSError, ValueError):
            report = {}
        cur = report.setdefault("suspect_chunks", {})
        added = 0
        for key, val in new.items():
            if key not in cur:
                cur[key] = val
                added += 1
        report.setdefault("chapters", {})
        try:
            report_path.write_text(json.dumps(report, indent=1, ensure_ascii=False))
        except OSError:
            return 0
        return added

    def final_pass(self):
        added = self.merge_suspects()
        if added:
            event("final", f"{added} suspect chunk(s) noted from the PC")
        with LOCK:
            STATE.final = "running"
        cmd = [sys.executable, str(ENGINE), str(self.plan_path), "--plain", "--out", str(self.out_dir),
               "--max-chars", str(self.max_chars), "--retries", str(self.retries)]
        if self.args.chapters:
            cmd += ["--chapters", self.args.chapters]
        if self.args.no_blend:
            cmd += ["--no-blend"]
        event("final", "assembling and blending every chapter here")
        code = subprocess.call(cmd, env=self.child_env)
        with LOCK:
            STATE.final = "done"
        return code


# ------------------------------------------------------------------ ui

def summary_line():
    with LOCK:
        s = STATE
        lin, win = s.machines["linux"], s.machines["winpc"]
        left = sum(s.chapter_weight.get(c, 0) for c in s.queue)
        cps = (lin.rate or lin.cps or 15.0) if win.status in ("disabled", "offline") else \
            (lin.rate or lin.cps or 15.0) + (win.rate or win.cps or 6.0) / 4
        eta = left / max(cps, 0.1) if left else 0
        return (f"[{fmt_dur(time.monotonic() - s.started)}] {s.done_chunks}/{s.total_chunks} chunks · "
                f"linux {lin.status} {len(lin.chapters_done)} done · "
                f"winpc {win.status} {len(win.chapters_done)} done · "
                f"{s.total_chapters - len(s.queue)}/{s.total_chapters} chapters · ETA {fmt_dur(eta)}")


def run_ui():
    use_dash = not PLAIN and sys.stdout.isatty()
    dash = None
    if use_dash:
        try:
            import dual_dash
            dash = dual_dash
        except Exception:
            dash = None
    if dash is not None:
        dash.run(STATE, LOCK, STOP)
        return
    last = time.monotonic()
    while not STOP.wait(1.0):
        if time.monotonic() - last >= 60:
            last = time.monotonic()
            print(summary_line(), flush=True)


# ------------------------------------------------------------------ main

def out_dir_for(plan, plan_path, out):
    """Exactly render_engine.main()'s rule."""
    if out:
        d = Path(out)
    elif plan.get("book"):
        d = ROOT / "output" / slug(plan["book"])
    else:
        d = ROOT / "output" / slug(plan_path.parent.name if plan_path.stem == "plan" else plan_path.stem)
    return d.resolve()


def local_device():
    """This PC's device for the dashboard: the GPU name, else "cpu"."""
    try:
        r = subprocess.run(["nvidia-smi", "--query-gpu=name", "--format=csv,noheader"],
                           capture_output=True, text=True, timeout=8)
        name = (r.stdout or "").strip().splitlines()[0].strip()
        if r.returncode == 0 and name:
            return name
    except (OSError, subprocess.SubprocessError, IndexError):
        pass
    return "cpu"


def print_dry(dual, weights, linux_cps, win_cps, linux_src="file", win_src="file"):
    pending = [ch for ch in dual.chapters if not dual.chapter_done(ch)]
    total = sum(weights[ch] for ch in pending)
    print()
    if dual.win_ok:
        state = "ready: " + dual.win_why
    elif getattr(dual, "win_join", False):
        state = "offline: " + dual.win_why + " (it joins when it is back)"
    else:
        state = "not used: " + dual.win_why
    print(f"Second PC     : {state}")
    print(f"Rates         : this pc {linux_cps:.1f} chars/s {rate_label(linux_src)}   "
          f"second {win_cps:.1f} chars/s {rate_label(win_src)}")
    print(f"Pending       : {len(pending)} chapter(s), {total:,} chars "
          f"({len(dual.chapters) - len(pending)} already cached)")
    if not pending:
        print("Split         : nothing to render; the final pass only assembles chapters")
        return
    split, linux_s, win_s = simulate_split(pending, weights, linux_cps, win_cps,
                                           linux_ok=True, win_ok=dual.win_ok)
    lin = [ch for ch in pending if split.get(ch) == "linux"]
    win = [ch for ch in pending if split.get(ch) == "winpc"]
    print(f"Predicted split:")
    print(f"  this pc : {fmt_chapters(lin):<39} {sum(weights[c] for c in lin):>10,} chars  "
          f"~{fmt_dur(linux_s)}")
    print(f"  second  : {fmt_chapters(win):<39} {sum(weights[c] for c in win):>10,} chars  "
          f"~{fmt_dur(win_s)}")
    finish = max(linux_s, win_s)
    alone = total / max(linux_cps, 1e-6)
    if finish:
        print(f"Finish        : ~{fmt_dur(finish)} "
              f"(about {time.strftime('%a %H:%M', time.localtime(time.time() + finish))})"
              + (f"  ·  this PC alone ~{fmt_dur(alone)}" if dual.win_ok and win else ""))
    else:
        print("Finish        : now")


def on_signal(signum, frame):
    global INTERRUPTED
    INTERRUPTED = True
    STOP.set()
    proc = LINUX_PROC
    if proc is not None and proc.poll() is None:
        try:
            os.killpg(os.getpgid(proc.pid), signal.SIGINT)
        except OSError:
            pass


def main(argv=None):
    global PLAIN, STATE, STOP
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("plan")
    ap.add_argument("--chapters", help="e.g. 1-3,7 (default all)")
    ap.add_argument("--out", help="output folder (default output/<book name>)")
    ap.add_argument("--no-blend", action="store_true", help="leave the final chapters raw")
    ap.add_argument("--plain", action="store_true", help="line-by-line output instead of the dashboard")
    ap.add_argument("--max-chars", type=int, default=None)
    ap.add_argument("--retries", type=int, default=None)
    ap.add_argument("--dry-run", action="store_true", help="sync and check parity, render nothing")
    ap.add_argument("--local-only", action="store_true", help="use this laptop only")
    args = ap.parse_args(argv)
    PLAIN = args.plain

    plan_path = Path(args.plan).resolve()
    max_chars = 200 if args.max_chars is None else args.max_chars
    try:
        plan, jobs, segs, speaker_voices, wanted = load_plan(str(plan_path), {}, max_chars, args.chapters)
    except (RE.PlanError, json.JSONDecodeError, OSError) as e:
        print(f"Plan problem: {e}", file=sys.stderr)
        return 2
    if not jobs:
        print("Nothing to render (no text in the selected chapters).", file=sys.stderr)
        return 2
    assign_ids(jobs)
    out_dir = out_dir_for(plan, plan_path, args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / ".chunks").mkdir(exist_ok=True)

    dual = Dual(args, plan, jobs, out_dir, plan_path)
    win_cps, win_src = initial_win_cps()
    measured_linux = RE.estimate_cps()
    linux_cps, linux_src = ((float(measured_linux), "file") if measured_linux
                            else (15.0, "default"))
    retry_s = float(os.environ.get("FULLCAST_WIN_RETRY", "300") or 300)
    print(f"{plan.get('book') or plan_path.stem} -> {out_dir}", flush=True)

    dual.refresh_have()
    dual.write_status()

    # 2-4: is the second PC there, is it identical to us?
    state, why = dual.prepare()
    dual.win_ok = state == "ok"
    dual.win_why = why
    dual.win_join = state == "offline"
    event("winpc", why)
    if dual.win_ok:
        set_status("winpc", status="loading", device=dual.label)
        # 5: keep whatever an earlier run left on the PC
        dual.salvage()
        dual.refresh_have()
        dual.write_status()

    weights = dual.weights()
    pending = [ch for ch in dual.chapters if not dual.chapter_done(ch)]

    if args.dry_run:
        print_dry(dual, weights, linux_cps, win_cps, linux_src, win_src)
        return 0

    # 12: one State object for the dashboard
    STATE = State(book=plan.get("book") or plan_path.stem, out_dir=str(out_dir),
                  started=time.monotonic(), total_chapters=len(dual.chapters),
                  chapter_weight=weights, chapter_state={ch: ("pending" if ch in pending else "done")
                                                         for ch in dual.chapters},
                  queue=list(pending), done_chunks=0,
                  total_chunks=dual.total_chunks())
    set_status("linux", status="loading", device=local_device())
    if dual.win_ok:
        set_status("winpc", status="idle", device=dual.label)
    elif dual.win_join:
        set_status("winpc", status="offline", device=dual.label, error=dual.win_why,
                   next_retry_at=time.monotonic() + retry_s)
    else:
        set_status("winpc", status="disabled", device=dual.label, error=dual.win_why)

    dual.sync_done()          # whatever was already cached before this run
    counts = {ch: len(js) for ch, js in dual.chapter_jobs.items()}

    def window_linux(ch):
        ok = dual.run_linux(ch)
        dual.refresh_have(ch)
        dual.sync_done()
        dual.write_status()
        return ok

    def window_win(ch):
        result = dual.run_win(ch)
        dual.refresh_have()
        dual.sync_done()
        dual.write_status()
        return result

    def stop_pc():
        set_status("winpc", status="pulling", error="")
        dual.stop_remote()

    sched = Scheduler(STATE, weights, counts, linux_cps, win_cps, window_linux, window_win,
                      win_check=dual.rejoin, retry_s=retry_s,
                      stop_pc=stop_pc, win_secs=lambda: dual.win_secs,
                      win_rate_path=SPEED_SECOND_PC)
    dual.is_stopping = lambda: sched.stopping
    dual.on_progress = sched.tick
    sched.win_online = dual.win_ok
    # a second PC that is configured but asleep keeps being re-checked and joins when it
    # wakes; one that was never set up (or only --local-only) stays out of this run
    sched.win_disabled = not dual.win_ok and not dual.win_join

    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, on_signal)

    event("linux", "starting")
    sched.start()

    def watchdog():
        # the UI (dashboard or plain loop) draws until STOP is set: work out or interrupted
        sched.join()
        STOP.set()

    threading.Thread(target=watchdog, name="watchdog", daemon=True).start()
    try:
        run_ui()
    except KeyboardInterrupt:
        STOP.set()
        on_signal(signal.SIGINT, None)
    sched.join()

    if INTERRUPTED:
        event("final", "stopped; salvaging what the PC had")
        dual.stop_remote()
        if dual.win_ok:
            dual.salvage()
            dual.refresh_have()
        dual.write_status()
        print("Paused. Run the same command again to resume.", flush=True)
        return 130

    code = sched.exit_code()
    dual.refresh_have()
    dual.write_status()
    if code != 0:
        print()
        print(f"Stopped: {len(STATE.queue)} chapter(s) left and no machine able to render them.")
        print("Both PCs are down or the second PC is gone. Everything rendered so far is saved; "
              "rerunning the same command resumes.")
        return 1

    return dual.final_pass()


if __name__ == "__main__":
    sys.exit(main())
