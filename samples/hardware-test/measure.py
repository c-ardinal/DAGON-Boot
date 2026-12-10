#!/usr/bin/env python3
"""Hardware measurements the firmware has a measuring build for: writes a
node with that build through `dagon flash`, reads the value it keeps (a
debug probe reads it by symbol; blinks on the board's `[boot] led` light,
e.g. the display backlight, where it has no probe), checks it against its limit, records it, and writes the node's
normal build back. See README.md, "Measurements".

    python measure.py stage0-verify --project <project> --dagon <exe> --node <id> --key <file>
                                    [--probe <sel> | --drive <dir>] [--out <dir>]
    python measure.py listen-time   --project <project> --dagon <exe> --node <id> --key <file>
                                    [--probe <sel>] [--chip <chip>] [--drive <dir>] [--out <dir>]
    python measure.py decide-time   (the same arguments as listen-time)
    python measure.py masked-time   --project <project> --dagon <exe> --node <id> --key <file>
                                    [--probe <sel>] [--chip <chip>] [--drive <dir>] [--out <dir>]
    python measure.py erase-time    (the same arguments as masked-time)
    python measure.py budgets       <record folder>...
    python measure.py boot-time     <record folder>...
    python measure.py restore       --project <project>
    python measure.py selftest

A measuring build is switched on by naming its feature in the `default`
features of the package `dagon flash` builds (the node's stage0 in the
DAGON source, or the node's boot crate) for the one write, then put back
byte for byte; a copy waits beside the file until then (`restore` puts
back any copy a stopped run left). A boot crate's build refuses a manifest
its dependency graph was not checked for (`graph.stamp`, `dagon gen`), but
a default line that names only the crate's own features keeps the check
(every feature was checked): the boot core's measuring builds are switched
on through the boot crate's own `listen-time` and `decide-time`, which
`dagon gen` writes into it.
"""

import argparse
import datetime as dt
import json
import re
import struct
import subprocess
import sys
import time
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
BACKUP = ".measure-backup"


# What each measurement builds and reads. `package` is where the feature
# goes: "stage0" is targets/mcu/<mcu>/stage0 in the DAGON source, "boot" the
# node's boot crate (<project>/boot/<id>), "app" the node's app crate
# (dagon.toml `[build.<id>] package`). `part` is the folder dagon flash
# builds that part in (<project>/out/flash/target/<part>); the boot core
# builds in the boot crate's target folder (<project>/out/boot/target), the
# app in its own crate's.
MEASUREMENTS = {
    "stage0-verify": {
        "package": "stage0",
        "feature": "verify-time",
        "part": "stage0",
        "symbols": ["DAGON_VERIFY_CYCLES", "DAGON_VERIFY_COUNT"],
        # Longest wait for the check: RP2040 on its ring oscillator at
        # 1.8 MHz takes up to 28 s (lifecycle-events, "Stage0's clock").
        "wait_s": 35,
    },
    # The boot core's measuring builds wait out stage0's check first.
    "listen-time": {
        "package": "boot",
        "feature": "listen-time",
        "part": "bootcore",
        "symbols": ["DAGON_LISTEN_US"],
        "wait_s": 35,
    },
    "decide-time": {
        "package": "boot",
        "feature": "decide-time",
        "part": "bootcore",
        "symbols": ["DAGON_DECIDE_US"],
        # Stage0's check and the decision's check of the app.
        "wait_s": 65,
    },
    # The app times every critical section of DAGON's guard while it runs;
    # the user drives the node in between (read only).
    "masked-time": {
        "package": "app",
        "feature": "dagon-mcu-{mcu}/masked-time",
        "part": None,
        "symbols": ["DAGON_MASKED_MAX_US", "DAGON_MASKED_COUNT"],
        # The boot to the app: stage0's check and the boot decision.
        "wait_s": 65,
    },
    # The app times every flash erase, the watchdog's feeds and the reply
    # after an erase while it runs; the user starts a write to the node in
    # between (read only).
    "erase-time": {
        "package": "app",
        "feature": "dagon-mcu-{mcu}/erase-time",
        "part": None,
        "symbols": ["DAGON_ERASE_MAX_US", "DAGON_ERASE_COUNT", "DAGON_ERASE_LOST_MAX_US",
                    "DAGON_FEED_GAP_MAX_MS", "DAGON_RECOVER_MAX_MS"],
        "wait_s": 65,
    },
}
# The margin the listen window may add beyond itself.
LISTEN_MARGIN_MS = 10
# The longest `[execution] masked_max_us` a definition may state
# (dagon-topology MASKED_MAX_US_LIMIT).
MASKED_MAX_US_LIMIT = 1000
# Seconds after the app starts at which a node with no probe blinks the
# longest masking (dagon-mcu-common masked_time::READOUT_AFTER_S).
MASKED_READOUT_AFTER_S = 180
# The margin over the worst value measured (lifecycle-events 11.3: the
# worst value plus a margin): the firmware times only the work inside each
# critical section, not masking, the guard's borrow and unmasking around
# it, and its clock counts whole microseconds. The definition takes twice
# the worst, and at least MASKED_MIN_MARGIN_US more.
MASKED_MIN_MARGIN_US = 10


# Seconds without a new erase after which a node with no probe blinks the
# erase records (dagon-mcu-rp2040 node::ERASE_QUIET_S).
ERASE_QUIET_S = 30
# How far the app's clock may fall behind the reference over one erase and
# still count as continuous: the reference's rate is calibrated against
# that clock over 10 ms (the F401's cycle counter), so a part in a hundred
# plus 1 ms is the calibration's error, not a lost timer period.
CLOCK_LOSS_TOLERANCE = (1 / 100, 1_000)


def masked_definition(us):
    """The `masked_max_us` to write for a worst measured value `us`."""
    return max(2 * us, us + MASKED_MIN_MARGIN_US)


# ---- files -------------------------------------------------------------


def with_default_feature(text, feature):
    """Cargo.toml `text` with `feature` added to `[features] default`
    (made when missing); the rest of the file unchanged."""
    lines = text.splitlines(keepends=True)
    start = next((i for i, l in enumerate(lines) if l.strip() == "[features]"), None)
    if start is None:
        nl = "" if text.endswith("\n") or not text else "\n"
        return f'{text}{nl}\n[features]\ndefault = ["{feature}"]\n'
    end = next((i for i in range(start + 1, len(lines)) if lines[i].lstrip().startswith("[")), len(lines))
    for i in range(start + 1, end):
        m = re.match(r'^(\s*default\s*=\s*\[)(.*)\]\s*$', lines[i])
        if m:
            have = [s.strip() for s in m.group(2).split(",") if s.strip()]
            if f'"{feature}"' in have:
                return text
            lines[i] = f"{m.group(1)}{', '.join(have + [chr(34) + feature + chr(34)])}]\n"
            return "".join(lines)
    lines.insert(start + 1, f'default = ["{feature}"]\n')
    return "".join(lines)


class Switched:
    """`path` with `feature` in its default features while inside; the
    original bytes back afterwards, also on an error or Ctrl-C."""

    def __init__(self, path, feature):
        self.path = Path(path)
        self.feature = feature
        self.backup = self.path.with_name(self.path.name + BACKUP)

    def __enter__(self):
        if self.backup.exists():
            raise SystemExit(f"{self.backup} exists: a run stopped before it put the file back; run `restore` first")
        original = self.path.read_bytes()
        self.backup.write_bytes(original)
        self.path.write_bytes(with_default_feature(original.decode("utf-8"), self.feature).encode("utf-8"))
        return self

    def __exit__(self, *exc):
        self.path.write_bytes(self.backup.read_bytes())
        self.backup.unlink()
        return False


def restore(project):
    """Puts back every file a stopped run left switched; returns their paths."""
    done = []
    for root in {Path(project), source_root(project, required=False)} - {None}:
        for b in Path(root).rglob("Cargo.toml" + BACKUP):
            if "target" in b.parts:
                continue
            original = b.with_name("Cargo.toml")
            original.write_bytes(b.read_bytes())
            b.unlink()
            done.append(str(original))
    return done


def source_root(project, required=True):
    """The DAGON source `dagon flash` builds stage0 from: dagon.toml's
    `[dagon] path` (path mode; a release tag's checkout is cargo's, not
    to be edited)."""
    cfg = tomllib.loads((Path(project) / "dagon.toml").read_text(encoding="utf-8"))
    path = cfg.get("dagon", {}).get("path")
    if path is None:
        if required:
            raise SystemExit("dagon.toml has no [dagon] path: stage0-verify needs the project on a DAGON clone")
        return None
    return (Path(project) / path).resolve()


def node_definition(project, node):
    """The node's MCU definition as dagon gen wrote it (its overrides in)."""
    path = Path(project) / "boot" / node / "mcu.toml"
    if not path.is_file():
        raise SystemExit(f"{path}: missing; run `dagon gen` first")
    return tomllib.loads(path.read_text(encoding="utf-8"))


def app_dir(project, node):
    """The node's app crate: dagon.toml `[build.<node>] package`."""
    cfg = tomllib.loads((Path(project) / "dagon.toml").read_text(encoding="utf-8"))
    package = cfg.get("build", {}).get(node, {}).get("package")
    if package is None:
        raise SystemExit(f"dagon.toml has no [build.{node}] package: masked-time builds the node's app")
    return Path(project) / package


def package_file(project, node, m, mcu):
    if m["package"] == "boot":
        return Path(project) / "boot" / node / "Cargo.toml"
    if m["package"] == "app":
        return app_dir(project, node) / "Cargo.toml"
    return source_root(project) / "targets" / "mcu" / mcu / "stage0" / "Cargo.toml"


def elf_folder(project, node, m):
    """Where the measuring build's ELF is: the app crate's target folder,
    the boot crate's (out/boot/target), else the part's folder under
    out/flash/target."""
    if m["package"] == "app":
        return app_dir(project, node) / "target"
    if m["package"] == "boot":
        return Path(project) / "out" / "boot" / "target"
    return Path(project) / "out" / "flash" / "target" / m["part"]


def feature_of(m, mcu):
    return m["feature"].format(bootcore=f"dagon-{mcu}-bootcore", mcu=mcu)


def declares(path, feature):
    """Refuses a boot crate whose [features] lacks `feature`: one `dagon gen`
    wrote before the boot core template declared it."""
    have = tomllib.loads(Path(path).read_text(encoding="utf-8")).get("features", {})
    if feature not in have:
        raise SystemExit(f"{path}: no feature {feature}: run `dagon gen` so the boot crate declares it")


# ---- the built ELF -----------------------------------------------------


def newest_elf(folder):
    """The newest ELF executable in `<folder>/<triple>/release/`."""
    found = [
        p for p in Path(folder).glob("*/release/*")
        if p.is_file() and not p.suffix and p.read_bytes()[:4] == b"\x7fELF"
    ]
    if not found:
        raise SystemExit(f"no built ELF in {folder}/*/release/")
    return max(found, key=lambda p: p.stat().st_mtime)


def elf_symbols(data, names):
    """{name: address} of the `names` in a 32-bit little-endian ELF's
    .symtab; a name it lacks is missing from the result."""
    if data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
        raise ValueError("not a 32-bit little-endian ELF")
    shoff, = struct.unpack_from("<I", data, 0x20)
    shentsize, shnum = struct.unpack_from("<HH", data, 0x2E)
    sections = [struct.unpack_from("<IIIIIIIIII", data, shoff + i * shentsize) for i in range(shnum)]
    want = set(names)
    out = {}
    for s in sections:
        if s[1] != 2:  # SHT_SYMTAB
            continue
        strtab = sections[s[6]]
        for off in range(s[4], s[4] + s[5], s[9]):
            name_at, value = struct.unpack_from("<II", data, off)
            start = strtab[4] + name_at
            name = data[start:data.index(b"\0", start)].decode("utf-8", "replace")
            if name in want:
                out[name] = value
    return out


def stage0_clock(part_folder):
    """(source, Hz) of the clock the built stage0 runs on: the clock.rs its
    build script wrote from the node's definitions."""
    found = sorted(Path(part_folder).glob("*/release/build/*/out/clock.rs"), key=lambda p: p.stat().st_mtime)
    if not found:
        raise SystemExit(f"no clock.rs under {part_folder}: the stage0 build did not run")
    text = found[-1].read_text(encoding="utf-8")
    return parse_clock(text)


def parse_clock(text):
    source = re.search(r'pub const SOURCE: &str = "([^"]*)";', text)
    hz = re.search(r"pub const OUT_HZ: u32 = (\d+);", text)
    if not (source and hz):
        raise ValueError("clock.rs: no SOURCE or OUT_HZ")
    return source.group(1), int(hz.group(1))


# ---- the probe ---------------------------------------------------------


def parse_words(text):
    """The 32-bit words `probe-rs read b32` printed (an address ending in
    ':' is skipped)."""
    words = []
    for tok in text.split():
        if tok.endswith(":"):
            continue
        t = tok[2:] if tok.lower().startswith("0x") else tok
        if re.fullmatch(r"[0-9a-fA-F]{1,8}", t):
            words.append(int(t, 16))
    return words


def read_command(chip, probe, address, count=1):
    """probe-rs reading `count` 32-bit words from `address`."""
    cmd = ["probe-rs", "read", "--chip", chip]
    if probe:
        cmd += ["--probe", probe]
    return cmd + ["b32", hex(address), str(count)]


def probe_read(chip, probe, address, count=1, run=subprocess.run):
    """The words read, and the command that read them. No read under
    reset follows a failure: an ST-LINK connected under reset was seen to
    go on driving the node's reset line afterwards (issue #159), so that
    is left to the person, who can unplug the probe afterwards."""
    cmd = read_command(chip, probe, address, count)
    r = run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(
            f"{' '.join(cmd)} failed: {r.stderr.strip()}\n"
            "the node may keep a plain connection out: read it by hand with "
            "--connect-under-reset, then plug the probe in again"
        )
    words = parse_words(r.stdout)
    if len(words) < count:
        raise SystemExit(f"{' '.join(cmd)}: expected {count} words, got: {r.stdout.strip()}")
    return words[:count], cmd


# Cortex-M debug registers (ARMv7-M / ARMv6-M architecture reference, C1.6):
# DHCSR (halt control: a write needs DBGKEY in the top half) and DEMCR (the
# vector catches VC_CORERESET and VC_HARDERR in bits 0 and 10).
DHCSR = 0xE000EDF0
DEMCR = 0xE000EDFC
DBGKEY = 0xA05F0000


def cortex_m(chip):
    """Whether probe-rs chip `chip` has the Cortex-M debug registers (the
    ESP32-S3's Xtensa cores do not)."""
    return not chip.lower().startswith("esp")


def release_commands(chip, probe):
    """probe-rs commands leaving the core as a reset finds it with no debugger:
    no vector catch (DEMCR 0) and debug off, so not halted (DHCSR DBGKEY
    only). A debug session stopped by force (a `probe-rs attach` killed by
    a timeout) was seen to leave DEMCR 0x01000401 and the core halted at
    every reset since (issue #161): the node then answers nothing until a
    probe lets it go."""
    head = ["probe-rs", "write", "--chip", chip] + (["--probe", probe] if probe else [])
    return [head + ["b32", hex(DEMCR), "0"], head + ["b32", hex(DHCSR), hex(DBGKEY)]]


def release_debug(chip, probe, run=subprocess.run):
    """Runs [`release_commands`]; the record of each (its command and exit
    code, or the error that kept it from running). Never raises: it runs
    after the measurement, whatever became of it."""
    done = []
    for cmd in release_commands(chip, probe):
        try:
            r = run(cmd, capture_output=True, text=True)
            done.append({"command": cmd, "rc": r.returncode})
        except OSError as e:
            done.append({"command": cmd, "error": str(e)})
    return done


# ---- verdicts ----------------------------------------------------------


def stage0_verdict(cycles, count, hz):
    """The stage0-verify record: the longest check in cycles and seconds at
    the built clock; fails when no check ran."""
    ok = count >= 1 and cycles > 0
    return {
        "verify_cycles": cycles,
        "verify_count": count,
        "clock_hz": hz,
        "verify_s": round(cycles / hz, 4) if hz else None,
        "blink_code": -(-cycles // max(hz // 10, 1)) if hz else None,
        "verdict": "PASS" if ok else "FAIL",
        "why": None if ok else "no signature check was timed (no boot core to check?)",
    }


def blink_verdict(blinks, hz):
    """The record from a counted blink code (tenths of a second, rounded up)."""
    ok = 1 <= blinks <= 254
    return {
        "blink_code": blinks,
        "verify_s_at_most": round(blinks / 10, 1),
        "clock_hz": hz,
        "verdict": "PASS" if ok else "FAIL",
        "why": None if ok else "a code of 0 or 255 is no reading (255: 25.5 s or longer)",
    }


def groups_value(text):
    """The number the blink groups give: one count per decimal digit, ten
    for a 0."""
    groups = [int(g) for g in text.split()]
    if not groups or not all(1 <= g <= 10 for g in groups):
        raise ValueError(f"{text!r}: give each group's count, 1 to 10 (10 for a 0)")
    return int("".join(str(g % 10) for g in groups))


def groups_us(text):
    """Microseconds from the blink groups a boot core's measuring build
    blinks on its `[boot] led` light (the display backlight on the Waveshare
    RP2040-Touch-LCD-1.28): one count per decimal digit of the milliseconds,
    ten for a 0. The milliseconds are rounded up, so this is at most 1 ms
    over the value the node keeps."""
    return groups_value(text) * 1000


def listen_verdict(us, window_ms):
    limit_us = (window_ms + LISTEN_MARGIN_MS) * 1000
    ok = 0 < us <= limit_us
    return {
        "listen_us": us,
        "window_ms": window_ms,
        "limit_us": limit_us,
        "verdict": "PASS" if ok else "FAIL",
        "why": None if ok else ("the window never ended (0)" if us == 0 else f"{us} us > {limit_us} us"),
    }


def masked_verdict(us, count):
    """The longest time DAGON's own code masked interrupts: PASS when a
    section was timed and the worst plus its margin
    ([`masked_definition`]) is within what a definition may state; that
    value, to write as `[execution] masked_max_us`, goes in the record."""
    value = masked_definition(us)
    ok = count >= 1 and us > 0 and value <= MASKED_MAX_US_LIMIT
    why = None
    if count == 0 or us == 0:
        why = "no critical section was timed (the app did not start?)"
    elif not ok:
        why = f"{us} us with its margin, {value} us, is over {MASKED_MAX_US_LIMIT} us"
    return {
        "masked_max_us": us,
        "masked_count": count,
        "with_margin_us": value,
        "limit_us": MASKED_MAX_US_LIMIT,
        "definition": f"masked_max_us = {value}" if ok else None,
        "verdict": "PASS" if ok else "FAIL",
        "why": why,
    }


def erase_limits(project, node, d):
    """(the longest `unit_max_ms` of the node's erase regions, whether it
    is marked unverified, the confirmed watchdog period ms): the board's
    `[flash] erase_regions` (boot/<node>/board.toml, as dagon gen wrote
    it) over the MCU definition's `[execution] erase_regions`."""
    board = Path(project) / "boot" / node / "board.toml"
    regions = None
    if board.is_file():
        regions = tomllib.loads(board.read_text(encoding="utf-8")).get("flash", {}).get("erase_regions")
    if regions is None:
        regions = d.get("execution", {}).get("erase_regions", [])
    worst, unverified = None, False
    for r in regions:
        v = r.get("unit_max_ms")
        if isinstance(v, dict):
            v, unverified = v.get("unverified"), unverified or "unverified" in v
        if isinstance(v, int) and (worst is None or v > worst):
            worst = v
    return worst, unverified, d.get("watchdog", {}).get("confirmed_ms")


def flash_part(maker, kind, capacity):
    """The flash chip's JEDEC ID from its three blinked bytes: the ID as
    hex and the capacity it names (2 to the capacity byte, in bytes; none
    for 0, a chip that answered no ID)."""
    if not all(0 <= v <= 0xFF for v in (maker, kind, capacity)):
        raise ValueError(f"a JEDEC ID byte is out of range: {maker} {kind} {capacity}")
    return {
        "flash_jedec": f"{maker:02X}{kind:02X}{capacity:02X}",
        "flash_capacity_bytes": 1 << capacity if 0 < capacity < 32 else None,
    }


def erase_verdict(rec, unit_max_ms, unverified, period_ms):
    """What one erase costs (lifecycle-events 11.3) from the records of an
    `erase-time` build: PASS when an erase was timed, the longest is within
    the definition's worst case for one unit (`unit_max_ms`), and the
    watchdog is left a margin (its confirmed period less the longest gap
    between two feeds, which the node records with the clock its erases
    lost in between added back). The link's
    recovery is recorded, and whether the app's clock kept counting through
    the erase (the F401's timer continuation)."""
    us, count = rec["erase_max_us"], rec["erase_count"]
    lost_us, gap_ms, recover_ms = rec["lost_max_us"], rec["feed_gap_max_ms"], rec["recover_max_ms"]
    erase_ms = -(-us // 1000)
    part, floor_us = CLOCK_LOSS_TOLERANCE
    gap = gap_ms or None
    margin = period_ms - gap if gap is not None and period_ms else None
    why = []
    if count == 0 or us == 0:
        why.append("no erase was timed (no write reached the erase?)")
    if unit_max_ms is None:
        why.append("the definition states no unit_max_ms")
    elif erase_ms > unit_max_ms:
        why.append(f"an erase took {erase_ms} ms, over the definition's {unit_max_ms} ms")
    if gap is None:
        why.append("the watchdog was not fed twice (on trial, or never confirmed?)")
    elif margin is None or margin <= 0:
        why.append(f"the longest feed gap, {gap} ms, leaves no margin in the {period_ms} ms period")
    if recover_ms == 0 and count:
        why.append("no reply followed an erase")
    ok = not why
    return {
        "erase_max_us": us,
        "erase_count": count,
        "unit_max_ms": unit_max_ms,
        "unit_max_unverified": unverified,
        # An unverified worst case the board stayed within can be stated as
        # checked only with the part's datasheet; the record is the evidence.
        "erase_within_definition": unit_max_ms is not None and erase_ms <= unit_max_ms,
        "clock_lost_max_us": lost_us,
        "clock_continues": lost_us <= max(us * part, floor_us),
        "feed_gap_max_ms": gap,
        "watchdog_ms": period_ms,
        "watchdog_margin_ms": margin,
        "recover_max_ms": recover_ms,
        "verdict": "PASS" if ok else "FAIL",
        "why": "; ".join(why) or None,
    }


def decide_verdict(us):
    """The boot decision's time; it has no limit of its own (the boot
    core feeds its watchdog through the check), so only a taken decision
    (more than 0) passes."""
    ok = us > 0
    return {
        "decide_us": us,
        "decide_s": round(us / 1e6, 4),
        "verdict": "PASS" if ok else "FAIL",
        "why": None if ok else "the decision was never taken (0)",
    }


def budgets(results):
    """The execution model's budgets (lifecycle-events 11.3) per MCU from
    the `result.json` records of `masked-time` and `erase-time` runs: the
    worst of each value over the runs, and what the MCU definition takes
    from them. A value no PASS run measured is None."""
    out = {}
    for r in results:
        if r.get("verdict") != "PASS" or r.get("measurement") not in ("masked-time", "erase-time"):
            continue
        b = out.setdefault(r["mcu"], {"nodes": set(), "runs": 0})
        b["nodes"].add(r["node"])
        b["runs"] += 1
        worst = lambda k, v: b.__setitem__(k, v if b.get(k) is None else max(b[k], v))
        if r["measurement"] == "masked-time":
            worst("masked_max_us", r["masked_max_us"])
        else:
            for k in ("erase_max_us", "clock_lost_max_us", "feed_gap_max_ms", "recover_max_ms"):
                worst(k, r[k])
            worst("unit_max_ms", r["unit_max_ms"])
            b["watchdog_ms"] = r["watchdog_ms"]
            b["clock_continues"] = b.get("clock_continues", True) and r["clock_continues"]
    for b in out.values():
        b["nodes"] = sorted(b["nodes"])
        us = b.get("masked_max_us")
        b["masked_line"] = None if us is None else f"masked_max_us = {masked_definition(us)}"
        gap, period = b.get("feed_gap_max_ms"), b.get("watchdog_ms")
        b["watchdog_margin_ms"] = None if gap is None or not period else period - gap
        # The period covers the slowest erase twice (the definition check);
        # the measured gap with the same factor is what the board needs.
        b["watchdog_needs_ms"] = None if gap is None else max(2 * gap, 2 * (b.get("unit_max_ms") or 0))
    return out


def budget_table(out):
    """`budgets` as a Markdown table, one row per MCU."""
    cols = ["mcu", "nodes", "runs", "masked_line", "erase_max_us", "unit_max_ms", "clock_continues",
            "feed_gap_max_ms", "watchdog_ms", "watchdog_margin_ms", "watchdog_needs_ms", "recover_max_ms"]
    rows = ["| " + " | ".join(cols) + " |", "|" + "---|" * len(cols)]
    for mcu, b in sorted(out.items()):
        cell = lambda c: mcu if c == "mcu" else ", ".join(b[c]) if c == "nodes" else str(b.get(c, "-"))
        rows.append("| " + " | ".join(cell(c) for c in cols) + " |")
    return "\n".join(rows)


# The time a boot of a confirmed slot spends checking images, the listen
# window left out. Every boot checks the image it starts by its signature
# (V2). The design's first target, 100 ms, cannot be kept: even the SHA-256
# alone (V1) over an image takes 0.7 s to 1.3 s on the boards (the verify
# step of a write), so V2 stays and each node's measured total is its
# target. `boot-time` gives that total.

def boot_time(results):
    """Per node, from the `result.json` records of `stage0-verify` and
    `decide-time` runs: the longest of each (a blink code gives its upper
    bound) and their sum, the node's boot check time. A node without both
    has no sum. The sum uses the values at full precision (stage0's cycles
    over its clock where the record has them); only the shown values are
    rounded."""
    out = {}
    for r in results:
        if r.get("verdict") != "PASS" or r.get("measurement") not in ("stage0-verify", "decide-time"):
            continue
        b = out.setdefault(r["node"], {"mcu": r["mcu"], "stage0_ms": None, "decide_ms": None})
        if r["measurement"] == "stage0-verify":
            if r.get("verify_cycles") is not None and r.get("clock_hz"):
                s = r["verify_cycles"] / r["clock_hz"]
            else:
                s = r.get("verify_s", r.get("verify_s_at_most"))
            k, ms = "stage0_ms", None if s is None else s * 1000
        else:
            k, ms = "decide_ms", r["decide_us"] / 1000
        if ms is not None:
            b[k] = ms if b[k] is None else max(b[k], ms)
    for b in out.values():
        parts = (b["stage0_ms"], b["decide_ms"])
        b["total_ms"] = None if None in parts else sum(parts)
        for k in ("stage0_ms", "decide_ms", "total_ms"):
            if b[k] is not None:
                b[k] = round(b[k], 2)
    return out


def boot_time_table(out):
    """`boot-time` as a Markdown table, one row per node."""
    cols = ["node", "mcu", "stage0_ms", "decide_ms", "total_ms"]
    rows = ["| " + " | ".join(cols) + " |", "|" + "---|" * len(cols)]
    for node, b in sorted(out.items()):
        rows.append("| " + " | ".join(node if c == "node" else str(b[c] if b[c] is not None else "-") for c in cols) + " |")
    return "\n".join(rows)


# ---- runs --------------------------------------------------------------


def flash_command(a, writer):
    """dagon flash of the node through its own writer: `--probe` goes to a
    probe-rs writer only (a UF2 writer takes `--drive`; the probe then only
    reads)."""
    cmd = [a.dagon, "flash", a.node, "--key", a.key]
    if writer.get("kind") == "probe-rs" and a.probe:
        cmd += ["--probe", a.probe]
    if writer.get("kind") != "probe-rs" and getattr(a, "drive", None):
        cmd += ["--drive", a.drive]
    if writer.get("kind") == "espflash" and getattr(a, "port", None):
        cmd += ["--port", a.port]
    return cmd


def run_flash(cmd, project):
    """Runs dagon flash; its plan and question go to the terminal."""
    rc = subprocess.run(cmd, cwd=project).returncode
    if rc != 0:
        raise SystemExit(f"dagon flash exited {rc}")


def read_chip(a, writer):
    """The chip probe-rs reads: `--chip`, else the probe-rs writer's; None
    when the value is read as a blink code."""
    if getattr(a, "chip", None):
        return a.chip
    if writer.get("kind") == "probe-rs":
        return writer["chip"]
    if a.probe:
        raise SystemExit("--probe on a node whose writer is not probe-rs needs --chip (probe-rs chip name, e.g. RP2040)")
    return None


def measure(a, name, flash=run_flash, read=probe_read, wait=time.sleep, ask=input,
            release=release_debug):
    m = MEASUREMENTS[name]
    d = node_definition(a.project, a.node)
    mcu = d["id"]
    writer = d.get("writer", {})
    chip = read_chip(a, writer)
    out = Path(a.out or Path.home() / "dagon-measure") / dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    out.mkdir(parents=True)
    steps = []

    def log(rec):
        rec = {"time": dt.datetime.now().isoformat(timespec="seconds"), **rec}
        steps.append(rec)
        print(json.dumps(rec, ensure_ascii=False))

    def write():
        cmd = flash_command(a, writer)
        log({"command": cmd})
        flash(cmd, a.project)

    part = elf_folder(a.project, a.node, m)
    result = {"measurement": name, "node": a.node, "mcu": mcu}
    wrote = False
    try:
        package = package_file(a.project, a.node, m, mcu)
        if m["package"] == "boot":
            declares(package, feature_of(m, mcu))
        with Switched(package, feature_of(m, mcu)):
            wrote = True
            write()
        elf = newest_elf(part)
        syms = elf_symbols(elf.read_bytes(), m["symbols"])
        missing = [s for s in m["symbols"] if s not in syms]
        if missing:
            raise SystemExit(f"{elf}: no symbol {', '.join(missing)}: not the measuring build")
        log({"elf": str(elf), "symbols": {k: hex(v) for k, v in syms.items()}})
        print(f"waiting {m['wait_s']} s for the node to finish ...")
        wait(m["wait_s"])
        if name == "stage0-verify":
            source, hz = stage0_clock(part)
            result["clock_source"] = source
            if chip:
                (cycles,), cmd = read(chip, a.probe, syms["DAGON_VERIFY_CYCLES"])
                (count,), _ = read(chip, a.probe, syms["DAGON_VERIFY_COUNT"])
                log({"command": cmd, "cycles": cycles, "count": count})
                result.update(stage0_verdict(cycles, count, hz))
            else:
                print("Count the fast blinks between two dark pauses on the board's diagnostic output.")
                blinks = int(ask("blinks: ").strip())
                result.update(blink_verdict(blinks, hz))
        elif name == "masked-time":
            print("Talk to the node for a while without writing it (e.g. `dagon status --port <COMn>` "
                  "a few times, and let its app run).")
            if chip:
                ask("then press Enter: ")
                (us,), cmd = read(chip, a.probe, syms["DAGON_MASKED_MAX_US"])
                (count,), _ = read(chip, a.probe, syms["DAGON_MASKED_COUNT"])
                log({"command": cmd, "masked_max_us": us, "count": count})
            else:
                print(f"{MASKED_READOUT_AFTER_S} s after the app starts, the board's diagnostic light "
                      "(the display backlight on the Waveshare RP2040-Touch-LCD-1.28) blinks the "
                      "microseconds: count the blinks of each group between two long dark pauses "
                      "(ten blinks for a 0) and give the counts in order, e.g. 3 8.")
                us = groups_value(ask("groups: "))
                # The blinks show a value only once a section was timed.
                count = 1 if us > 0 else 0
                log({"groups_us": us})
            result.update(masked_verdict(us, count))
        elif name == "erase-time":
            print("Wait until the node runs confirmed (`dagon status`), then, in another terminal, "
                  "start writing an image to it (e.g. `dagon deploy`) and stop that write with Ctrl-C "
                  "once it shows the node's transfer: the erase is done by then, and a write that "
                  "finishes restarts the node and loses the records.")
            keys = ["erase_max_us", "erase_count", "lost_max_us", "feed_gap_max_ms", "recover_max_ms"]
            if chip:
                ask("then press Enter: ")
                rec = {}
                for k, sym in zip(keys, m["symbols"]):
                    (rec[k],), cmd = read(chip, a.probe, syms[sym])
                log({"command": cmd, **rec})
            else:
                print(f"{ERASE_QUIET_S} s after the last erase, the board's diagnostic light (the display "
                      "backlight on the Waveshare RP2040-Touch-LCD-1.28) blinks seven values, each after a "
                      "dark pause (6 s before the first): the longest erase ms, the clock lost ms, the "
                      "longest feed gap ms, the recovery ms, then the flash chip's JEDEC ID as three "
                      "bytes (maker, type, capacity). Count the blinks of each digit group "
                      "(ten blinks for a 0).")
                vals = [groups_value(ask(f"{what} groups: ")) for what in
                        ("erase", "clock lost", "feed gap", "recovery",
                         "flash maker", "flash type", "flash capacity")]
                rec = dict(zip(keys, [vals[0] * 1000, 1 if vals[0] else 0, vals[1] * 1000, vals[2], vals[3]]))
                result.update(flash_part(*vals[4:]))
                log({"groups": vals})
            unit_max, unverified, period = erase_limits(a.project, a.node, d)
            result.update(erase_verdict(rec, unit_max, unverified, period))
        else:
            (symbol,) = m["symbols"]
            if chip:
                (us,), cmd = read(chip, a.probe, syms[symbol])
                log({"command": cmd, "us": us})
            else:
                print("Count the blinks of each group on the board's boot light ([boot] led; the display "
                      "backlight on the Waveshare RP2040-Touch-LCD-1.28), between two dark pauses "
                      "(ten blinks for a 0), and give the counts in order, e.g. 5 2.")
                us = groups_us(ask("groups: "))
                log({"groups_us": us})
            if name == "listen-time":
                window = d.get("boot_receive", {}).get("listen_window_ms", 50)
                result.update(listen_verdict(us, window))
            else:
                result.update(decide_verdict(us))
    except (Exception, KeyboardInterrupt, SystemExit) as e:
        # Recorded, and the exit code waits for the write back below.
        result["verdict"] = "FAIL"
        result["error"] = str(e) or type(e).__name__
    finally:
        # The probe leaves no vector catch or halt behind (issue #161).
        if chip and cortex_m(chip):
            for rec in release(chip, a.probe):
                log(rec)
        # Only a node the measuring build was written to (or may have been,
        # when the write stopped) gets its normal build back.
        result["restored"] = not wrote
        if wrote:
            print("writing the node's normal build back ...")
            try:
                write()
                result["restored"] = True
            except (Exception, SystemExit) as e:
                result["restore_error"] = str(e) or type(e).__name__
        (out / "steps.json").write_text(json.dumps(steps, indent=2, ensure_ascii=False), encoding="utf-8")
        (out / "result.json").write_text(json.dumps(result, indent=2, ensure_ascii=False), encoding="utf-8")
        print(json.dumps(result, indent=2, ensure_ascii=False))
        print(f"recorded in {out}")
    if not result.get("restored"):
        return 2
    return 0 if result.get("verdict") == "PASS" else 1


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    for name in MEASUREMENTS:
        s = sub.add_parser(name)
        s.add_argument("--project", required=True)
        s.add_argument("--dagon", required=True)
        s.add_argument("--node", required=True)
        s.add_argument("--key", required=True, help="secret key file (path only, passed to dagon)")
        s.add_argument("--probe", help="probe-rs probe selector (reads the value; writes through it only on a probe-rs writer)")
        s.add_argument("--chip", help="probe-rs chip to read (default: the probe-rs writer's)")
        s.add_argument("--drive", help="UF2 drive the node is written through (a UF2 writer)")
        s.add_argument("--port", help="serial port the node is written through (an espflash writer)")
        s.add_argument("--out", help="record folder (default ~/dagon-measure)")
    for name in ("budgets", "boot-time"):
        g = sub.add_parser(name)
        g.add_argument("records", nargs="+", help="record folders (each holding result.json, or a folder of them)")
    r = sub.add_parser("restore")
    r.add_argument("--project", required=True)
    rel = sub.add_parser("release", help="clear a Cortex-M core's vector catch and halt a debug session left")
    rel.add_argument("--chip", required=True, help="probe-rs chip, e.g. STM32F401RETx")
    rel.add_argument("--probe", help="probe-rs probe selector")
    sub.add_parser("selftest")
    a = p.parse_args(argv)
    if a.cmd == "release":
        if not cortex_m(a.chip):
            raise SystemExit(f"{a.chip}: no Cortex-M debug registers to clear")
        done = release_debug(a.chip, a.probe)
        for rec in done:
            print(json.dumps(rec))
        return 0 if all(r.get("rc") == 0 for r in done) else 1
    if a.cmd == "restore":
        for f in restore(a.project):
            print(f"put back {f}")
        return 0
    if a.cmd in ("budgets", "boot-time"):
        results = [json.loads(f.read_text(encoding="utf-8"))
                   for d in a.records for f in sorted(Path(d).rglob("result.json"))]
        if a.cmd == "budgets":
            print(budget_table(budgets(results)))
        else:
            print(boot_time_table(boot_time(results)))
        return 0
    if a.cmd == "selftest":
        import unittest

        suite = unittest.defaultTestLoader.discover(str(HERE), pattern="test_measure.py")
        return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1
    return measure(a, a.cmd)


if __name__ == "__main__":
    sys.exit(main())
