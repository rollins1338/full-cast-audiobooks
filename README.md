<div align="center">

<img src="assets/banner.svg" alt="Full Cast Audiobooks: turn any EPUB into a full-cast audiobook, on your own GPU" width="100%">

<br>

![Python](https://img.shields.io/badge/Python-3.10%E2%80%933.12-3776AB?style=for-the-badge&logo=python&logoColor=white)
![Coqui XTTS-v2](https://img.shields.io/badge/Coqui-XTTS--v2-a78bfa?style=for-the-badge)
![PyTorch](https://img.shields.io/badge/PyTorch-CUDA-EE4C2C?style=for-the-badge&logo=pytorch&logoColor=white)
![FFmpeg](https://img.shields.io/badge/FFmpeg-required-007808?style=for-the-badge&logo=ffmpeg&logoColor=white)
![Local](https://img.shields.io/badge/100%25_local-no_API_keys-22d3ee?style=for-the-badge)

**[Features](#-features) · [How it works](#-how-it-works) · [Quick start](#-quick-start) · [Rendering](#-rendering) · [Planning](#-planning-a-book) · [Voices](#-voices) · [FAQ](#-faq--troubleshooting)**

</div>

<br>

Full Cast Audiobooks turns an EPUB into a **multi-voice audiobook** on your own
machine. It extracts the text, gives every line to the right speaker, **clones a
voice for each character** from a short clip with Coqui XTTS-v2, and masters the
chapters into an ACX-ready M4B.

There's no cloud TTS, no API keys and no per-word cost.

<br>

## ✨ Features

<table>
<tr>
<td width="50%" valign="top">

### 🎭 The right voice on every line
An LLM reads **the whole book**, labels chapters in parallel with ACP
delegates, then has fresh delegates label every chapter again blind, and
compares the two. If it's still unsure who said a
main-character line, it asks you, with context.

</td>
<td width="50%" valign="top">

### 📖 Any point of view
Supports first person, third person and **deep third-person limited**. Inner
thoughts go to the character who thinks them, and POV headers go to the right
voice.

</td>
</tr>
<tr>
<td valign="top">

### 📊 A live dashboard
Shows book and chapter progress, ETA, chars/s, realtime factor, the line being
rendered now, recent chunks, cast progress, and GPU and CPU heat.

</td>
<td valign="top">

### 🛟 Crash-proof and resumable
You can press Ctrl+C at any time. A crash restarts on its own (up to 5 times),
and files damaged by a power cut are detected and redone.

</td>
</tr>
<tr>
<td valign="top">

### 🧬 Clone any voice
Give a character 30–60 s of clean speech and XTTS-v2 clones it. Chunks are
cached by content, so swapping a voice re-renders **only that speaker's lines**.

</td>
<td valign="top">

### 🎯 Built-in quality check
A take that's too short or too long for its text is re-rolled. Anything still
suspicious goes in a report with the chapter and timestamp.

</td>
</tr>
<tr>
<td valign="top">

### 🖱️ Drag and drop
Drop a `plan.json` on the launcher, or on a desktop icon. Run an
**audition** to hear the whole cast before you commit to a full render.

</td>
<td valign="top">

### 🎚️ Mastered output
The bundled merger joins the chapters, applies ACX loudness and peak limits,
and exports an **M4B with chapter markers**.

</td>
</tr>
<tr>
<td colspan="2" valign="top">

### 🖥️ Two PCs, one book
Got a second PC? `render_dual.sh` renders chapters on **both at once** and
copies the second PC's audio back here, so the finished book lands in one
folder. A first-run wizard walks you through connecting it.

</td>
</tr>
</table>

<br>

## 🧭 How it works

<p align="center">
  <img src="assets/pipeline.svg" alt="EPUB → Extract → Label → Verify & build → Render → Master" width="100%">
</p>

| Stage | Tool | What it does |
| --- | --- | --- |
| **Plan** | [`PLAN_WORKFLOW.md`](PLAN_WORKFLOW.md) + `plan_tools.py` | An LLM reads the book and labels every paragraph. The tools prove no text was dropped or changed, flag suspicious labels, and build `plan.json`. |
| **Render** | `render.sh` | Clones each speaker's voice with XTTS-v2, voices every line, writes one lossless WAV per chapter and voice-blends it so the cast sounds like one recording. |
| **Master** | `wav_merger/` | Joins the chapters, applies ACX mastering and exports WAV + M4B. |

<br>

## 🚀 Quick start

> [!NOTE]
> **You'll need:** Git · **Python 3.10–3.12** (PyTorch and Coqui don't support
> 3.13+ yet) · `ffmpeg` and `ffprobe` on `PATH` · an NVIDIA GPU is strongly
> recommended (CPU works, but slowly).

### 1 · Clone

Clone this repo first:

```bash
git clone https://github.com/rollins1338/full-cast-audiobooks.git
cd full-cast-audiobooks
```

### 2 · Install

```bash
python3.12 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
export COQUI_TOS_AGREED=1   # accept the Coqui XTTS licence once
```

The XTTS model weights download automatically on the first render.

### 3 · Get voices

Voice clips aren't committed (the full library is about 1.3 GB). To fetch the 87
mainstream and Podium narrator references:

```bash
python3 download_mainstream_voices.py
```

Or drop a clean 30–60 s speech clip per character into `voices/new/<Name>.mp3`
(the lookups also search `voices/old/` and the top level, so the exact folder
doesn't matter).
See [🎙️ Voices](#-voices) for more.

### 4 · Make the plan

Put the EPUB in `sources/` (git ignores it). Then hand the book to
**DeepSeek Flash** with this prompt:

> Read `PLAN_WORKFLOW.md` and turn this EPUB into `books/<slug>/plan.json`.
> Read every line and assign the correct speaker; do not use regex, heuristics,
> or alternating-turn guessing.

The agent loads [`AGENTS.md`](AGENTS.md) by itself: the repo-wide rules, and
which file to read for which job.

It stops once to have you approve the cast and voices, may ask about a few
unclear lines, and ends with a report on who speaks how much.
See [🧠 Planning a book](#-planning-a-book).

### 5 · Render

```bash
./render.sh books/<slug>/plan.json
```

### 6 · Master

```bash
./wav_merger/run_wav_web.sh output/<book>/*.wav
```

This opens <http://localhost:8775> with your chapters preloaded. It exports
`<name>_ACX_Mastered.wav` and `<name>_ACX_Mastered.m4b`.

<br>

## 🎬 Rendering

<p align="center">
  <img src="assets/dashboard.svg" alt="render.sh live dashboard" width="100%">
</p>

```bash
./render.sh books/<slug>/plan.json            # render the whole book
./render.sh                                   # no args: drag the plan into the window
```

| Option | What it does |
| --- | --- |
| `--check` | Validates the plan and shows the cast, stats and a time estimate. Renders nothing. |
| `--audition` | Renders 2 lines per speaker into one file, so you can hear the cast first. |
| `--chapters 1-3,7` | Renders only these chapters. |
| `--voice "Daniel=Corvin King"` | Swaps a speaker's voice (repeatable). Only their lines re-render. |
| `--out DIR` | Sets the output folder (default `output/<book name>`). |
| `--format mp3` | Writes MP3 instead of lossless WAV. |
| `--plain` | Prints plain log lines instead of the dashboard, for `nohup` and logs. |
| `--no-blend` | Leaves the chapters raw: skips the voice blend below. |
| `-y`, `--yes` | Skips the confirmation prompt. |

**Output:** `output/<book>/` holds one mono 24 kHz WAV per chapter (`001.wav`,
`002.wav`, …), plus `Chapter_manifest.txt` and `render_report.json`, which lists
any suspect chunks with their chapter and timestamp.

**Voice blend:** after the chapters are written, `render.sh` rebuilds each one from
its per-line clips so the cast sounds like one recording: trimmed line ends, steady
tone per character, matched mic tone across the cast (above 300 Hz, so voices keep
their own pitch and body), level matching, edge fades, de-hiss and de-ess. No XTTS
re-render is involved. Chapters already blended are skipped, and a chapter that
changes is blended again on the next run.

> [!TIP]
> **Stop whenever you like.** Run the same command again and it picks up from the
> last saved line. A crash restarts on its own and continues; it gives up only
> after two crashes in a row with no progress.

<details>
<summary><b>⚙️ Environment variables</b></summary>

<br>

| Variable | Default | Purpose |
| --- | --- | --- |
| `FULLCAST_PYTHON` | `.venv/bin/python`, then `python3.12` | Python interpreter to use |
| `FULLCAST_RESTARTS` | `5` | Automatic restarts after a crash |
| `FULLCAST_RESTART_DELAY` | `20` | Seconds to wait before restarting |

</details>

<details>
<summary><b>🖱️ Add a "Render Audiobook" desktop icon (Linux)</b></summary>

<br>

Save this as `~/.local/share/applications/render-audiobook.desktop` (and/or on
your Desktop), replacing `/path/to/full-cast-audiobooks`. Then drop a
`plan.json` on it:

```ini
[Desktop Entry]
Type=Application
Name=Render Audiobook
Comment=Drop a plan.json here to render a full-cast audiobook
Exec=env FULLCAST_GUI=1 "/path/to/full-cast-audiobooks/render.sh" %f
Path=/path/to/full-cast-audiobooks
Icon=/path/to/full-cast-audiobooks/assets/logo.svg
Terminal=false
MimeType=application/json;
Categories=AudioVideo;Audio;
```

`FULLCAST_GUI=1` makes the launcher open its own terminal window.

</details>

### 🖥️ Two PCs

`render_dual.sh` is the two-PC version of `render.sh`; `render.sh` itself is
unchanged and still renders on one PC. The second PC must run Windows 10 or 11
on the same network, with 8 GB of RAM and about 10 GB free. An NVIDIA GPU makes
it much faster, but the processor alone still takes chapters off this one.

```bash
./render_dual.sh --setup                          # once: connect the second PC
./render_dual.sh books/<slug>/plan.json --check   # predicted split, renders nothing
./render_dual.sh books/<slug>/plan.json           # render on both
```

The first time you run it with no second PC set up, it offers the wizard.
You paste one PowerShell block on the second PC to turn on SSH, type its
password once so this PC can set up a key, and the wizard installs everything
into `C:\fullcast` on the second PC: Python 3.11 if it's missing, the voice
engine, ffmpeg and the XTTS model. Nothing else on that PC changes.

**How the work is split:** this PC takes chapters from the front of the book
and the second PC from the back, one chapter at a time, so no chapter is ever
rendered twice. Near the end the second PC only takes a chapter it can finish
before this PC would, so the slower machine never holds up the book. Before the
second PC renders anything, both PCs work out the file name of every line and
must agree exactly; if they don't, the run stays on this PC.

**Where the files go:** each chapter the second PC finishes is copied back into
`output/<book>/.chunks/` here and checked. When every chapter is in, this PC
joins them and runs the voice blend, so `output/<book>/` ends up exactly as a
one-PC render would leave it.

**When something goes wrong:**

| What happens | What it does |
| --- | --- |
| The second PC is off or asleep at the start | Starts on this PC and checks again every 5 minutes; the second PC joins when it's back |
| The second PC drops out mid-chapter | That chapter goes back in the queue; its finished lines are copied over when the PC returns |
| The second PC fails 3 times in a row while online | It's left out for the rest of the run |
| This PC crashes on a chapter | Retries it; if it keeps failing, the second PC takes the rest |
| You press Ctrl+C | Both PCs pause; run the same command again to resume |
| Anything still missing at the end | Rendered on this PC in the final pass |

It takes the same `--chapters`, `--out`, `--plain`, `--no-blend` and `-y`
options as `render.sh`, plus `--local-only` (ignore the second PC for this run)
and `--setup`. `--audition`, `--voice` and `--format` stay in `render.sh`. Logs
are in `output/<book>/dual_linux.log` and `dual_winpc.log`. The connection lives
in `~/.config/full-cast-audiobooks/second_pc.json`; if the second PC gets a new
address from your router, it's found again by its network card's MAC address.

For a desktop icon, use the entry above with `Name=Render Audiobook (2 PCs)`,
`render_dual.sh` in `Exec` and `assets/logo_dual.svg` as the `Icon`.

<br>

## 🧠 Planning a book

Speaker labelling is the hard part. Regex and alternating-turn scripts get it
wrong all the time, so a model **reads every line**, following
[`PLAN_WORKFLOW.md`](PLAN_WORKFLOW.md):

It runs in five phases. Each one ends at a gate where the model stops and
**you** decide, and it keeps `books/<slug>/progress.md` so it can always pick up
where it left off.

| Phase | What happens | Gate |
| :---: | --- | --- |
| 1 · Text | Turn the EPUB into a cleaned `book.txt`, fix the source's typos and punctuation (logged in `text_fixes.md`), list the spots XTTS would read wrong in `tts_fixes.md`, and render a short pronunciation test so you can hear the fixes. | You edit `book.txt`, approve fixes, say go. |
| 2 · Read | Split `book.txt` into numbered paragraphs. Parallel scouts read the whole book (the model reads books under 40k words itself), and the model merges their notes into a bible: narrator, POV style, cast, aliases, how each character talks. | — |
| 3 · Cast | Write `book.json` (returning series characters keep their voices) and copy every chosen voice into `cast_voices/`. | You listen and approve or change any voice. |
| 4 · Label | Parallel workers (ACP delegates and subagents, at most 4 at a time) label the chapters with 11 attribution rules, `verify` until clean, then blind reviewers label every chapter again and `compare` lists each line where they disagree. Anything still uncertain about the main characters comes to you, with context. | You answer the questions. |
| 5 · Build | A final pass, `plan.json`, and a report: dialogue share per speaker and the decisions it made. | You start the render. The model never does. |

#### Point-of-view modes

| `pov_mode` | Narration | Inner thoughts | POV headers |
| --- | --- | --- | --- |
| `first_person` | The narrating character | The narrator | The narrator |
| `third_person` | Narrator voice | The thinking character | Narrator |
| `deep_pov` | The POV character's voice | The POV character | The POV character |

Quoted dialogue never goes to the narrator voice.

<details>
<summary><b>🛠️ <code>plan_tools.py</code> commands</b></summary>

<br>

Standard library only, so any `python3` runs it.

```bash
python3 plan_tools.py totext  sources/book.epub books/<slug>    # book.txt to edit
python3 plan_tools.py extract books/<slug>/book.txt books/<slug> # numbered paragraphs
python3 plan_tools.py castvoices books/<slug>                  # cast voices to review
python3 plan_tools.py verify  books/<slug> [--chapter 003]     # text fidelity + label warnings
python3 plan_tools.py context books/<slug>                     # ctx/: end of the chapter before each one
python3 plan_tools.py compare books/<slug> [--chapter 003]     # blind review vs labels -> review/
python3 plan_tools.py prontest books/<slug> [--voice NAME]     # pron_test.json -> a test plan to render
python3 plan_tools.py build   books/<slug>                     # -> books/<slug>/plan.json
python3 plan_tools.py stats   books/<slug>                     # who speaks how much
```

The model only ever writes `book.json` (cast and chapter map) and
`segments/<id>.json` (speaker labels plus the text copied word for word).
`verify` proves nothing was dropped, duplicated or altered, and flags every
suspicious label. `build` refuses to run until verify passes; once you've
reviewed the warnings, `--allow-warnings` builds anyway.

A finished `plan.json` has one segment per line:

```json
{"speaker": "Daniel", "voice_ref": "/absolute/path/voices/new/Daniel.mp3", "text": "Hand me the map."}
```

</details>

<br>

## 🎙️ Voices

Every voice is **cloned** from a reference clip. XTTS-v2 needs only a short
sample, so any narrator or speaker you have a clean recording of can play a
character.

| File | What it is |
| --- | --- |
| `voices/new/` | Recent reference clips (lookup checks here first) |
| `voices/old/` | Older reference clips, still fully usable |
| `voices/voice_catalog.json` | Every narrator and sample, machine-readable |
| `voices/VOICE_LIBRARY.md` | The same list, for browsing |
| `download_mainstream_voices.py` | Fetches the 87 mainstream and Podium narrator clips |
| `prepare_reference.py` | Cleans and normalises a one-off clip |

The MP3 clips are deliberately **not tracked**, for size and licensing reasons.
For best results, use 30–60 s of clean, solo speech with no music.

<br>

## 🗂️ Repo layout

```text
full-cast-audiobooks/
├── 🎬 render.sh              launcher: dashboard, resume, auto-restart
├── 🔊 render_engine.py       XTTS-v2 renderer behind render.sh
├── 🖥️ render_dual.sh         two-PC launcher; dual_render.py splits the chapters, dual_dash.py draws it
├── 🔌 second_pc.py           second-PC connection, discovery and setup wizard
├── 🪟 windows/               scripts that run on the second PC (setup, per-chapter run, id check)
├── 🤖 AGENTS.md              rules every agent loads, and which doc to read
├── 🧠 PLAN_WORKFLOW.md       how the model turns a book into plan.json
├── 📝 briefs/                short briefs for the scout, worker and reviewer helpers
├── 🛠️ plan_tools.py          totext · extract · castvoices · verify · context · compare · prontest · build · stats
├── 📚 sources/               your EPUBs (git-ignored)
├── 📁 books/<slug>/          per-book extraction, labels and plan.json
├── 🎙️ voices/                voice catalogue, clips in new/ and old/ (git-ignored)
├── 🎚️ wav_merger/            chapter merger, ACX mastering, M4B export
├── 📦 output/<book>/         finished renders (git-ignored)
└── 🎨 assets/                README graphics
```

<br>

## ❓ FAQ / troubleshooting

<details>
<summary><b>Why is my GPU only half busy?</b></summary>

<br>

XTTS inference is driven by one Python thread, so on most laptops the **CPU** is
the bottleneck, not the GPU. A hot CPU makes it worse: once it throttles, the
GPU waits. The dashboard shows CPU temperature, and `render.sh` warns at 85 °C or
above. Good airflow (a cooling pad, a raised back edge) helps more than a power
profile does.

</details>

<details>
<summary><b>The launcher sits on "loading" for a while. Is it frozen?</b></summary>

<br>

No. Importing PyTorch and loading XTTS takes about 30 s on the first start, and
a spinner shows it's working.

</details>

<details>
<summary><b>Some chunk files are tiny. Are they broken?</b></summary>

<br>

Probably not. Short lines ("Yes.", "Daniel?") make short files, and some audio
players won't play clips under a second. Every take is checked against the
length its text should have, re-rolled if it's out of range, and listed in
`render_report.json` if it's still suspect.

</details>

<details>
<summary><b>Can I change the plan after rendering?</b></summary>

<br>

Yes. The cache is keyed on the text, voice and settings of each chunk, so edits
and voice swaps re-render only what actually changed. Chapters that depend on
those chunks rebuild automatically.

</details>

<details>
<summary><b>🧰 Low-level CLI</b></summary>

<br>

```bash
.venv/bin/python audiobook.py validate    books/<slug>/plan.json
.venv/bin/python audiobook.py render-book books/<slug>/plan.json output/<book>
.venv/bin/python audiobook.py sample-plan book.epub -o sample_plan.json
```

`render-book` (also available as `render`) writes one lossless mono 24 kHz WAV
per chapter plus `Chapter_manifest.txt`. If XTTS or a voice reference can't be
loaded, it stops with an error. It never writes a placeholder tone and labels it
as speech.

</details>

<br>

<div align="center">

<img src="assets/logo.svg" alt="Full Cast Audiobooks logo" width="72">

**Full Cast Audiobooks**

<sub>Every character, their own cloned voice. Made locally with Coqui XTTS-v2.</sub>

</div>
