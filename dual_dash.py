"""Live terminal dashboard for dual_render.py (this PC + a second PC).

dual_render.py owns all state and logic; this module only draws it.
Entry point: run(state, lock, stop_event), called from the main thread.
"""

import time
from datetime import datetime, timedelta

from rich.console import Group
from rich.live import Live
from rich.panel import Panel
from rich.progress_bar import ProgressBar
from rich.table import Table
from rich.text import Text

from render_engine import SPEECH_CPS, console, fmt_dur

NAMES = {"linux": "this pc", "winpc": "second pc"}
COLOR = {"linux": "green", "winpc": "cyan"}
DONE_COLOR = {"linux": "#3f9a6a", "winpc": "#2f8790"}
STATUS = {  # status -> (dot style, label)
    "idle": ("dim", "idle"), "loading": ("yellow", "loading model"), "rendering": (None, "rendering"),
    "pulling": ("cyan", "copying chunks back"), "offline": ("yellow", "offline"),
    "retry": ("yellow", "retrying"), "disabled": ("red", "left out for this run"),
    "failed": ("red", "stopped after repeated crashes"), "done": ("dim", "finished"),
}
QUEUED, FAILED, EARLIER = "#4a4e57", "red", "#2e4a3b"


def ranges(nums):
    """[1,2,3,5,9,10] -> '1–3, 5, 9–10'."""
    nums = sorted(set(nums))
    out, start = [], None
    for i, n in enumerate(nums):
        if start is None:
            start = n
        if i + 1 == len(nums) or nums[i + 1] != n + 1:
            out.append(str(n) if n == start else f"{start}–{n}")
            start = None
    return ", ".join(out)


def speed(m):
    """Live chars/s, falling back to the last measured per-chapter rate."""
    return m.cps or m.rate or 0


def active(m):
    return m.status in ("loading", "rendering", "pulling", "idle")


def remaining_chars(state, m=None):
    """Characters still to render: queued chapters plus what's left of the chapters in progress."""
    left = sum(state.chapter_weight.get(ch, 0) for ch in state.queue)
    for mm in state.machines.values():
        if mm.chapter and mm.status in ("loading", "rendering") and (m is None or mm is m):
            frac = mm.ch_done_chunks / mm.ch_total_chunks if mm.ch_total_chunks else 0
            left += state.chapter_weight.get(mm.chapter, 0) * (1 - frac)
    return left


def chapter_eta(state, m):
    if not m.chapter or not m.ch_total_chunks or not speed(m):
        return None
    frac = m.ch_done_chunks / m.ch_total_chunks
    return state.chapter_weight.get(m.chapter, 0) * (1 - frac) / speed(m)


def overview(state):
    elapsed = time.monotonic() - state.started
    total_ch = state.total_chapters
    done_ch = sum(1 for s in state.chapter_state.values() if s == "done")
    lin, win = state.machines["linux"], state.machines["winpc"]
    combined = sum(speed(m) for m in (lin, win) if active(m))
    left = remaining_chars(state)
    eta = left / combined if combined else None

    bar = Table.grid(padding=(0, 1), expand=True)
    bar.add_column(width=6); bar.add_column(ratio=1); bar.add_column(justify="right", width=8)
    pct = 100 * state.done_chunks / max(state.total_chunks, 1)
    bar.add_row("[bold]Book", ProgressBar(total=max(state.total_chunks, 1), completed=state.done_chunks),
                f"[bold]{pct:5.1f}%")

    line1 = Text.from_markup(
        f"[dim]chapters[/] {done_ch}/{total_ch}  [dim]·  chunks[/] {state.done_chunks:,}/{state.total_chunks:,}"
        f"  [dim]·  elapsed[/] {fmt_dur(elapsed)}  [dim]·  ETA[/] [bold]{fmt_dur(eta) if eta else '…'}[/]"
        + (f" [dim](done ~{datetime.now() + timedelta(seconds=eta):%a %H:%M})[/]" if eta else ""))
    line2 = Text.from_markup(f"[dim]combined[/] {combined:.1f} chars/s  [dim]·  {combined / SPEECH_CPS:.2f}x realtime[/]")
    if active(win) and speed(lin) and eta:
        line2.append_text(Text.from_markup(f"  [dim]·  this pc alone:[/] {fmt_dur(left / speed(lin))} [dim]more[/]"))
    if state.final != "waiting":
        line2 = Text.from_markup("[bold]final pass[/] [dim]running on this pc: joining chapters and voice blend…[/]"
                                 if state.final == "running" else "[bold green]final pass done")
    title = f"[bold]{state.book or 'Audiobook'}[/] · two PCs"
    return Panel(Group(bar, line1, line2), title=title, title_align="left", border_style="blue")


def machine_panel(state, key):
    m = state.machines[key]
    name, color = NAMES[key], COLOR[key]
    dot, label = STATUS.get(m.status, ("dim", m.status))
    dot = dot or color
    border = {"offline": "yellow", "retry": "yellow", "disabled": "red", "failed": "red"}.get(m.status, color)
    device = (m.device or ("…" if key == "linux" else "not connected")).replace("NVIDIA GeForce ", "")
    title = f"[bold {border}]{name}[/] [dim]·[/] [{border}]{device}[/]"

    rows = []
    head = Text.from_markup(f"[{dot}]●[/] {label}")
    if m.chapter and m.status in ("loading", "rendering", "pulling", "retry"):
        head.append(f"  ch {m.chapter}", style="bold")
    rows.append(head)

    if m.status in ("offline", "disabled", "failed"):
        if m.status == "offline" and m.next_retry_at:
            wait = max(0, int(m.next_retry_at - time.monotonic()))
            rows.append(Text.from_markup(f"[dim]next check in[/] {wait // 60}:{wait % 60:02d}"))
        if m.error:
            rows.append(Text(m.error, style="dim", overflow="ellipsis", no_wrap=True))
        other = "second pc" if key == "linux" else "this pc"
        rows.append(Text(f"{other} keeps going alone" + ("; rejoins on its own" if m.status == "offline" else ""),
                         style="dim"))
    elif m.chapter and m.ch_total_chunks:
        pct = 100 * m.ch_done_chunks / m.ch_total_chunks
        bar = Table.grid(padding=(0, 1), expand=True)
        bar.add_column(ratio=1); bar.add_column(justify="right", width=5)
        bar.add_row(ProgressBar(total=m.ch_total_chunks, completed=m.ch_done_chunks,
                                complete_style=color, finished_style=color), f"{pct:.0f}%")
        rows.append(bar)
        ce = chapter_eta(state, m)
        rows.append(Text.from_markup(f"[dim]chunks[/] {m.ch_done_chunks}/{m.ch_total_chunks}"
                                     + (f"  [dim]·  ch ETA[/] {fmt_dur(ce)}" if ce else "")))
    if m.status not in ("offline", "disabled", "failed") and speed(m):
        rows.append(Text.from_markup(f"{speed(m):.1f} chars/s  [dim]·  {speed(m) / SPEECH_CPS:.2f}x[/]"))
    rows.append(Text.from_markup(f"[dim]done[/] {ranges(m.chapters_done) or 'none yet'}"))
    if m.last_line and m.status == "rendering":
        rows.append(Text(m.last_line, style="dim", overflow="ellipsis", no_wrap=True))
    return Panel(Group(*rows), title=title, title_align="left", border_style=border)


def chapter_strip(state):
    owner = {}
    for key, m in state.machines.items():
        for ch in m.chapters_done:
            owner[ch] = key
    now = {m.chapter: key for key, m in state.machines.items() if m.chapter and m.status in ("loading", "rendering", "pulling")}
    strip = Text()
    for ch in sorted(state.chapter_state):
        st = state.chapter_state[ch]
        if ch in now:
            strip.append("▣", style=f"bold {COLOR[now[ch]]}")
        elif st == "done":
            strip.append("■", style=DONE_COLOR[owner[ch]] if ch in owner else EARLIER)
        elif st == "failed":
            strip.append("■", style=FAILED)
        else:
            strip.append("■", style=QUEUED)
        strip.append(" ")
    legend = Text.from_markup(
        f"[{DONE_COLOR['linux']}]■[/] this pc  [{DONE_COLOR['winpc']}]■[/] second pc  [{EARLIER}]■[/] earlier  "
        f"▣ now  [{QUEUED}]■[/] queued  [{FAILED}]■[/] failed")
    direction = Text("this pc → from the first chapter  ·  second pc ← from the last chapter", style="dim")
    chs = sorted(state.chapter_state)
    span = f"chapters {chs[0]} → {chs[-1]}" if chs else "chapters"
    return Panel(Group(strip, legend, direction), title=f"[dim]{span}", title_align="left", border_style="#2b2e35")


def events(state):
    t = Table.grid(padding=(0, 1), expand=True)
    t.add_column(width=8, style="dim"); t.add_column(width=9); t.add_column(ratio=1, no_wrap=True, overflow="ellipsis")
    for when, who, text in list(state.events)[-6:][::-1]:
        style = "yellow" if any(w in text for w in ("lost", "offline", "fail", "retry", "crash")) else COLOR.get(who, "dim")
        t.add_row(when, f"[{style}]{NAMES.get(who, who)}[/]", text)
    if not state.events:
        t.add_row("", "", "[dim]waiting for the first event…")
    return Panel(t, title="[dim]events", title_align="left", border_style="#2b2e35")


def footer(state):
    waiting = sum(1 for s in state.chapter_state.values() if s != "done")
    first = (f"final pass: waits for {waiting} chapter{'s' if waiting != 1 else ''}, then joins and voice-blends on this pc"
             if state.final == "waiting" else "")
    lines = [first] if first else []
    lines.append(f"Ctrl+C pauses both PCs · run the same command again to resume · logs in {state.out_dir}/dual_*.log")
    return Text("\n".join(lines), style="dim")


def build(state):
    pcs = Table.grid(padding=(0, 1), expand=True)
    pcs.add_column(ratio=1); pcs.add_column(ratio=1)
    pcs.add_row(machine_panel(state, "linux"), machine_panel(state, "winpc"))
    return Group(overview(state), pcs, chapter_strip(state), events(state), footer(state))


class _View:
    def __init__(self, state, lock):
        self.state, self.lock = state, lock

    def __rich__(self):
        with self.lock:
            return build(self.state)


def run(state, lock, stop_event):
    """Draw until stop_event is set. Called from dual_render.py's main thread."""
    with Live(_View(state, lock), console=console, refresh_per_second=2, transient=False):
        while not stop_event.wait(0.5):
            pass
