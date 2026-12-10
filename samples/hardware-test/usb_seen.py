#!/usr/bin/env python3
"""Whether a USB device comes back after each restart, without replugging.

Watches the serial ports of one USB identity (VID:PID) while restarts are
made, by hand or by a command run each round, and records for each restart
how long the device was gone and whether it came back within the limit, or
that it stayed present (the PC never lost it: no re-enumeration to come
back from, which passes when the restart command succeeded).
Made for the ESP32-S3's USB Serial/JTAG (303a:1001) behind a USB hub, the
check the RP2040 hub's `hub-x10` makes for the RP2040 (README, "USB
re-attach").

    python usb_seen.py --vid 303a --pid 1001 --rounds 10 \\
        --restart "dagon rollback --node watch --config <dir>/dagon.toml" --out <log dir>

Without `--restart` each round waits for the device to leave (a restart by
hand). Needs pyserial (`pip install pyserial`).
"""

import argparse
import datetime as dt
import json
import shlex
import subprocess
import sys
import time
from pathlib import Path

# How long a restarted device may stay away before the round fails: a
# restart, the boot to the app and the host's enumeration take a few
# seconds; 30 s leaves room for a hub that enumerates slowly.
BACK_WITHIN_S = 30.0
# How long a round waits for the device to leave after the restart command.
LEAVE_WITHIN_S = 20.0
# How long a round waits, after the device is back, for the restart command
# to exit: `dagon rollback --node watch` still reads HELLO and confirms the app once
# the port is back, and the next round must not start while it holds the port.
COMMAND_WITHIN_S = 120.0
# The poll period of the port list.
POLL_S = 0.1


def ports_of(listing, vid, pid):
    """The port names in `listing` (pyserial ListPortInfo-like objects)
    with USB identity vid:pid."""
    return sorted(p.device for p in listing if p.vid == vid and p.pid == pid)


def round_result(events, back_within_s=BACK_WITHIN_S):
    """One round's verdict from its port events, a list of (time s,
    present) in order from the restart: the device left (first absent) and
    came back (first present after that) within `back_within_s`, or it
    stayed present throughout. A stayed round passes only with a restart
    command that succeeded (`with_command`): by hand nothing shows the
    restart happened."""
    gone = next((t for t, present in events if not present), None)
    if gone is None:
        return {"left": False, "back": False, "stayed": True, "gone_s": None, "pass": False}
    back = next((t for t, present in events if present and t > gone), None)
    if back is None:
        return {"left": True, "back": False, "stayed": False, "gone_s": None, "pass": False}
    gone_s = round(back - gone, 3)
    return {"left": True, "back": True, "stayed": False, "gone_s": gone_s,
            "pass": gone_s <= back_within_s}


def with_command(result, code):
    """A round's verdict with its restart command's exit `code` (None
    without a command; "timeout" when it did not exit in time): the round
    passes only if the command succeeded and the device came back or stayed
    present."""
    if code is None:
        return dict(result, command=None)
    seen = result["pass"] or result["stayed"]
    return dict(result, command=code, **{"pass": seen and code == 0})


def finish(child, within_s=COMMAND_WITHIN_S):
    """Waits for the restart command `child` (a Popen) to exit; its exit
    code, or "timeout" after stopping a command still running."""
    if child is None:
        return None
    try:
        return child.wait(timeout=within_s)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait()
        return "timeout"


def summary(rounds):
    """The run's line: rounds passed, of them how many came back and how
    many stayed present, the longest absence among them."""
    passed = [r for r in rounds if r["pass"]]
    stayed = sum(1 for r in passed if r["stayed"])
    longest = max((r["gone_s"] for r in passed if r["gone_s"] is not None), default=None)
    text = (f"{len(passed)} of {len(rounds)} restarts passed "
            f"({len(passed) - stayed} came back, {stayed} stayed present)")
    if longest is not None:
        text += f", longest absence {longest} s"
    return text


def round_line(n, r):
    """One round's line on the terminal."""
    seen = "stayed present" if r["stayed"] else f"{r['gone_s']} s away"
    line = f"restart {n}: {'PASS' if r['pass'] else 'FAIL'} {seen}"
    if r["command"] not in (None, 0):
        line += f", command ended with {r['command']}"
    elif r["stayed"] and r["command"] is None:
        line += " (by hand: no sign of the restart)"
    return line


def watch(present, until, now=time.monotonic, sleep=time.sleep):
    """Polls `present()` from now until `until(events)` holds; returns the
    changes as (time s from the start, present)."""
    start = now()
    last = present()
    events = [(0.0, last)]
    while not until(events, now() - start):
        sleep(POLL_S)
        p = present()
        if p != last:
            events.append((round(now() - start, 3), p))
            last = p
    return events


def done(events, elapsed, leave_within_s=LEAVE_WITHIN_S, back_within_s=BACK_WITHIN_S):
    """A round ends once the device is back after leaving, or on its
    limits: it did not leave in time, or did not come back in time."""
    r = round_result(events, back_within_s)
    if r["back"]:
        return True
    if not r["left"]:
        return elapsed > leave_within_s
    gone = next(t for t, p in events if not p)
    return elapsed - gone > back_within_s


def main(argv=None):
    a = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    a.add_argument("--vid", required=True, type=lambda s: int(s, 16))
    a.add_argument("--pid", required=True, type=lambda s: int(s, 16))
    a.add_argument("--rounds", type=int, default=10)
    a.add_argument("--restart", help="command run at the start of each round")
    a.add_argument("--out", type=Path, default=Path("usb-seen"))
    args = a.parse_args(argv)
    from serial.tools import list_ports

    def present():
        return bool(ports_of(list_ports.comports(), args.vid, args.pid))

    if not present():
        sys.exit(f"no port of {args.vid:04x}:{args.pid:04x}: plug the device in first")
    rounds = []
    for n in range(1, args.rounds + 1):
        child = None
        if args.restart:
            child = subprocess.Popen(shlex.split(args.restart))
        else:
            print(f"restart {n}: restart the device now")
        events = watch(present, done)
        # The port coming back does not end the command: wait for it before
        # the next round, so that two commands never share the hub's port.
        r = {"round": n, **with_command(round_result(events), finish(child)), "events": events}
        rounds.append(r)
        print(round_line(n, r))
        if (r["left"] and not r["back"]) or r["command"] not in (None, 0):
            print("the device did not come back: note what the OS shows for the port, then replug")
            break
    args.out.mkdir(parents=True, exist_ok=True)
    stamp = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    record = {"vid": f"{args.vid:04x}", "pid": f"{args.pid:04x}", "rounds": rounds,
              "summary": summary(rounds)}
    (args.out / f"usb-seen-{stamp}.json").write_text(json.dumps(record, indent=2))
    print(record["summary"])
    return 0 if all(r["pass"] for r in rounds) and len(rounds) == args.rounds else 1


if __name__ == "__main__":
    sys.exit(main())
