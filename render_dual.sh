#!/usr/bin/env bash
# Render one plan.json on this PC and a second PC at the same time, one chapter each.
#
#   ./render_dual.sh PLAN.json [options]
#   ./render_dual.sh --setup        connect or change the second PC (no plan needed)
#   ./render_dual.sh                (asks you to drag the plan into the window)
#
#   --check              validate the plan, show cast/stats and the predicted split, render nothing
#   --chapters 1-3,7     only these chapters
#   --out DIR            output folder (default: output/<book name>)
#   --plain              plain log lines instead of the live dashboard (for nohup / logs)
#   --no-blend           skip the voice blend (XTTS cleanup, level and tone matching) after rendering
#   --max-chars N        longest piece of text sent to the voice engine (default 200)
#   --retries N          re-rolls for implausible-length chunks (default 2)
#   --local-only         render on this PC only, ignore the second PC for this run
#   --setup              set up / reconnect the second PC
#   -y, --yes            don't ask for confirmation
#
# This is the two-PC version; ./render.sh renders on this PC alone.
# Safe to stop at any time (Ctrl+C). Run the same command again to resume.
# Crashes restart automatically (up to 5 times) and continue from the last saved
# chapter; damaged files from a crash or power cut are detected and redone.
# Env: FULLCAST_PYTHON overrides the Python interpreter (default: the first of
#      .venv, ~/bots/dramione/.venv, python3.12, python3 that has the libraries);
#      FULLCAST_RESTARTS / FULLCAST_RESTART_DELAY tune auto-restart (default 5 / 20s);
#      FULLCAST_SECOND_PC_CONFIG points at another second-PC config file.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Use the first interpreter that actually has the libraries (a cheap find_spec
# check, no imports), so an empty venv can't shadow a working one.
has_deps() {
  [[ -x "$1" ]] && "$1" -c 'import importlib.util as u,sys
sys.exit(any(u.find_spec(m) is None for m in ("TTS","torch","rich","soundfile","numpy","scipy")))' 2>/dev/null
}
if [[ -n "${FULLCAST_PYTHON:-}" ]]; then
  PY="$FULLCAST_PYTHON"
else
  PY=""
  for cand in "$HERE/.venv/bin/python" "$HOME/bots/dramione/.venv/bin/python" \
              "$(command -v python3.12 2>/dev/null)" "$(command -v python3 2>/dev/null)"; do
    if has_deps "$cand"; then PY="$cand"; break; fi
  done
  # nothing has them: fall back to the first interpreter found so preflight can say what's missing
  if [[ -z "$PY" ]]; then
    for cand in "$HERE/.venv/bin/python" "$(command -v python3.12 2>/dev/null)" "$(command -v python3 2>/dev/null)"; do
      [[ -x "$cand" ]] && { PY="$cand"; break; }
    done
  fi
fi
ENGINE="$HERE/render_engine.py"
DUAL="$HERE/dual_render.py"
SECOND="$HERE/second_pc.py"

# Started from the file manager or a desktop icon (no terminal): reopen in one.
if [[ ! -t 1 && -z "${FULLCAST_HOLD:-}" ]] && [[ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]] \
   && { [[ -n "${FULLCAST_GUI:-}" ]] || [[ "$(ps -o comm= "$PPID" 2>/dev/null)" =~ ^(nautilus|gjs|gnome-shell|ding|nemo|dolphin|thunar|caja)$ ]]; }; then
  for term in ptyxis kgx gnome-terminal konsole xfce4-terminal x-terminal-emulator xterm; do
    command -v "$term" >/dev/null || continue
    case "$term" in
      ptyxis)                  exec ptyxis --new-window -- env FULLCAST_HOLD=1 "$0" "$@" ;;
      kgx|gnome-terminal)      exec "$term" -- env FULLCAST_HOLD=1 "$0" "$@" ;;
      *)                       exec "$term" -e env FULLCAST_HOLD=1 "$0" "$@" ;;
    esac
  done
fi
# Keep a window opened by the desktop icon open so the result can be read.
[[ -n "${FULLCAST_HOLD:-}" ]] && trap 'echo; read -r -p "Press Enter to close this window… " _' EXIT

if [[ -t 1 ]]; then
  B=$'\e[1m' D=$'\e[2m' R=$'\e[31m' G=$'\e[32m' Y=$'\e[33m' C=$'\e[36m' N=$'\e[0m'
else
  B="" D="" R="" G="" Y="" C="" N=""
fi
ok()   { printf "  ${G}✓${N} %-14s %s\n" "$1" "$2"; }
warn() { printf "  ${Y}!${N} %-14s %s\n" "$1" "$2"; }
fail() { printf "  ${R}✗${N} %-14s %s\n" "$1" "$2"; FAILED=1; }
usage() { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; }

# spin LABEL MESSAGE CMD...: run a slow step with a live spinner and timer so the
# screen never looks frozen; the step's stdout ends up in $SPIN_OUT.
spin() {
  local label="$1" msg="$2" out pid start frames='⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏' i=0
  shift 2
  out="$(mktemp)"
  "$@" >"$out" 2>/dev/null &
  pid=$!
  start=$(date +%s)
  if [[ -t 1 ]]; then
    while kill -0 "$pid" 2>/dev/null; do
      printf "\r  ${C}%s${N} %-14s ${D}%s %ds${N}\e[K" "${frames:i++%10:1}" "$label" "$msg" $(( $(date +%s) - start ))
      sleep 0.1
    done
    printf "\r\e[2K"
  else
    echo "  … $label: $msg"
  fi
  wait "$pid"
  SPIN_CODE=$?
  SPIN_OUT="$(cat "$out")"
  rm -f "$out"
  return $SPIN_CODE
}

# pc_probe: "state<TAB>label<TAB>host" for the second PC (none / ok / off).
pc_probe() {
  "$PY" -c '
import sys
sys.path.insert(0, sys.argv[1])
import second_pc
cfg = second_pc.load()
if not cfg or not cfg.get("host"):
    print("none\tnot set up\t")
    raise SystemExit(0)
host = second_pc.find_host(cfg)
label = cfg.get("label") or "second PC"
print(("ok" if host else "off") + "\t" + label + "\t" + (host or cfg.get("host") or ""))
' "$HERE"
}

# ------------------------------------------------------------ arguments
PLAN="" YES=0 MODE=render SETUP=0 LOCAL_ONLY=0 ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    -y|--yes) YES=1 ;;
    --check) MODE=check; ARGS+=("$1") ;;
    --setup) SETUP=1 ;;
    --local-only) LOCAL_ONLY=1 ;;
    --audition|--voice|--format)
      echo "That option is only in render.sh (one PC)."; exit 2 ;;
    --plain|--no-blend) ARGS+=("$1") ;;
    --chapters|--out|--max-chars|--retries)
      [[ $# -ge 2 ]] || { echo "${R}$1 needs a value${N}"; exit 2; }
      ARGS+=("$1" "$2"); shift ;;
    -*) echo "${R}Unknown option: $1${N}"; usage; exit 2 ;;
    *) [[ -z "$PLAN" ]] && PLAN="$1" || { echo "${R}Only one plan file, got '$PLAN' and '$1'${N}"; exit 2; } ;;
  esac
  shift
done

# ------------------------------------------------------------ second PC setup
if (( SETUP )); then
  "$PY" "$SECOND" setup
  RC=$?
  if [[ -z "$PLAN" ]]; then exit $RC; fi
fi

if [[ -z "$PLAN" && -t 0 ]]; then
  echo
  echo "${B}Drag your plan.json into this window, then press Enter:${N}"
  read -r PLAN
  PLAN="${PLAN#"${PLAN%%[![:space:]]*}"}"; PLAN="${PLAN%"${PLAN##*[![:space:]]}"}"   # trim
  PLAN="${PLAN#file://}"
  [[ "$PLAN" == \'*\' || "$PLAN" == \"*\" ]] && PLAN="${PLAN:1:${#PLAN}-2}"
  PLAN="$(printf '%b' "${PLAN//%/\\x}")"   # undo %20-style escapes from some file managers
fi
[[ -n "$PLAN" ]] || { usage; exit 2; }

# First run: offer the wizard instead of silently rendering on one PC.
PC_LINE="$(pc_probe)"
IFS=$'\t' read -r PC_STATE PC_LABEL PC_HOST <<<"$PC_LINE"
if [[ "$PC_STATE" == none ]] && (( ! LOCAL_ONLY )) && [[ -t 0 ]]; then
  read -r -p "${B}No second PC is set up yet. Set one up now? [Y/n] ${N}" REPLY
  if [[ -z "$REPLY" || "$REPLY" =~ ^[Yy] ]]; then
    "$PY" "$SECOND" setup
    if (( $? == 0 )); then
      PC_LINE="$(pc_probe)"
      IFS=$'\t' read -r PC_STATE PC_LABEL PC_HOST <<<"$PC_LINE"
    fi
  else
    LOCAL_ONLY=1
  fi
fi

# ------------------------------------------------------------ preflight
FAILED=0
echo
echo "${B}Full Cast Audiobook renderer${N}  ${D}two PCs · $(date '+%a %d %b %H:%M')${N}"
echo "${D}────────────────────────────────────────────────────────────${N}"

if [[ -f "$PLAN" ]]; then
  ok "plan" "$(realpath "$PLAN")  ${D}($(du -h "$PLAN" | cut -f1))${N}"
else
  fail "plan" "not found: $PLAN"
fi

CUDA=""
if [[ -x "$PY" ]]; then
  ok "python" "$PY ${D}($("$PY" -c 'import sys;print(sys.version.split()[0])'))${N}"
  # one import of the heavy libraries (torch alone takes 10-30s cold) answers both
  # "is everything installed" and "can torch see the GPU"
  if spin "libraries" "loading torch + coqui-tts (first start can take ~30s)…" "$PY" -c '
import TTS, torch, rich, soundfile, numpy
print(f"coqui-tts {TTS.__version__}, torch {torch.__version__}")
print("cuda" if torch.cuda.is_available() else "cpu")'; then
    ok "libraries" "$(head -1 <<<"$SPIN_OUT")"
    CUDA="$(sed -n 2p <<<"$SPIN_OUT")"
  else
    fail "libraries" "missing TTS/torch/rich/soundfile/numpy in that environment"
  fi
else
  fail "python" "not found: $PY (set FULLCAST_PYTHON)"
fi

if command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null; then
  ok "ffmpeg" "$(ffmpeg -version | head -1 | cut -d' ' -f1-3)"
else
  fail "ffmpeg" "ffmpeg/ffprobe not on PATH"
fi

if command -v nvidia-smi >/dev/null && GPU="$(nvidia-smi --query-gpu=name,memory.used,memory.total,temperature.gpu,driver_version --format=csv,noheader,nounits 2>/dev/null | head -1)" && [[ -n "$GPU" ]]; then
  IFS=',' read -r GNAME GUSED GTOTAL GTEMP GDRV <<<"$GPU"
  ok "gpu" "${GNAME# }  ${D}VRAM ${GUSED# }/${GTOTAL# } MB · ${GTEMP# }°C · driver ${GDRV# }${N}"
  FREE_MB=$(( ${GTOTAL// /} - ${GUSED// /} ))
  (( FREE_MB < 2500 )) && warn "vram" "only ${FREE_MB} MB free; XTTS wants ~2.5 GB. Close other GPU apps."
  [[ "$CUDA" == cpu ]] && warn "cuda" "torch can't see the GPU: rendering will run on CPU (very slow)"
else
  warn "gpu" "no NVIDIA GPU detected: rendering will run on CPU (very slow)"
fi

MODEL_DIR="$HOME/.local/share/tts/tts_models--multilingual--multi-dataset--xtts_v2"
if [[ -d "$MODEL_DIR" ]]; then
  ok "model" "XTTS-v2 cached ${D}($(du -sh "$MODEL_DIR" 2>/dev/null | cut -f1))${N}"
else
  warn "model" "XTTS-v2 not downloaded yet: first run downloads ~1.8 GB"
fi

# A laptop that is already hot throttles both CPU and GPU, and that sets the render speed
CPU_TEMP=$(for h in /sys/class/hwmon/hwmon*; do [[ "$(cat "$h/name" 2>/dev/null)" == coretemp ]] && cat "$h/temp1_input" 2>/dev/null; done | head -1)
if [[ -n "$CPU_TEMP" ]]; then
  CPU_TEMP=$(( CPU_TEMP / 1000 ))
  if (( CPU_TEMP >= 85 )); then
    warn "heat" "CPU already at ${CPU_TEMP}°C: the laptop will throttle and render slower. Clear the vents / raise it / use a cooling pad."
  else
    ok "heat" "CPU ${CPU_TEMP}°C ${D}($(powerprofilesctl get 2>/dev/null || echo '?') power mode)${N}"
  fi
fi

DISK_FREE=$(df -Pk "$HERE" | awk 'NR==2{print int($4/1024/1024)}')
(( DISK_FREE < 5 )) && fail "disk" "only ${DISK_FREE} GB free" || ok "disk" "${DISK_FREE} GB free"

case "$PC_STATE" in
  ok)   ok   "second pc" "$PC_LABEL ${D}($PC_HOST)${N}" ;;
  off)  warn "second pc" "not found on the network: starting on this PC, it joins when it's back" ;;
  *)    warn "second pc" "not set up: run ./render_dual.sh --setup" ;;
esac

if (( FAILED )); then
  echo; echo "${R}${B}Preflight failed.${N} Fix the items marked ✗ above."; exit 1
fi

# ------------------------------------------------------------ plan check
echo
CHECK_ARGS=()
for a in "${ARGS[@]}"; do [[ "$a" == --check ]] || CHECK_ARGS+=("$a"); done
echo "  ${D}reading the plan, fingerprinting voices and checking what's already rendered…${N}"
"$PY" "$ENGINE" "$PLAN" --check "${CHECK_ARGS[@]}" || { echo "${R}${B}Plan check failed.${N}"; exit 1; }
if [[ "$MODE" == check ]]; then
  DUAL_ARGS=()
  for (( i = 0; i < ${#ARGS[@]}; i++ )); do
    case "${ARGS[i]}" in
      --chapters|--out|--max-chars|--retries) DUAL_ARGS+=("${ARGS[i]}" "${ARGS[i+1]:-}"); (( i++ )) ;;
    esac
  done
  (( LOCAL_ONLY )) && DUAL_ARGS+=(--local-only)
  echo
  "$PY" "$DUAL" "$PLAN" --dry-run "${DUAL_ARGS[@]}"
  exit $?
fi

if (( ! YES )) && [[ -t 0 ]]; then
  echo
  read -r -p "${B}Start rendering on both PCs? [Y/n] ${N}" REPLY
  [[ -z "$REPLY" || "$REPLY" =~ ^[Yy] ]] || { echo "Cancelled."; exit 0; }
fi

# ------------------------------------------------------------ render
export COQUI_TOS_AGREED=1 PYTHONUNBUFFERED=1
RUN=("$PY" "$DUAL" "$PLAN" "${ARGS[@]}")
(( LOCAL_ONLY )) && RUN+=(--local-only)   # only dual_render.py knows this flag
if command -v systemd-inhibit >/dev/null; then
  # keep the laptop from sleeping mid-book; released automatically on exit
  RUN=(systemd-inhibit --what=sleep:idle --who="Full Cast renderer" --why="Rendering audiobook" "${RUN[@]}")
fi

# Crash recovery: a crashed renderer (CUDA error, out of memory, killed) is
# restarted automatically and resumes from its last saved chunk. It stops
# when a crash keeps repeating without finishing any new chunk.
MAX_RESTARTS="${FULLCAST_RESTARTS:-5}"
RESTART_DELAY="${FULLCAST_RESTART_DELAY:-20}"
STATUS_FILE="$(mktemp -t fullcast-status.XXXXXX)"
export FULLCAST_STATUS_FILE="$STATUS_FILE"
status() { "$PY" -c 'import json,sys;print(json.load(open(sys.argv[1])).get(sys.argv[2],""))' "$STATUS_FILE" "$1" 2>/dev/null; }

START=$(date +%s)
RESTARTS=0 NO_PROGRESS=0 LAST_DONE=""
while :; do
  "${RUN[@]}"
  CODE=$?
  case $CODE in 0|2|130) break ;; esac          # finished / plan error / paused by you

  DONE="$(status done)" TOTAL="$(status total)" OUT="$(status out)"
  [[ -n "$DONE" && "$DONE" == "$LAST_DONE" ]] && NO_PROGRESS=$((NO_PROGRESS + 1)) || NO_PROGRESS=0
  LAST_DONE="$DONE"
  echo
  echo "${R}${B}Renderer crashed${N} (exit $CODE) with ${DONE:-?}/${TOTAL:-?} chunks saved."
  [[ -n "$OUT" && -f "$OUT/render.log" ]] && { echo "${D}Last log lines:${N}"; tail -n 5 "$OUT/render.log" | sed 's/^/  /'; }
  if (( NO_PROGRESS >= 2 )); then
    echo "${R}It crashed twice in a row without finishing a single new chunk; stopping so it doesn't loop forever.${N}"
    break
  fi
  if (( RESTARTS >= MAX_RESTARTS )); then
    echo "${R}Gave up after $RESTARTS automatic restarts.${N}"
    break
  fi
  RESTARTS=$((RESTARTS + 1))
  for (( s = RESTART_DELAY; s > 0; s-- )); do
    printf "\r${Y}Restarting automatically in %2ds${N} (restart %d of %d) · Ctrl+C to stop " "$s" "$RESTARTS" "$MAX_RESTARTS"
    sleep 1
  done
  printf "\r\e[2K${Y}Restarting (%d of %d)…${N}\n" "$RESTARTS" "$MAX_RESTARTS"
done
rm -f "$STATUS_FILE"

TOOK=$(( $(date +%s) - START ))
printf "\n${D}session time %dh%02dm%02ds%s${N}\n" $((TOOK/3600)) $((TOOK%3600/60)) $((TOOK%60)) \
  "$( (( RESTARTS )) && echo " · recovered from $RESTARTS crash(es)")"

case $CODE in
  0)   echo "${G}${B}Finished.${N}" ;;
  130) echo "${Y}${B}Paused.${N} Resume with:  ${C}$0 \"$PLAN\" ${ARGS[*]} -y${N}" ;;
  2)   echo "${R}${B}Plan problem${N}: see the message above." ;;
  *)   echo "${R}${B}Stopped after a crash (exit $CODE).${N} Everything rendered so far is saved;"
       echo "re-run the same command to resume from the last finished chunk." ;;
esac
exit $CODE
