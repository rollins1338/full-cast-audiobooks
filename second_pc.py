#!/usr/bin/env python3
"""The second PC: where it is, how to reach it, and the setup wizard.

Used by render_dual.sh (preflight, --setup) and dual_render.py (ssh, scp, sync).
Standard library only, so both the system python3 and the render venv run it.

Config: ${FULLCAST_SECOND_PC_CONFIG:-~/.config/full-cast-audiobooks/second_pc.json}

    {"host": "192.168.1.50", "user": "Administrator", "port": 22,
     "key": "~/.ssh/fullcast_second_pc", "host_key_alias": "fullcast-second-pc",
     "macs": ["aa:bb:..."], "root": "C:\\\\fullcast", "label": "Ryzen 5 5600G · cpu",
     "gpu": "cpu", "os": "windows"}

    second_pc.py setup     the wizard (turn on SSH, connect, key, install)
    second_pc.py status    label / host / reachable
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SETUP_PS1 = ROOT / "windows" / "setup_winpc.ps1"
DEFAULTS = {
    "host": "", "user": "", "port": 22,
    "key": str(Path.home() / ".ssh" / "fullcast_second_pc"),
    "host_key_alias": "fullcast-second-pc",
    "macs": [], "root": "C:\\fullcast", "label": "", "gpu": "cpu", "os": "windows",
}


def config_path():
    return Path(os.environ.get("FULLCAST_SECOND_PC_CONFIG")
                or (Path.home() / ".config" / "full-cast-audiobooks" / "second_pc.json")).expanduser()


def load():
    """The saved config with defaults filled in, or None when nothing is saved yet."""
    try:
        raw = json.loads(config_path().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(raw, dict):
        return None
    cfg = dict(DEFAULTS)
    cfg.update(raw)
    cfg["port"] = int(cfg.get("port") or 22)
    cfg["key"] = os.path.expanduser(str(cfg.get("key") or DEFAULTS["key"]))
    cfg["macs"] = [str(m).lower() for m in (cfg.get("macs") or [])]
    cfg["root"] = str(cfg.get("root") or DEFAULTS["root"])
    return cfg


def save(cfg):
    """Write it private: it names a host and a key."""
    path = config_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(path.parent, 0o700)
    except OSError:
        pass
    path.write_text(json.dumps(cfg, indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    try:
        os.chmod(path, 0o600)
    except OSError:
        pass
    return path


# ------------------------------------------------------------------ finding it

def tcp_ok(host, port=22, timeout=3.0):
    try:
        with socket.create_connection((host, int(port)), timeout=timeout):
            return True
    except (OSError, ValueError):
        return False


def _run(cmd, timeout=10):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout).stdout or ""
    except (OSError, subprocess.SubprocessError):
        return ""


def local_subnet():
    """The local /24 this PC sits on ('192.168.0' from 192.168.0.0/24), or None.

    Uses the network behind the default route, so home networks on 10.x or
    172.16-31.x work too and Docker/VPN bridges are skipped."""
    default = _run(["ip", "-4", "route", "show", "default"]).split()
    dev = default[default.index("dev") + 1] if "dev" in default else None
    for line in _run(["ip", "-4", "route"]).splitlines():
        if " proto kernel " in line and (dev is None or f" dev {dev} " in line + " "):
            net = line.split()[0]
            octets = net.split("/")[0].split(".")
            if len(octets) == 4:
                return ".".join(octets[:3])
    return None


def neigh_macs():
    """{ip: mac} from the kernel's ARP table."""
    out = {}
    for line in _run(["ip", "neigh", "show"]).splitlines():
        m = re.match(r"(\d+\.\d+\.\d+\.\d+)\s+.*lladdr\s+([0-9a-fA-F:]{17})", line)
        if m:
            out[m.group(1)] = m.group(2).lower()
    return out


def sweep(base, timeout=4.0):
    """Ping every host on the /24 so the ARP table learns their MACs (ping may be blocked)."""
    procs = []
    for i in range(1, 255):
        try:
            procs.append(subprocess.Popen(["ping", "-c1", "-W1", f"{base}.{i}"],
                                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        except OSError:
            break
    deadline = time.monotonic() + timeout
    for p in procs:
        try:
            p.wait(timeout=max(0.1, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            p.kill()


def find_host(cfg, timeout=3.0, sweep_timeout=4.0):
    """The PC's current IP: try the saved one, else match its MACs on the local network."""
    host = str(cfg.get("host") or "").strip()
    if host and tcp_ok(host, cfg.get("port", 22), timeout):
        return host
    macs = [str(m).lower() for m in (cfg.get("macs") or [])]
    if not macs:
        return None
    table = neigh_macs()
    for ip, mac in table.items():
        if mac in macs:
            cfg["host"] = ip
            save(cfg)
            return ip
    base = local_subnet()
    if not base:
        return None
    sweep(base, sweep_timeout)
    for ip, mac in neigh_macs().items():
        if mac in macs:
            cfg["host"] = ip
            save(cfg)
            return ip
    return None


# ------------------------------------------------------------------ reaching it

def ssh_cmd(cfg, host):
    return ["ssh",
            "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
            "-o", f"HostKeyAlias={cfg.get('host_key_alias') or DEFAULTS['host_key_alias']}",
            "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4",
            "-i", str(cfg["key"]), "-p", str(cfg.get("port", 22)),
            f"{cfg['user']}@{host}"]


def scp_cmd(cfg, host):
    """scp's own arguments. The paths follow, remote ones built with remote_path()."""
    return ["scp",
            "-o", "BatchMode=yes", "-o", "ConnectTimeout=8",
            "-o", f"HostKeyAlias={cfg.get('host_key_alias') or DEFAULTS['host_key_alias']}",
            "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=4",
            "-i", str(cfg["key"]), "-P", str(cfg.get("port", 22))]


def remote_path(cfg, host, path):
    """'user@host:C:/fullcast/...' for scp."""
    return f"{cfg['user']}@{host}:{path}"


def run_ps(cfg, host, script, timeout=None):
    """Pipe a PowerShell script into `powershell -Command -`: no quoting for cmd.exe to mangle."""
    return subprocess.run(ssh_cmd(cfg, host) + ["powershell", "-NoProfile", "-Command", "-"],
                          input=script, capture_output=True, text=True, timeout=timeout)


def win_path(root, *parts):
    return "/".join([str(root).replace("\\", "/").rstrip("/")] + [str(p).replace("\\", "/") for p in parts])


def short_cpu(name):
    """"AMD Ryzen 5 5600G with Radeon Graphics" -> "Ryzen 5 5600G"."""
    cpu = re.sub(r"\(R\)|\(TM\)|CPU|Processor", "", str(name or ""))
    cpu = re.sub(r"\s+with\s+.*$", "", cpu, flags=re.I)
    cpu = re.sub(r"\s+@\s*[\d.]+.*$", "", cpu)
    cpu = re.sub(r"^(AMD|Intel|GenuineIntel|AuthenticAMD)\s+", "", cpu, flags=re.I)
    cpu = re.sub(r"\s+\d+[- ]Core.*$", "", cpu, flags=re.I)
    return re.sub(r"\s+", " ", cpu).strip() or "second pc"


def _json_line(text):
    for line in reversed((text or "").splitlines()):
        line = line.strip()
        if line.startswith("{"):
            try:
                return json.loads(line)
            except ValueError:
                continue
    return None


# ------------------------------------------------------------------ the real operations

class Agent:
    """Everything the wizard does to the world. A fake one drives the tests."""

    def __init__(self, say=print):
        self.say = say

    def tcp(self, host, port=22):
        return tcp_ok(host, port)

    def macs(self, host):
        return [m for ip, m in neigh_macs().items() if ip == host]

    def _ssh(self, cfg, host, remote, stdin=None, password=False, timeout=None):
        cmd = ssh_cmd(cfg, host)
        if password:                    # first contact: accept the host key, allow the password
            extra = ["-o", "StrictHostKeyChecking=accept-new",
                     "-o", "PreferredAuthentications=password,keyboard-interactive,publickey",
                     "-o", "NumberOfPasswordPrompts=2"]
            cmd = [cmd[0]] + extra + cmd[1:]
        try:
            return subprocess.run(cmd + [remote], input=stdin, text=True,
                                  capture_output=True, timeout=timeout)
        except (OSError, subprocess.SubprocessError) as e:
            return subprocess.CompletedProcess(cmd, 255, "", str(e))

    def keygen(self, key):
        if Path(key).is_file():
            return 0
        Path(key).parent.mkdir(parents=True, exist_ok=True)
        r = subprocess.run(["ssh-keygen", "-t", "ed25519", "-N", "", "-f", str(key)],
                           capture_output=True, text=True)
        return r.returncode

    def push_key(self, cfg, host):
        key = Path(cfg["key"])
        if self.keygen(key) != 0:
            return 1
        pub = Path(str(key) + ".pub").read_text(encoding="utf-8").strip()
        script = f"""$key = '{pub}'
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if ($isAdmin) {{
  $dir = 'C:\\ProgramData\\ssh'; $file = Join-Path $dir 'administrators_authorized_keys'
}} else {{
  $dir = Join-Path $HOME '.ssh'; $file = Join-Path $dir 'authorized_keys'
}}
$null = New-Item -ItemType Directory -Force -Path $dir
$have = if (Test-Path $file) {{ Get-Content $file -Raw }} else {{ '' }}
if (-not $have -or -not $have.Contains(($key -split ' ')[1])) {{
  Add-Content -Path $file -Value $key -Encoding ASCII
}}
if ($isAdmin) {{
  icacls $file /inheritance:r /grant "*S-1-5-32-544:F" /grant "SYSTEM:F" | Out-Null
}}
'KEYOK'
"""
        r = self._ssh(cfg, host, "powershell -NoProfile -Command -", stdin=script, password=True,
                      timeout=180)
        return r.returncode

    def verify(self, cfg, host):
        r = self._ssh(cfg, host, "echo KEYOK", timeout=30)
        return r.returncode == 0 and "KEYOK" in (r.stdout or "")

    def run_ps(self, cfg, host, script, timeout=180):
        return run_ps(cfg, host, script, timeout=timeout)

    def scp(self, cfg, host, local, remote, timeout=600):
        target = remote_path(cfg, host, win_path(cfg["root"], *remote))
        return subprocess.run(scp_cmd(cfg, host) + [str(local), target],
                              capture_output=True, text=True, timeout=timeout)

    def probe(self, cfg, host):
        """The second PC's hardware, as one JSON object."""
        root = cfg.get("root") or DEFAULTS["root"]
        run_ps(cfg, host, f"$null = New-Item -ItemType Directory -Force -Path '{root}'")
        if SETUP_PS1.is_file():
            self.scp(cfg, host, SETUP_PS1, ["setup_winpc.ps1"])
        r = self._ssh(cfg, host, f'powershell -NoProfile -ExecutionPolicy Bypass -File '
                                f'{win_path(root, "setup_winpc.ps1")} -Probe', timeout=180)
        hw = _json_line(r.stdout)
        if hw:
            return hw
        # the installed script may be older than -Probe: ask Windows directly
        r = run_ps(cfg, host, """$cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name
$gpu = (Get-CimInstance Win32_VideoController | Where-Object { $_.AdapterCompatibility -like '*NVIDIA*' } | Select-Object -First 1).Name
$os = Get-CimInstance Win32_OperatingSystem
$ram = [math]::Round($os.TotalVisibleMemorySize / 1MB, 0)
$free = [math]::Round((Get-PSDrive C).Free / 1GB, 1)
$py = if (Get-Command py -ErrorAction SilentlyContinue) { 'py' } else { 'none' }
@{cpu = $cpu; gpu = $gpu; nvidia = [bool]$gpu; ram_gb = $ram; free_gb = $free; python = $py} |
    ConvertTo-Json -Compress
""", timeout=180)
        hw = _json_line(r.stdout) or {}
        hw.setdefault("cpu", "unknown processor")
        hw.setdefault("gpu", "")
        hw.setdefault("nvidia", bool(hw.get("gpu")))
        hw.setdefault("ram_gb", 0)
        hw.setdefault("free_gb", 0)
        return hw

    def install(self, cfg, host, cuda=False):
        root = cfg.get("root") or DEFAULTS["root"]
        remote = (f'powershell -NoProfile -ExecutionPolicy Bypass -File '
                  f'{win_path(root, "setup_winpc.ps1")}' + (" -Cuda" if cuda else ""))
        try:
            proc = subprocess.Popen(ssh_cmd(cfg, host) + [remote], stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT, text=True, bufsize=1)
        except OSError as e:
            self.say(f"  ✗ {e}")
            return 1
        for line in proc.stdout:
            self.say("  " + line.rstrip())
        return proc.wait()


# ------------------------------------------------------------------ the wizard

def _bold(text):
    if sys.stdout.isatty():
        return f"\033[1m{text}\033[0m"
    return text


def _quit(answer):
    return str(answer).strip().lower() in ("q", "quit")


def wizard(agent=None, ask=input, say=print):
    """Guide a first-time user through connecting their second PC. Returns the config."""
    agent = agent or Agent(say=say)

    def heading(text):
        say(_bold(text))

    heading("Connect a second PC")
    say("")
    say("A second PC renders some chapters while this one renders the rest, then sends")
    say("its audio back here. It needs Windows 10 or 11, the same network as this PC,")
    say("8 GB of RAM and about 10 GB free. An NVIDIA GPU makes it much faster, but the")
    say("processor alone works too.")
    say("")
    say("You'll paste one block of commands on that PC. Everything else happens from here.")
    say("")

    heading("Step 1 of 4 · Turn on SSH on the second PC")
    say("")
    say("On the second PC, open PowerShell as administrator (Start menu, type")
    say("PowerShell, right-click it, Run as administrator) and paste this:")
    say("")
    say("    Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0")
    say("    Set-Service sshd -StartupType Automatic; Start-Service sshd")
    say('    New-NetFirewallRule -Name FullCastSSH -DisplayName "Full Cast SSH" -Direction Inbound '
        '-Protocol TCP -LocalPort 22 -RemoteAddress LocalSubnet -Action Allow -ErrorAction SilentlyContinue')
    say('    "Address: " + (Get-NetIPConfiguration | Where-Object IPv4DefaultGateway).IPv4Address.IPAddress')
    say('    "User: " + $env:USERNAME')
    say("")
    say("It turns on Windows' own SSH server, starts it with Windows, lets PCs on your")
    say("network reach it, and prints the PC's address and user name.")
    say("")
    if _quit(ask("Press Enter when it has finished. ")):
        return None

    heading("Step 2 of 4 · Connect")
    say("")
    host = user = ""
    while True:
        host = str(ask('Address of the second PC (the "Address:" line): ')).strip()
        if _quit(host):
            return None
        user = str(ask('User name on it (the "User:" line): ')).strip()
        if _quit(user):
            return None
        if not host or not user:
            continue
        if agent.tcp(host, 22):
            say(f"  ✓ Found it at {host}.")
            break
        say(f"  ✗ Can't reach {host}. Check that both PCs are on the same network, the second PC "
            f"is awake, and step 1 finished without red errors. Press Enter to try again, or q to quit.")
        if _quit(ask("")):
            return None
    cfg = dict(DEFAULTS)
    cfg.update({"host": host, "user": user})

    heading("Step 3 of 4 · Sign in without a password")
    say("")
    say("This PC makes a key (~/.ssh/fullcast_second_pc) and copies it to the second PC.")
    say("SSH asks for the second PC's Windows password once: type it when asked (nothing")
    say("shows while you type). After that, no password is needed.")
    say("")
    while True:
        rc = agent.push_key(cfg, host)
        if rc == 0 and agent.verify(cfg, host):
            say("  ✓ Signed in with the key.")
            break
        say("  ✗ The key didn't work. If that PC uses a Microsoft account, the password is your "
            "Microsoft account password. Press Enter to try again, or q to quit.")
        if _quit(ask("")):
            return None
    macs = agent.macs(host)
    if macs:
        cfg["macs"] = sorted({m.lower() for m in macs})
    save(cfg)

    heading("Step 4 of 4 · Install the renderer on the second PC")
    say("")
    hw = agent.probe(cfg, host)
    nvidia = bool(hw.get("nvidia"))
    ram = hw.get("ram_gb") or 0
    free = hw.get("free_gb") or 0
    gpu = hw.get("gpu") or ""
    ram_s = f"{float(ram):g}" if ram else "?"
    free_s = f"{float(free):g}" if free else "?"
    say(f"Found: {hw.get('cpu') or 'unknown processor'} · {gpu if nvidia else 'no NVIDIA GPU'} · "
        f"{ram_s} GB RAM · {free_s} GB free on C:")
    if nvidia:
        say("It has an NVIDIA GPU, so it will render on the GPU.")
    else:
        say("No NVIDIA GPU, so it will render on the processor: slower than a GPU, but it still "
            "takes chapters off this PC.")
    if (ram and ram < 8) or (free and free < 10):
        say(f"  ! {ram_s} GB RAM / {free_s} GB free is below what XTTS needs; it may fail.")
    say("")
    say("This installs everything into C:\\fullcast on the second PC and changes nothing")
    say("else there: Python 3.11 if it's missing, the voice engine (about 2 GB, 4 GB with")
    say("GPU support), ffmpeg, and the XTTS model (1.8 GB). It takes 10–30 minutes.")
    say("")
    while True:
        answer = str(ask("Install now? [Y/n] ")).strip().lower()
        if _quit(answer):
            return None
        if answer in ("", "y", "yes"):
            rc = agent.install(cfg, host, cuda=nvidia)
            if rc == 0:
                break
            say(f"  ✗ The install stopped (exit {rc}). Run ./render_dual.sh --setup to try again.")
            return None
    cfg["gpu"] = "cuda" if nvidia else "cpu"
    cfg["label"] = gpu if nvidia else f"{short_cpu(hw.get('cpu'))} · cpu"
    cfg["os"] = "windows"
    save(cfg)

    say("")
    say(f"✓ Second PC ready: {cfg['label']}")
    say("")
    say("Render a book on both PCs:")
    say("    ./render_dual.sh books/<slug>/plan.json")
    say('or drop a plan.json on the "Render Audiobook (2 PCs)" icon.')
    say("")
    say("Run ./render_dual.sh --setup any time to reconnect or change the second PC.")
    return cfg


# ------------------------------------------------------------------ cli

def status():
    """label / host / reachable: what render_dual.sh and dual_render.py need to know."""
    cfg = load()
    if not cfg or not cfg.get("host"):
        print("no second PC is set up")
        return 1
    host = find_host(cfg)
    print(f"{cfg.get('label') or 'second PC'}")
    print(f"{host or cfg.get('host')}\t{'reachable' if host else 'not reachable'}")
    return 0 if host else 1


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    cmd = argv[0] if argv else "status"
    if cmd == "setup":
        if not sys.stdin.isatty():
            print("The setup wizard needs a terminal: run ./render_dual.sh --setup", file=sys.stderr)
            return 1
        return 0 if wizard() else 1
    if cmd == "status":
        return status()
    print("usage: second_pc.py setup|status", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
