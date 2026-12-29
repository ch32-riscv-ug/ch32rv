#!/usr/bin/env python3
"""The bench test of ch32rv: the same cases, in the same order, on Linux, Windows and macOS.

  python3 tests/bench/bench.py --tool target/release/ch32rv            every board of bench.local.toml
  python3 tests/bench/bench.py --tool ... --board v203 --case gdb      some boards, some cases
  python3 tests/bench/bench.py --tool ... --list                       what would run; opens nothing

Boards on different probes run at the same time. Exit code: 0 all passed, 1 a case failed, 2 usage.
Python 3.11 or later, no packages. See README.ja.md."""
import argparse
import concurrent.futures
import hashlib
import json
import os
import pathlib
import platform
import re
import shlex
import signal
import subprocess
import sys
import time
import tomllib

HERE = pathlib.Path(__file__).resolve().parent
IMAGE = HERE / "bench.bin"
A0 = 0x12345678
WINDOWS = os.name == "nt"
# A gdb command that keeps the session open until it is killed.
HOLD = "shell " + ("ping -n 60 127.0.0.1" if WINDOWS else "sleep 60")
ADDRESS = re.compile(r"(wchlink://[0-9A-Fa-f]{12}|oep://[0-9a-f]{12,16}(/[A-Za-z0-9_-]+)?)")
BOARD_KEYS = {"name", "address", "expect", "skip", "core1_elf", "core1_break", "core1_watch"}
# en: The parts with 16 registers (rv32e). ja: レジスタが 16 本の石(rv32e)。
RV32E = ("CH32V00",)
# en: The parts whose triggers can watch data. ja: 変数の読み書きで止められる石。
WATCHES = ("CH32V407", "CH32H417")


class Failed(Exception):
    """A case did not do what it must."""


class Skipped(Exception):
    """A case does not apply to this board."""


def need(ok, why):
    if not ok:
        raise Failed(why)


def load(path):
    """The bench file, checked whole before any board is opened."""
    data = tomllib.loads(pathlib.Path(path).read_text(encoding="utf-8"))
    # `core` is the board package's own (ArduinoCore-CH32RV reads the same file).
    unknown = set(data) - {"gdb", "board", "discovery", "core"}
    if unknown:
        raise ValueError(f"unknown keys: {sorted(unknown)}")
    boards = data.get("board") or []
    names = set()
    for b in boards:
        if set(b) - BOARD_KEYS or not {"name", "address", "expect"} <= set(b):
            raise ValueError(f"a board needs name, address, expect and knows only {sorted(BOARD_KEYS)}: {b}")
        if not ADDRESS.fullmatch(b["address"]):
            raise ValueError(f"{b['name']}: not a complete probe address: {b['address']}")
        if not re.fullmatch(r"CH32[A-Z0-9]{4,}", b["expect"]):
            raise ValueError(f"{b['name']}: expect names a part or a family (CH32V203...): {b['expect']}")
        if b["name"] in names:
            raise ValueError(f"two boards are named {b['name']}")
        bad = set(b.get("skip", {})) - set(CASES)
        if bad:
            raise ValueError(f"{b['name']}: skip names no case: {sorted(bad)}")
        names.add(b["name"])
    return data


def same_chip(expect, target):
    names = [target.get("sku") or "", target.get("family") or ""]
    return any(n.upper().startswith(expect.upper()) for n in names)


class Board:
    def __init__(self, conf, tool, gdb, out):
        self.conf, self.tool, self.gdb = conf, str(tool), gdb
        self.name, self.address = conf["name"], conf["address"]
        self.out = out / self.name
        self.out.mkdir(parents=True)
        # en: Two 4 KiB images that differ in every byte after the program. Both start with it: a
        # CH32H417 whose first instruction traps resets for ever and needs an unbrick.
        # ja: 中身の違う 4 KiB の image 2 つ。どちらも先頭は走るプログラム(H417 は起動できない image で
        # reset を繰り返し、unbrick が要る)。
        self.up, self.down = self.out / "up.bin", self.out / "down.bin"
        program = IMAGE.read_bytes()
        rest = bytes(i & 0xFF for i in range(len(program), 4096))
        self.up.write_bytes(program + rest)
        self.down.write_bytes(program + bytes(x ^ 0xFF for x in rest))
        self.family = ""
        self.log = None
        self.case = ""

    def note(self, text):
        with open(self.out / f"{self.case}.log", "a", encoding="utf-8") as f:
            f.write(text.rstrip() + "\n")

    def run(self, argv, timeout=60):
        start = time.monotonic()
        p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             start_new_session=not WINDOWS)
        try:
            got, err = p.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            kill(p.pid)  # gdb's server too: it would keep the probe
            got, err = p.communicate()
            self.note(f"$ {argv}\ntimeout after {timeout} s\n{got}\n{err}")
            raise Failed(f"no end after {timeout} s: {argv[1:4]}") from None
        out = got.decode("utf-8", "replace")
        code, text = p.returncode, out + err.decode("utf-8", "replace")
        took = time.monotonic() - start
        self.note(f"$ {argv}\n{text}\nexit {code}, {took:.2f} s\n")
        return code, text, out, took

    def cli(self, *args, code=0, timeout=60):
        """Run ch32rv on this board; its exit code must be `code`."""
        got, text, out, _ = self.run([self.tool, *args, "--probe", self.address, "--non-interactive"], timeout)
        need(got == code, f"ch32rv {' '.join(args[:3])}: exit {got}, not {code}: {text.strip()[-300:]}")
        return text, out

    def server(self, *extra, late=0):
        argv = [self.tool, "gdb", "--pipe", "--probe", self.address, *extra]
        if late:
            argv = [sys.executable, str(HERE / "delay.py"), str(late), *argv]
        # gdb takes a backslash for an escape; Windows takes either slash.
        return subprocess.list2cmdline(argv).replace("\\", "/") if WINDOWS else shlex.join(argv)

    def elf(self):
        return HERE / ("bench-rv32e.elf" if self.family.startswith(RV32E) else "bench-rv32i.elf")

    def gdb_argv(self, commands, elf=None, late=0, extra=()):
        # gdb's own patience (2 s an answer), which is what an IDE has.
        first = ["set confirm off", "set pagination off", "set breakpoint pending off",
                 f"target extended-remote | {self.server(*extra, late=late)}"]
        argv = [self.gdb, "-nx", "-batch", str(elf or self.elf())]
        for c in [*first, *commands]:
            argv += ["-ex", c]
        return argv

    def gdb_do(self, *commands, elf=None, late=0, extra=(), timeout=60):
        """One gdb session; returns what it printed and how long it took."""
        _, text, _, took = self.run(self.gdb_argv(commands, elf, late, extra), timeout)
        for bad in ("Remote replied unexpectedly", "Remote connection closed", "could not connect",
                    "Remote communication error", "packet reply is too"):
            need(bad not in text, f"gdb: {bad}: {text.strip()[-300:]}")
        return text, took

    def round_counter(self):
        text, _ = self.gdb_do('printf "s0=%u a0=%u\\n", $s0, $a0', "detach")
        return values(text, "s0")[0], values(text, "a0")[0]

    def must_run(self):
        """The test program goes round: its counter moves between two sessions."""
        first, a0 = self.round_counter()
        time.sleep(0.2)
        second, _ = self.round_counter()
        need(a0 == A0, f"a0 is {a0:#x}, not {A0:#x}: not the bench program?")
        need(first != second, f"the program stands still (s0 = {first})")

    def broker_pid(self):
        _, out = self.cli("broker", "endpoint", "--json")
        return json.loads(out)["result"]["pid"]


def values(text, name):
    got = [int(v, 0) for v in re.findall(rf"\b{name}=(\w+)", text)]
    need(got, f"gdb did not print {name}: {text.strip()[-300:]}")
    return got


def kill(pid, *more):
    """End a process and all it started, and `more`, with no chance to clean up. By parent, not by
    group: gdb gives the server it starts a group of its own."""
    if WINDOWS:
        for p in (pid, *more):
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(p)], capture_output=True)
        return
    children = {}
    for line in subprocess.run(["ps", "-A", "-o", "pid=,ppid="], capture_output=True, text=True).stdout.splitlines():
        child, parent = map(int, line.split())
        children.setdefault(parent, []).append(child)
    todo = [pid]
    for p in todo:
        todo += children.get(p, [])
    for p in [*todo, *more]:
        try:
            os.kill(p, signal.SIGKILL)
        except ProcessLookupError:
            pass


# --- the cases, in the order they run ---------------------------------------------------------

def flash(b):
    """Two images, each written over the other and compared by an own read."""
    for image, other in ((b.up, b.down), (b.down, b.up)):
        b.cli("flash", str(image), "--confirm-run", "pc")
        back = b.out / "readback.bin"
        b.cli("read", "--range", "0x08000000+4096", "-o", str(back))
        need(back.read_bytes() == image.read_bytes(), "the bytes read back are not the image")
        b.cli("verify", str(image))
        b.cli("verify", str(other), code=30)
    b.must_run()


def flash_again(b):
    """Writes in a row (a CH549 Link once failed every second one)."""
    for image in (b.up, b.down, b.up, b.down):
        b.cli("flash", str(image))
    b.must_run()


def reset(b):
    for _ in range(3):
        b.cli("reset", "--confirm-run")
    b.must_run()


def not_running(b):
    """A program whose first instruction traps is told not to be running."""
    if b.family.startswith("CH32V103"):
        raise Skipped("a CH32V103 does not go back to address 0 on the trap")
    trap = b.out / "trap.bin"
    trap.write_bytes(bytes(256))
    try:
        b.cli("flash", str(trap), "--confirm-run", "pc", code=50)
        b.cli("reset", "--confirm-run", code=50)
        # A step there never ends by itself; the session must live on.
        text, _ = b.gdb_do("stepi", 'printf "pc=%u\\n", $pc', "detach")
        values(text, "pc")
        # Again while the session's broker is still there: another way to the same answer.
        b.cli("flash", str(trap), "--confirm-run", "pc", code=50)
        b.cli("reset", "--confirm-run", code=50)
    finally:
        b.cli("flash", str(IMAGE), "--confirm-run")
    b.must_run()


def gdb(b):
    """Breakpoint, step, registers, detach."""
    text, took = b.gdb_do("break *tick", "continue", 'printf "one=%u\\n", $s0', "continue",
                          'printf "two=%u\\n", $s0', "delete", "stepi", 'printf "pc=%u\\n", $pc', "detach", timeout=90)
    one, two, pc = values(text, "one")[0], values(text, "two")[0], values(text, "pc")[0]
    need(two == (one + 1) & 0xFFFFFFFF, f"two stops, but s0 went from {one} to {two}")
    need(pc & 0xFFFF == 0x1C, f"a step from tick (0x18) ended at {pc:#x}, not 0x1c")
    # Without hardware triggers a breakpoint is a flash page rewritten; a CH32V103 took over 20 s
    # when each one gdb takes out and puts back was written.
    need(took < 10, f"the session took {took:.1f} s (limit 10 s)")
    b.must_run()


def gdb_other_address(b):
    """Breakpoints in one flash page by both of its addresses (0x18 and 0x08000018): every continue
    comes back, and nothing stays in the flash."""
    stops = 8
    # A CH32H417 has four triggers and takes no breakpoint in its flash: no fifth one there.
    fifth = [] if b.family.startswith("CH32H417") else ["break *0x0800001c"]
    text, _ = b.gdb_do("monitor reset halt", "break *0x08000020", "break *0x08000018", *fifth, "break *0x18",
                       "break *0xc", *["continue", 'printf "pc=%u s0=%u\\n", $pc, $s0'] * stops, "delete", "detach")
    got = list(zip((pc & 0xFFFF for pc in values(text, "pc")), values(text, "s0")))
    if " 0 hardware breakpoint slot" in text:
        # In the flash a breakpoint stops the program by whichever address it runs.
        want = [(pc, s0) for s0 in (0, 1) for pc in (0xC, 0x18, 0x1C, 0x20)]
        want = [(pc, s0 + (pc != 0xC)) for pc, s0 in want]
        need(got == want, f"the stops were {got}, not {want}")
    else:
        # A trigger watches the one address it was given.
        need(len(got) == stops and got[-1][1] > got[0][1], f"the program did not go on: {got}")
    b.cli("verify", str(IMAGE))
    b.must_run()


def gdb_watch(b):
    """watch / rwatch / awatch on a loop in RAM: each write to the variable stops, by whichever
    store; a part whose triggers cannot watch data refuses, and the session goes on."""
    # A CH32H417 has no RAM at 0x20000000.
    ram = 0x20120400 if b.family.startswith("CH32H417") else 0x20000400
    var = ram + 0x40
    # addi a3,a3,1; sw a3,0(a2); sb a3,5(a2); lw a4,8(a2); j .-16
    code = (0x00168693, 0x00D62023, 0x00D602A3, 0x00862703, 0xFF1FF06F)
    setup = ["break *tick", "continue", "delete"]
    setup += [f"set *(unsigned*){ram + 4 * i:#x} = {w:#x}" for i, w in enumerate(code)]
    setup += [f"set *(unsigned*){var + 4 * i:#x} = 0" for i in range(4)]
    setup += [f"set $a2 = {var:#x}", "set $a3 = 0x100", f"set $pc = {ram:#x}"]
    where = 'printf "at=%u\\n", $pc'
    count = 'printf "a3=%u\\n", $a3'
    able = b.family.startswith(WATCHES)
    if not able:
        text, _ = b.gdb_do(*setup, f"watch *(int*){var:#x}", "continue", "delete", count, "detach")
        need("Could not insert hardware watchpoint" in text, f"watch was not refused: {text[-300:]}")
        need(values(text, "a3")[0] == 0x100, "the program ran on after the refusal")
        b.cli("reset", "--confirm-run")
        b.must_run()
        return
    text, took = b.gdb_do(
        *setup,
        f"watch *(int*){var:#x}", "continue", count, "continue", count, "delete",
        # One byte in the middle of a word, with a second watchpoint set.
        f"watch *(unsigned char*){var + 5:#x}", f"rwatch *(int*){var + 8:#x}",
        "continue", where, "continue", where, "continue", where, "delete",
        f"awatch *(int*){var + 8:#x}", "continue", where, "delete",
        "stepi", count, "detach", timeout=90)
    need("Could not insert" not in text, f"watch was refused: {text[-300:]}")
    rounds = values(text, "a3")
    need(rounds[:2] == [0x101, 0x102], f"two writes, but the loop's counter was {rounds[:2]}")
    news = [int(v) for v in re.findall(r"New value = (\d+)", text)]
    need(news[:2] == [0x101, 0x102], f"the new values were {news}")
    places = [v - ram for v in values(text, "at")]
    # Right after the store (GDB steps over it); a load is told before or after it.
    need(places[0] == 12 and places[1] in (12, 16) and places[2] == 12 and places[3] in (12, 16),
         f"stopped at {places}")
    need(text.count("Hardware read watchpoint") >= 2 and "Hardware access (read/write) watchpoint" in text,
         "the kinds of the stops are not told")
    need(took < 20, f"the session took {took:.1f} s (limit 20 s)")
    b.cli("reset", "--confirm-run")
    b.must_run()


def gdb_load(b):
    text, _ = b.gdb_do("monitor reset halt", "load", "monitor reset halt", "break *tick", "continue",
                       'printf "one=%u\\n", $s0', "delete", "detach")
    need(values(text, "one")[0] == 1, "the first stop after a reset is not the first round")
    b.must_run()


def bad_address(b):
    """Looking at an address that does not exist leaves the program's registers alone."""
    if b.family.startswith("CH32V103"):
        raise Skipped("no address makes a load trap on a CH32V103 (16 regions tried)")

    def csrs():
        return [b.cli("dbg", "reg", "read", f"csr:{n}")[1].split("=")[-1].strip() for n in ("0x342", "0x343")]

    b.cli("dbg", "reg", "write", "csr:0x342", "0xb")
    was = csrs()
    # Which of these traps depends on the part (0xfffffff0 does not on a V003, V006, V203, V205 or
    # L103); 0x20100000 is RAM on a CH32H417, so it is only read.
    looks = [f"x/1x{size} {a}" for a in ("0x60000000", "0xfffffff0", "0x00100000", "0x20100000") for size in "wb"]
    text, _ = b.gdb_do(*looks, "set var *(int *)0xfffffff0 = 1", 'printf "a0=%u\\n", $a0', "detach")
    need("Cannot access memory" in text, "every address answered: this case tested nothing")
    need(values(text, "a0")[0] == A0, f"a0 is {values(text, 'a0')[0]:#x} after the look")
    now = csrs()
    need(was == now, f"mcause, mtval were {was} and are {now} after the look")
    b.must_run()


def gdb_late(b):
    """A server slower than gdb's first wait (gdb asks twice)."""
    text, _ = b.gdb_do('printf "a0=%u\\n", $a0', "detach", late=6)
    need(values(text, "a0")[0] == A0, "wrong a0")


def gdb_busy(b):
    """A second gdb on a board that is being debugged shows why it is refused."""
    first = subprocess.Popen(b.gdb_argv([HOLD]),
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                             start_new_session=not WINDOWS)
    try:
        # Another command is refused only once the first session holds the board.
        end = time.monotonic() + 15
        while b.run([b.tool, "target", "info", "--probe", b.address, "--non-interactive"])[0] != 13:
            need(time.monotonic() < end and first.poll() is None, "the first gdb never held the board")
            time.sleep(0.2)
        _, text, _, _ = b.run(b.gdb_argv([]))
        need("device-busy" in text and "is debugging" in text, f"gdb did not show the reason: {text.strip()[-300:]}")
    finally:
        kill(first.pid)
        first.wait()
    b.cli("reset", "--confirm-run")
    b.must_run()


def killed_debugger(b):
    """gdb, its server and the broker end at once with a breakpoint set: reset, flash and the
    next session each make the program run again. On a part without hardware triggers the
    breakpoint is in the flash, and a reset does not take it out."""
    heal = {
        "reset": lambda: b.cli("reset", "--confirm-run", timeout=90),
        "flash": lambda: b.cli("flash", str(IMAGE), "--confirm-run", timeout=90),
        "gdb": lambda: b.gdb_do("detach", timeout=90),
    }
    # A CH32H417 takes up to 10 s for a flash by itself.
    limits = {"reset": 5, "flash": 15 if b.family.startswith("CH32H417") else 5, "gdb": 5}
    text, _ = b.gdb_do("detach")
    in_flash = " 0 hardware breakpoint slot" in text
    if in_flash:
        del heal["reset"]
    for name, do in heal.items():
        argv = b.gdb_argv(["set breakpoint always-inserted on", "hbreak *tick", "continue", "echo armed\\n", HOLD])
        out = b.out / f"killed-{name}.txt"
        with open(out, "wb") as f:
            p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=f, stderr=f, start_new_session=not WINDOWS)
            end = time.monotonic() + 30
            while b"armed" not in out.read_bytes() and time.monotonic() < end and p.poll() is None:
                time.sleep(0.1)
            broker = b.broker_pid()
            kill(p.pid, *([broker] if broker else []))
            p.wait()
        text = out.read_text(encoding="utf-8", errors="replace")
        b.note(text)
        need("Breakpoint 1, " in text and "armed" in text, f"no hardware breakpoint was set: {text[-300:]}")
        start = time.monotonic()
        did = do()
        took = time.monotonic() - start
        if in_flash and name == "gdb":
            need("took breakpoints out" in did[0], "the next session did not put the flash page back")
        need(took < limits[name], f"{name} after the kill took {took:.1f} s (limit {limits[name]} s)")
        b.must_run()


def killed_broker(b):
    """Only the broker is killed: the next session starts without a long wait."""
    p = subprocess.Popen(b.gdb_argv([HOLD]),
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=not WINDOWS)
    pid, end = None, time.monotonic() + 15
    while not pid and time.monotonic() < end:
        time.sleep(0.2)
        pid = b.broker_pid()
    time.sleep(1)
    # The broker first, while the session still uses it; then the session, which could not end it.
    if pid:
        kill(pid)
    time.sleep(0.5)
    kill(p.pid)
    p.wait()
    need(pid, "no broker ran during a gdb session")
    limit = 3
    _, took = b.gdb_do("detach")
    need(took < limit, f"the session after the kill took {took:.1f} s (limit {limit} s)")
    b.cli("reset", "--confirm-run")
    b.must_run()


def core1(b):
    """CH32H417 core 1: a breakpoint in the sketch, which runs there."""
    if "core1_elf" not in b.conf:
        raise Skipped("no core1_elf for this board")
    elf = pathlib.Path(b.conf["core1_elf"])
    try:
        b.cli("flash", str(elf), "--confirm-run")
        text, _ = b.gdb_do("monitor reset halt", f"break {b.conf.get('core1_break', 'loop')}", "continue",
                           'printf "stopped=%u\\n", $pc', "continue", "delete", "detach", elf=elf,
                           extra=("--core", "1"))
        need(len(re.findall(r"Breakpoint 1, ", text)) == 2, f"not two stops: {text[-300:]}")
        if "core1_watch" in b.conf:
            text, _ = b.gdb_do("monitor reset halt", f"watch {b.conf['core1_watch']}", "continue", "continue",
                               "delete", "detach", elf=elf, extra=("--core", "1"))
            need(text.count("New value = ") == 2, f"not two writes seen: {text[-300:]}")
        b.cli("reset", "--confirm-run")
    finally:
        b.cli("flash", str(IMAGE), "--confirm-run")


def boot_area(b):
    """CH32H417: the bootloader's own bytes given to flash write nothing, and other bytes are refused."""
    if not b.family.startswith("CH32H417"):
        raise Skipped("CH32H417 only")
    boot, other = b.out / "boot.bin", b.out / "boot-other.bin"
    where = "0x1fff0000"
    b.cli("read", "--range", f"{where}+0x2c00", "-o", str(boot))
    was = boot.read_bytes()
    if was[:4] in (bytes(4), b"\xff" * 4, bytes.fromhex("39e339e3")):
        raise Skipped("the BOOT area holds no bootloader")
    b.cli("flash", str(boot), "--at", where)
    other.write_bytes(bytes([was[0] ^ 1]) + was[1:])
    b.cli("flash", str(other), "--at", where, code=24)
    after = b.out / "boot-after.bin"
    b.cli("read", "--range", f"{where}+0x2c00", "-o", str(after))
    need(after.read_bytes() == was, "the BOOT area changed")


CASES = {f.__name__.replace("_", "-"): f for f in (
    flash, flash_again, reset, not_running, gdb, gdb_other_address, gdb_watch, gdb_load, bad_address, gdb_late, gdb_busy,
    killed_debugger, killed_broker, core1, boot_area)}


def run_board(b, cases):
    """Every case on one board. Nothing is written unless the chip is the one the file names."""
    results = []

    def step(name, do):
        b.case = name
        start = time.monotonic()
        state, why = "pass", ""
        try:
            do()
        except Skipped as e:
            state, why = "skip", str(e)
        except Failed as e:
            state, why = "FAIL", str(e)
        except Exception as e:  # a broken case is a failed one
            state, why = "FAIL", f"{type(e).__name__}: {e}"
        r = {"board": b.name, "case": name, "state": state, "seconds": round(time.monotonic() - start, 1), "why": why}
        results.append(r)
        print(f"{state:4} {b.name:12} {name:16} {r['seconds']:6.1f} s  {why[:160]}", flush=True)
        return state != "FAIL"

    def identify():
        _, out = b.cli("target", "info", "--json")
        target = json.loads(out).get("target") or {}
        need(same_chip(b.conf["expect"], target),
             f"the chip is {target.get('sku') or target.get('family')}, not {b.conf['expect']}: nothing was written")
        b.family = (target.get("sku") or target.get("family") or "").upper()

    if not step("identify", identify):
        return results
    skip = b.conf.get("skip", {})

    def ready():
        b.cli("flash", str(IMAGE), "--confirm-run")

    if cases and not step("prepare", ready):
        return results
    for name in cases:
        if name in skip:
            step(name, lambda name=name: (_ for _ in ()).throw(Skipped(skip[name])))
        elif not step(name, lambda name=name: CASES[name](b)):
            # The next case starts from a known state; a board that cannot get there is given up.
            if not step(f"recover-{name}", ready):
                break
    return results


def discovery(tool, out, times, addresses):
    """`arduino discovery` again and again: it never dies, and lists every board's probe."""
    log = open(out / "discovery.log", "w", encoding="utf-8")
    start, why = time.monotonic(), ""
    for n in range(times):
        try:
            p = subprocess.run([str(tool), "arduino", "discovery"], input=b'HELLO 1 "bench"\nSTART\nLIST\nQUIT\n',
                               capture_output=True, timeout=30)
        except subprocess.TimeoutExpired:
            why = f"run {n + 1}: no end after 30 s"
            break
        text = p.stdout.decode("utf-8", "replace")
        log.write(f"{n + 1}: exit {p.returncode}\n{text}\n{p.stderr.decode('utf-8', 'replace')}\n")
        missing = [a for a in addresses if a not in text]
        if p.returncode or missing:
            why = f"run {n + 1}: exit {p.returncode}, missing {missing}"
            break
    log.close()
    r = {"board": "(host)", "case": "discovery", "state": "FAIL" if why else "pass",
         "seconds": round(time.monotonic() - start, 1), "why": why or f"{times} times"}
    print(f"{r['state']:4} {'(host)':12} {'discovery':16} {r['seconds']:6.1f} s  {r['why'][:160]}", flush=True)
    return [r]


def summary(meta, results):
    lines = [f"# ch32rv bench: {'FAIL' if any(r['state'] == 'FAIL' for r in results) else 'pass'}", ""]
    lines += [f"- {k}: {v}" for k, v in meta.items()] + [""]
    boards = list(dict.fromkeys(r["board"] for r in results))
    cases = list(dict.fromkeys(r["case"] for r in results))
    lines += ["| case | " + " | ".join(boards) + " |", "|---" * (len(boards) + 1) + "|"]
    cell = {(r["board"], r["case"]): f"{r['state']} {r['seconds']}" if r["state"] != "skip" else "skip" for r in results}
    lines += [f"| {c} | " + " | ".join(cell.get((b, c), "") for b in boards) + " |" for c in cases]
    lines += [""] + [f"- {r['state']} {r['board']} {r['case']}: {r['why']}" for r in results if r["state"] != "pass"]
    return "\n".join(lines) + "\n"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tool", type=pathlib.Path, required=True, help="the ch32rv to test")
    ap.add_argument("--bench", type=pathlib.Path, default=HERE / "bench.local.toml", help="the boards that may be written")
    ap.add_argument("--board", action="append", default=[], help="only this board (repeat for more)")
    ap.add_argument("--case", action="append", default=[], choices=list(CASES) + ["discovery"], help="only this case")
    ap.add_argument("--out", type=pathlib.Path, help="result directory (default: tests/bench/results/<time>)")
    ap.add_argument("--list", action="store_true", help="show what would run and open nothing")
    a = ap.parse_args(argv)
    try:
        conf = load(a.bench)
        tool = a.tool.resolve(strict=True)
        boards = conf.get("board") or []
        unknown = set(a.board) - {b["name"] for b in boards}
        if unknown:
            raise ValueError(f"no board named {sorted(unknown)} in {a.bench}")
        boards = [b for b in boards if not a.board or b["name"] in a.board]
        gdb_path = conf.get("gdb")
        if boards and not (gdb_path and pathlib.Path(gdb_path).exists()):
            raise ValueError(f"gdb: no such file: {gdb_path}")
    except (OSError, ValueError) as e:
        print(f"bench: {e}", file=sys.stderr)
        return 2
    cases = [c for c in CASES if not a.case or c in a.case]
    with_discovery = conf.get("discovery", 10) if not a.case or "discovery" in a.case else 0
    if a.list:
        for b in boards:
            print(b["name"], b["address"], b["expect"], ", ".join(c for c in cases if c not in b.get("skip", {})))
        return 0
    out = (a.out or HERE / "results" / time.strftime("%Y%m%d-%H%M%S")).resolve()
    out.mkdir(parents=True)
    version = subprocess.run([str(tool), "--version"], capture_output=True, text=True).stdout.strip()
    meta = {"tool": version, "sha256": hashlib.sha256(tool.read_bytes()).hexdigest(),
            "host": f"{platform.system()} {platform.release()} {platform.machine()}",
            "started": time.strftime("%Y-%m-%d %H:%M:%S %z")}
    start = time.monotonic()
    # One probe does one thing at a time; different probes do not wait for each other.
    probes = {}
    for b in boards:
        probes.setdefault(re.match(r"\w+://[^/]+", b["address"])[0], []).append(b)
    results = []
    def work(group):
        return [r for b in group for r in run_board(Board(b, tool, gdb_path, out), cases)]

    with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
        jobs = []
        if with_discovery:
            jobs.append(pool.submit(discovery, tool, out, with_discovery, [b["address"] for b in boards]))
        if not a.case or cases:
            jobs += [pool.submit(work, group) for group in probes.values()]
        for job in jobs:
            results += job.result()
    meta["seconds"] = round(time.monotonic() - start)
    (out / "result.json").write_text(json.dumps({**meta, "results": results}, indent=2), encoding="utf-8")
    text = summary(meta, results)
    (out / "summary.md").write_text(text, encoding="utf-8")
    failed = sum(r["state"] == "FAIL" for r in results)
    print(f"\n{sum(r['state'] == 'pass' for r in results)} passed, {failed} failed, "
          f"{sum(r['state'] == 'skip' for r in results)} skipped, {meta['seconds']} s: {out / 'summary.md'}")
    return 1 if failed or not results else 0


if __name__ == "__main__":
    sys.exit(main())
