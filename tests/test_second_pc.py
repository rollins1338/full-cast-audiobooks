#!/usr/bin/env python3
"""Unit tests for second_pc.py: the saved config, finding the PC, ssh arguments, the wizard.

    python3 tests/test_second_pc.py        (stdlib only: any python3 works)

No network, no ssh, no password prompt: sockets, `ip neigh`, ping and the wizard's
agent are all faked.
"""

import json
import os
import stat
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE))

import second_pc as S

TMP = Path(tempfile.mkdtemp(prefix="second-pc-test-"))
os.environ["FULLCAST_SECOND_PC_CONFIG"] = str(TMP / "cfg.json")


# ------------------------------------------------------------------ fakes

class FakeAgent:
    """Records what the wizard asks for and answers from a script."""

    def __init__(self, tcp=(True,), key=(0,), verify=(True,), probe=None, install=0,
                 macs=("aa:bb:cc:dd:ee:ff",)):
        self.tcp_results = list(tcp)
        self.key_results = list(key)
        self.verify_results = list(verify)
        self.probe_result = probe or {"cpu": "AMD Ryzen 5 5600G with Radeon Graphics", "gpu": "",
                                      "nvidia": False, "ram_gb": 16, "free_gb": 200, "python": "py"}
        self.install_code = install
        self.macs_result = list(macs)
        self.calls = []

    def tcp(self, host, port=22):
        self.calls.append(("tcp", host, port))
        return self.tcp_results.pop(0) if len(self.tcp_results) > 1 else self.tcp_results[0]

    def push_key(self, cfg, host):
        self.calls.append(("push_key", host))
        return self.key_results.pop(0) if len(self.key_results) > 1 else self.key_results[0]

    def verify(self, cfg, host):
        self.calls.append(("verify", host))
        return self.verify_results.pop(0) if len(self.verify_results) > 1 else self.verify_results[0]

    def macs(self, host):
        self.calls.append(("macs", host))
        return list(self.macs_result)

    def probe(self, cfg, host):
        self.calls.append(("probe", host))
        return dict(self.probe_result)

    def install(self, cfg, host, cuda=False):
        self.calls.append(("install", host, cuda))
        return self.install_code


def scripted(answers):
    """An input() replacement: hands out the scripted answers and records the prompts."""
    answers = list(answers)
    asked = []

    def ask(prompt=""):
        asked.append(prompt)
        if not answers:
            raise AssertionError(f"unexpected prompt {prompt!r}")
        return answers.pop(0)

    ask.asked = asked
    return ask


def run_wizard(agent, answers):
    said = []
    ask = scripted(answers)
    cfg = S.wizard(agent=agent, ask=ask, say=said.append)
    return cfg, said, ask


def fresh_config():
    path = Path(os.environ["FULLCAST_SECOND_PC_CONFIG"])
    if path.exists():
        path.unlink()


# ------------------------------------------------------------------ config

def test_config_roundtrip():
    fresh_config()
    assert S.load() is None, "no file yet -> None"
    cfg = dict(S.DEFAULTS)
    cfg.update({"host": "192.168.9.9", "user": "Administrator", "macs": ["AA:BB:CC:DD:EE:FF"],
                "label": "Ryzen 5 5600G · cpu"})
    path = S.save(cfg)
    mode = stat.S_IMODE(path.stat().st_mode)
    assert mode == 0o600, oct(mode)
    back = S.load()
    assert back["host"] == "192.168.9.9" and back["user"] == "Administrator"
    assert back["port"] == 22 and back["os"] == "windows" and back["root"] == "C:\\fullcast"
    assert back["macs"] == ["aa:bb:cc:dd:ee:ff"], back["macs"]
    assert Path(back["key"]).is_absolute(), back["key"]
    return f"save/load round trip, mode {oct(mode)}, defaults filled in"


def test_load_ignores_a_broken_file():
    fresh_config()
    Path(os.environ["FULLCAST_SECOND_PC_CONFIG"]).parent.mkdir(parents=True, exist_ok=True)
    Path(os.environ["FULLCAST_SECOND_PC_CONFIG"]).write_text("{not json")
    assert S.load() is None
    Path(os.environ["FULLCAST_SECOND_PC_CONFIG"]).write_text("[1, 2]")
    assert S.load() is None
    fresh_config()
    return "a missing or broken config reads as 'not set up'"


# ------------------------------------------------------------------ finding it

def test_find_host_uses_the_saved_ip():
    cfg = dict(S.DEFAULTS, host="10.0.0.5", macs=["aa:bb:cc:dd:ee:ff"])
    calls = []
    S.tcp_ok = lambda host, port=22, timeout=3.0: calls.append(host) or True
    assert S.find_host(cfg) == "10.0.0.5"
    assert calls == ["10.0.0.5"], calls
    return "saved IP answers on port 22: used as is, no sweep"


def test_find_host_matches_a_mac_and_saves():
    fresh_config()
    cfg = dict(S.DEFAULTS, host="10.0.0.5", macs=["aa:bb:cc:dd:ee:ff", "11:22:33:44:55:66"])
    S.tcp_ok = lambda host, port=22, timeout=3.0: False
    S.neigh_macs = lambda: {"10.0.0.99": "aa:bb:cc:dd:ee:ff", "10.0.0.1": "00:11:22:33:44:55"}
    found = S.find_host(cfg)
    assert found == "10.0.0.99", found
    assert S.load()["host"] == "10.0.0.99", "the new address must be saved for next time"
    return "saved IP dead, MAC found in the ARP table: new IP saved"


def test_find_host_sweeps_then_gives_up():
    cfg = dict(S.DEFAULTS, host="10.0.0.5", macs=["aa:bb:cc:dd:ee:ff"])
    S.tcp_ok = lambda host, port=22, timeout=3.0: False
    table = [{"10.0.0.1": "00:00:00:00:00:00"}, {"10.0.0.7": "aa:bb:cc:dd:ee:ff"}]
    S.neigh_macs = lambda: table.pop(0) if len(table) > 1 else table[0]
    swept = []
    S.sweep = lambda base, timeout=4.0: swept.append(base)
    S.local_subnet = lambda: "10.0.0"
    assert S.find_host(cfg) == "10.0.0.7", "the sweep is what finds it"
    assert swept == ["10.0.0"], swept
    S.neigh_macs = lambda: {}
    S.sweep = lambda base, timeout=4.0: None
    assert S.find_host(cfg) is None, "nothing on the LAN must read as 'not found'"
    return "not in the ARP table -> ping sweep -> found; empty LAN -> None"


# ------------------------------------------------------------------ ssh arguments

def test_ssh_and_scp_arguments():
    cfg = dict(S.DEFAULTS, host="10.0.0.5", user="Administrator", port=2222,
               key="/home/x/.ssh/k", host_key_alias="fullcast-second-pc")
    ssh = S.ssh_cmd(cfg, "10.0.0.5")
    assert ssh[0] == "ssh"
    for opt in ("BatchMode=yes", "ConnectTimeout=8", "HostKeyAlias=fullcast-second-pc",
                "ServerAliveInterval=15", "ServerAliveCountMax=4"):
        assert opt in ssh, (opt, ssh)
    assert ssh[ssh.index("-i") + 1] == "/home/x/.ssh/k"
    assert ssh[ssh.index("-p") + 1] == "2222"
    assert ssh[-1] == "Administrator@10.0.0.5"
    scp = S.scp_cmd(cfg, "10.0.0.5")
    assert scp[0] == "scp" and "-P" in scp and "2222" in scp
    assert scp[-1] != "Administrator@10.0.0.5", "the host belongs in the path, not on its own"
    assert S.remote_path(cfg, "10.0.0.5", "C:/fullcast/app/ids.py") == \
        "Administrator@10.0.0.5:C:/fullcast/app/ids.py"
    assert S.win_path(cfg["root"], "app", "ids.py") == "C:/fullcast/app/ids.py"
    return f"ssh {' '.join(ssh[1:6])} … / scp -P {cfg['port']}"


# ------------------------------------------------------------------ the wizard

def test_wizard_happy_path():
    fresh_config()
    agent = FakeAgent()
    cfg, said, ask = run_wizard(agent, ["", "192.168.0.50", "Administrator", "", "", ""])
    text = "\n".join(said)
    assert cfg is not None, text
    assert "Connect a second PC" in text
    assert "You'll paste one block of commands on that PC. Everything else happens from here." in text
    assert "Step 1 of 4 · Turn on SSH on the second PC" in text
    assert "Step 2 of 4 · Connect" in text
    assert "Step 3 of 4 · Sign in without a password" in text
    assert "Step 4 of 4 · Install the renderer on the second PC" in text
    assert "  ✓ Found it at 192.168.0.50." in text, text
    assert "  ✓ Signed in with the key." in text
    assert ("Found: AMD Ryzen 5 5600G with Radeon Graphics · no NVIDIA GPU · 16 GB RAM · "
            "200 GB free on C:") in text, text
    assert ("No NVIDIA GPU, so it will render on the processor: slower than a GPU, but it still "
            "takes chapters off this PC.") in text
    assert "✓ Second PC ready: Ryzen 5 5600G · cpu" in text, text
    assert 'Render a book on both PCs:' in text
    assert "    ./render_dual.sh books/<slug>/plan.json" in text
    assert "Run ./render_dual.sh --setup any time to reconnect or change the second PC." in text
    saved = S.load()
    assert saved["host"] == "192.168.0.50" and saved["user"] == "Administrator"
    assert saved["label"] == "Ryzen 5 5600G · cpu" and saved["gpu"] == "cpu"
    assert saved["macs"] == ["aa:bb:cc:dd:ee:ff"]
    assert ("install", "192.168.0.50", False) in agent.calls
    return f"installed as {saved['label']}, config saved with MACs"


def test_wizard_nvidia_install_uses_cuda():
    fresh_config()
    agent = FakeAgent(probe={"cpu": "Intel Core i7", "gpu": "NVIDIA GeForce RTX 3060", "nvidia": True,
                             "ram_gb": 32, "free_gb": 500, "python": "py"})
    cfg, said, _ = run_wizard(agent, ["", "192.168.0.51", "Administrator", "", "", ""])
    text = "\n".join(said)
    assert cfg["gpu"] == "cuda" and cfg["label"] == "NVIDIA GeForce RTX 3060", cfg
    assert "It has an NVIDIA GPU, so it will render on the GPU." in text
    assert ("install", "192.168.0.51", True) in agent.calls
    return "NVIDIA present: installs with -Cuda and labels itself by the GPU"


def test_wizard_low_ram_warning():
    fresh_config()
    agent = FakeAgent(probe={"cpu": "Some CPU", "gpu": "", "nvidia": False, "ram_gb": 4,
                             "free_gb": 6, "python": "none"})
    _, said, _ = run_wizard(agent, ["", "192.168.0.52", "u", "", "", ""])
    assert "  ! 4 GB RAM / 6 GB free is below what XTTS needs; it may fail." in "\n".join(said)
    return "low RAM / disk warns but still offers the install"


def test_wizard_unreachable_then_retry():
    fresh_config()
    agent = FakeAgent(tcp=[False, True])
    cfg, said, ask = run_wizard(agent, ["", "192.168.0.53", "Administrator", "", "192.168.0.54",
                                        "Administrator", "", "", ""])
    text = "\n".join(said)
    assert ("  ✗ Can't reach 192.168.0.53. Check that both PCs are on the same network, the second "
            "PC is awake, and step 1 finished without red errors. Press Enter to try again, or q to "
            "quit.") in text, text
    assert "  ✓ Found it at 192.168.0.54." in text
    assert cfg["host"] == "192.168.0.54", cfg["host"]
    assert ask.asked[1] == 'Address of the second PC (the "Address:" line): ', ask.asked
    assert '' in ask.asked, "the retry prompt waits for Enter"
    return "wrong address, retried, connected to the right one"


def test_wizard_key_failure_then_quit():
    fresh_config()
    agent = FakeAgent(key=[1, 1])
    cfg, said, ask = run_wizard(agent, ["", "192.168.0.55", "Administrator", "", "q"])
    text = "\n".join(said)
    assert cfg is None, "q must quit without a config"
    assert ("  ✗ The key didn't work. If that PC uses a Microsoft account, the password is your "
            "Microsoft account password. Press Enter to try again, or q to quit.") in text, text
    assert S.load() is None, "nothing may be saved when the user quits"
    assert "✓ Second PC ready" not in text
    return "key failure, retried, q quits cleanly with nothing saved"


def test_wizard_quit_before_install():
    fresh_config()
    agent = FakeAgent()
    cfg, said, _ = run_wizard(agent, ["", "192.168.0.56", "Administrator", "q"])
    assert cfg is None
    saved = S.load()
    assert saved and saved["host"] == "192.168.0.56", "step 3 saves the connection itself"
    assert saved["label"] == "", "but quitting before the install must not fake a label"
    return "q at the install prompt keeps the connection, leaves the label empty"


def test_status_labels():
    import contextlib
    import io
    fresh_config()
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        assert S.status() == 1
        S.save(dict(S.DEFAULTS, host="10.0.0.5", user="u", label="Ryzen 5 5600G · cpu"))
        S.find_host = lambda cfg, **kw: "10.0.0.5"
        assert S.status() == 0
    assert "Ryzen 5 5600G · cpu" in out.getvalue() and "10.0.0.5" in out.getvalue()
    return "status: exit 1 with no config, 0 when the PC answers, label + host printed"


# ------------------------------------------------------------------ runner

def main():
    tests = [test_config_roundtrip, test_load_ignores_a_broken_file, test_find_host_uses_the_saved_ip,
             test_find_host_matches_a_mac_and_saves, test_find_host_sweeps_then_gives_up,
             test_ssh_and_scp_arguments, test_wizard_happy_path, test_wizard_nvidia_install_uses_cuda,
             test_wizard_low_ram_warning, test_wizard_unreachable_then_retry,
             test_wizard_key_failure_then_quit, test_wizard_quit_before_install,
             test_status_labels]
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
