"""measure.py without hardware: the Cargo.toml switch, the ELF symbol
reader, the probe and clock parsers and the verdicts; and that the names it
relies on (features, symbols, the build folders, clock.rs) are still the
firmware's and the CLI's, so a rename there fails here and not on the
owner's bench."""

import re
import struct
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))

import measure  # noqa: E402


def elf32(symbols):
    """A minimal 32-bit little-endian ELF: a null section, .symtab, .strtab."""
    strtab = b"\0"
    syms = [b"\0" * 16]
    for name, value in symbols.items():
        syms.append(struct.pack("<IIIBBH", len(strtab), value, 4, 0x11, 0, 1))
        strtab += name.encode() + b"\0"
    symtab = b"".join(syms)
    ehsize, shentsize = 52, 40
    sym_at = ehsize
    str_at = sym_at + len(symtab)
    shoff = str_at + len(strtab)
    sections = [
        b"\0" * shentsize,
        struct.pack("<IIIIIIIIII", 0, 2, 0, 0, sym_at, len(symtab), 2, 1, 4, 16),
        struct.pack("<IIIIIIIIII", 0, 3, 0, 0, str_at, len(strtab), 0, 0, 1, 0),
    ]
    head = b"\x7fELF" + bytes([1, 1, 1]) + b"\0" * 9
    head += struct.pack("<HHIIIIIHHHHHH", 2, 40, 1, 0, 0, shoff, 0, ehsize, 0, 0, shentsize, 3, 0)
    return head + symtab + strtab + b"".join(sections)


class Switch(unittest.TestCase):
    def test_default_made_when_features_lack_it(self):
        text = '[package]\nname = "x"\n\n[features]\nslot-b = []\n\n[dependencies]\n'
        out = measure.with_default_feature(text, "verify-time")
        self.assertIn('[features]\ndefault = ["verify-time"]\nslot-b = []\n', out)
        self.assertEqual(tomllib.loads(out)["features"]["default"], ["verify-time"])

    def test_added_to_an_existing_default_once(self):
        text = '[features]\ndefault = ["a"]\n'
        out = measure.with_default_feature(text, "b/listen-time")
        self.assertEqual(tomllib.loads(out)["features"]["default"], ["a", "b/listen-time"])
        self.assertEqual(measure.with_default_feature(out, "b/listen-time"), out)

    def test_features_table_made_when_missing(self):
        out = measure.with_default_feature('[package]\nname = "x"', "f")
        self.assertEqual(tomllib.loads(out)["features"]["default"], ["f"])

    def test_original_bytes_back_after_an_error(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "Cargo.toml"
            original = b'[features]\r\nslot-b = []\r\n'
            f.write_bytes(original)
            with self.assertRaises(RuntimeError):
                with measure.Switched(f, "verify-time"):
                    self.assertIn(b"verify-time", f.read_bytes())
                    raise RuntimeError
            self.assertEqual(f.read_bytes(), original)
            self.assertFalse((Path(d) / ("Cargo.toml" + measure.BACKUP)).exists())

    def test_restore_puts_back_what_a_stopped_run_left(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d)
            (p / "dagon.toml").write_text("[dagon]\nversion = '1'\n")
            boot = p / "boot" / "seg"
            boot.mkdir(parents=True)
            (boot / "Cargo.toml").write_text("switched")
            (boot / ("Cargo.toml" + measure.BACKUP)).write_text("original")
            self.assertEqual(measure.restore(p), [str(boot / "Cargo.toml")])
            self.assertEqual((boot / "Cargo.toml").read_text(), "original")


class ProbeRead(unittest.TestCase):
    """One plain read; a refused one names the manual way, with no read
    under reset of its own."""

    @staticmethod
    def runner(ok):
        calls = []

        def run(cmd, **_):
            calls.append(cmd)
            return type("R", (), {"returncode": 0 if ok else 1, "stdout": "20000000: 0000c50f" if ok else "",
                                  "stderr": "" if ok else "SwdDpWait"})()
        return run, calls

    def test_a_plain_read_gives_the_words(self):
        run, calls = self.runner(True)
        words, cmd = measure.probe_read("STM32F401RETx", "0483:374b", 0x2000_0000, run=run)
        self.assertEqual((words, len(calls)), ([0xC50F], 1))
        self.assertEqual(cmd, ["probe-rs", "read", "--chip", "STM32F401RETx", "--probe", "0483:374b",
                               "b32", "0x20000000", "1"])

    def test_a_refused_read_is_not_tried_under_reset(self):
        run, calls = self.runner(False)
        with self.assertRaises(SystemExit) as e:
            measure.probe_read("STM32F401RETx", None, 0x2000_0000, run=run)
        self.assertEqual(len(calls), 1)
        self.assertIn("SwdDpWait", str(e.exception))
        self.assertIn("--connect-under-reset", str(e.exception))
        self.assertNotIn("--connect-under-reset", calls[0])


class Readers(unittest.TestCase):
    def test_symbols_by_name(self):
        data = elf32({"DAGON_VERIFY_CYCLES": 0x2000_0010, "other": 4, "DAGON_VERIFY_COUNT": 0x2000_0014})
        self.assertEqual(
            measure.elf_symbols(data, ["DAGON_VERIFY_CYCLES", "DAGON_VERIFY_COUNT", "absent"]),
            {"DAGON_VERIFY_CYCLES": 0x2000_0010, "DAGON_VERIFY_COUNT": 0x2000_0014},
        )

    def test_not_an_elf(self):
        with self.assertRaises(ValueError):
            measure.elf_symbols(b"MZ\0\0", ["x"])

    def test_probe_words(self):
        self.assertEqual(measure.parse_words("0x20000010: 0x02faf080 0x00000001\n"), [0x02FAF080, 1])
        self.assertEqual(measure.parse_words("02faf080 00000001"), [0x02FAF080, 1])

    def test_clock_as_the_build_writes_it(self):
        src = (REPO / "targets/mcu/build/src/lib.rs").read_text(encoding="utf-8")
        for line in ["pub const SOURCE: &str = {source:?};", "pub const OUT_HZ: u32 = {out_hz};"]:
            self.assertIn(line, src)
        text = 'pub const SOURCE: &str = "crystal";\npub const OUT_HZ: u32 = 125000000;\n'
        self.assertEqual(measure.parse_clock(text), ("crystal", 125_000_000))


class Verdicts(unittest.TestCase):
    def test_stage0(self):
        r = measure.stage0_verdict(48_750_000, 1, 125_000_000)
        self.assertEqual((r["verdict"], r["verify_s"]), ("PASS", 0.39))
        self.assertEqual(measure.stage0_verdict(0, 0, 125_000_000)["verdict"], "FAIL")

    def test_flash_part(self):
        # W25Q128JV: Winbond, SPI type 0x40, 2^24 bytes.
        self.assertEqual(measure.flash_part(0x00EF4018),
                         {"flash_jedec": "EF4018", "flash_capacity_bytes": 16 * 1024 * 1024})
        self.assertIsNone(measure.flash_part(0)["flash_capacity_bytes"])
        with self.assertRaises(ValueError):
            measure.flash_part(0x1_000000)

    def test_decide(self):
        self.assertEqual(measure.decide_verdict(412_000)["decide_s"], 0.412)
        self.assertEqual(measure.decide_verdict(0)["verdict"], "FAIL")

    def test_measured_line(self):
        # As dagon status prints it (dagon-cli device::measured_line).
        text = ("hub: versions: stage0 1.0.0; boot core A:Confirmed 1.0.0 (running), B:Empty; app ...\n"
                "hub: measured: boot listen value=52000 count=1\n"
                "seg: measured: erase max_us=412345 count=3 lost_max_us=0 feed_gap_max_ms=450 "
                "recover_max_ms=12 flash_jedec=0x00ef4018; masked max_us=12 count=3456; "
                "boot decide value=61000 count=1\n")
        seg = measure.parse_measured(text, "seg")
        self.assertEqual(seg["erase"], {"kind": None, "max_us": 412_345, "count": 3, "lost_max_us": 0,
                                        "feed_gap_max_ms": 450, "recover_max_ms": 12,
                                        "flash_jedec": 0x00EF4018})
        self.assertEqual(seg["masked"], {"kind": None, "max_us": 12, "count": 3_456})
        self.assertEqual(seg["boot"], {"kind": "decide", "value": 61_000, "count": 1})
        self.assertEqual(measure.parse_measured(text, "hub")["boot"]["kind"], "listen")
        self.assertEqual(measure.parse_measured(text, "watch"), {})

    def test_erase(self):
        rec = dict(erase_max_us=399_001, erase_count=1024, lost_max_us=0, feed_gap_max_ms=420, recover_max_ms=3)
        r = measure.erase_verdict(rec, 400, True, 4000)
        self.assertEqual((r["verdict"], r["watchdog_margin_ms"], r["clock_continues"]), ("PASS", 3580, True))
        self.assertEqual(measure.erase_verdict({**rec, "erase_max_us": 400_001}, 400, False, 4000)["verdict"], "FAIL")
        self.assertIn("no margin", measure.erase_verdict({**rec, "feed_gap_max_ms": 4000}, 400, False, 4000)["why"])
        self.assertIn("not fed twice", measure.erase_verdict({**rec, "feed_gap_max_ms": 0}, 400, False, 4000)["why"])
        self.assertIn("no erase", measure.erase_verdict({**rec, "erase_count": 0, "erase_max_us": 0}, 400, False, 4000)["why"])
        self.assertIn("no reply", measure.erase_verdict({**rec, "recover_max_ms": 0}, 400, False, 4000)["why"])
        self.assertIn("unit_max_ms", measure.erase_verdict(rec, None, False, 4000)["why"])
        # The F401's stall: the timer lost 1.2 s of a 2 s erase; the node's
        # feed gap already holds it (0.42 s seen, 1.2 s lost).
        r = measure.erase_verdict({**rec, "erase_max_us": 2_000_000, "lost_max_us": 1_200_000,
                                   "feed_gap_max_ms": 1620}, 2400, False, 8000)
        self.assertEqual((r["clock_continues"], r["feed_gap_max_ms"], r["watchdog_margin_ms"], r["verdict"]),
                         (False, 1620, 6380, "PASS"))
        # Within the calibration's error.
        self.assertTrue(measure.erase_verdict({**rec, "lost_max_us": 3_990}, 400, False, 4000)["clock_continues"])

    def test_budgets_take_the_worst_of_the_passing_runs(self):
        e = dict(measurement="erase-time", mcu="rp2040", verdict="PASS", erase_max_us=45_000,
                 clock_lost_max_us=0, feed_gap_max_ms=60, recover_max_ms=4, unit_max_ms=400,
                 watchdog_ms=8000, clock_continues=True)
        runs = [dict(e, node="hub"), dict(e, node="hub2", erase_max_us=51_000, feed_gap_max_ms=70),
                dict(e, node="hub", feed_gap_max_ms=9_999, verdict="FAIL"),
                dict(measurement="masked-time", mcu="rp2040", node="hub", verdict="PASS", masked_max_us=38)]
        b = measure.budgets(runs)["rp2040"]
        self.assertEqual((b["nodes"], b["runs"], b["erase_max_us"], b["feed_gap_max_ms"]),
                         (["hub", "hub2"], 3, 51_000, 70))
        self.assertEqual((b["masked_line"], b["watchdog_margin_ms"], b["watchdog_needs_ms"]),
                         ("masked_max_us = 76", 7930, 800))
        self.assertIn("| rp2040 | hub, hub2 | 3 | masked_max_us = 76 |", measure.budget_table({"rp2040": b}))

    def test_boot_time_sums_the_checks_of_a_node(self):
        runs = [dict(measurement="stage0-verify", node="seg", mcu="stm32f401re", verdict="PASS", verify_s=0.031),
                dict(measurement="decide-time", node="seg", mcu="stm32f401re", verdict="PASS", decide_us=52_400),
                dict(measurement="decide-time", node="seg", mcu="stm32f401re", verdict="PASS", decide_us=55_000),
                dict(measurement="stage0-verify", node="hub", mcu="rp2040", verdict="PASS", verify_s_at_most=0.3),
                dict(measurement="decide-time", node="hub", mcu="rp2040", verdict="PASS", decide_us=80_000),
                dict(measurement="decide-time", node="watch", mcu="esp32s3", verdict="PASS", decide_us=9_000),
                dict(measurement="decide-time", node="watch", mcu="esp32s3", verdict="FAIL", decide_us=0)]
        b = measure.boot_time(runs)
        self.assertEqual(b["seg"]["total_ms"], 86.0)
        self.assertEqual(b["hub"]["total_ms"], 380.0)
        self.assertEqual(b["watch"]["total_ms"], None)
        self.assertIn("| seg | stm32f401re | 31.0 | 55.0 | 86.0 |", measure.boot_time_table(b))
        self.assertIn("| watch | esp32s3 | - | 9.0 | - |", measure.boot_time_table(b))

    def test_boot_time_sums_unrounded_values(self):
        runs = [dict(measurement="stage0-verify", node="n", mcu="rp2040", verdict="PASS",
                     verify_cycles=3_101_000, clock_hz=100_000_000, verify_s=0.031),
                dict(measurement="decide-time", node="n", mcu="rp2040", verdict="PASS", decide_us=69_010)]
        self.assertEqual(measure.boot_time(runs)["n"]["total_ms"], 100.02)

    def test_masked(self):
        r = measure.masked_verdict(38, 12_000)
        self.assertEqual((r["verdict"], r["definition"]), ("PASS", "masked_max_us = 76"))
        # At least the minimum margin over a short worst value.
        self.assertEqual(measure.masked_verdict(3, 1)["definition"], "masked_max_us = 13")
        self.assertEqual(measure.masked_verdict(500, 1)["verdict"], "PASS")
        self.assertEqual(measure.masked_verdict(501, 1)["verdict"], "FAIL")
        self.assertEqual(measure.masked_verdict(0, 0)["verdict"], "FAIL")

    def test_listen(self):
        self.assertEqual(measure.listen_verdict(60_000, 50)["verdict"], "PASS")
        self.assertEqual(measure.listen_verdict(60_001, 50)["verdict"], "FAIL")
        self.assertEqual(measure.listen_verdict(0, 50)["verdict"], "FAIL")


class StillTheFirmwares(unittest.TestCase):
    """The names measure.py relies on, read from this repository."""

    def mcus_with(self, part):
        for d in sorted((REPO / "targets/mcu").glob("*/dagon-mcu.toml")):
            defn = tomllib.loads(d.read_text(encoding="utf-8"))
            if any(p["name"] == part for p in defn.get("part", [])):
                yield defn["id"], d.parent

    def test_part_folders_are_where_dagon_flash_builds(self):
        flash = (REPO / "crates/dagon-cli/src/flash.rs").read_text(encoding="utf-8")
        self.assertIn('cfg.base.join("out/flash/target").join(&part.name)', flash)
        # The app builds in its own crate's target folder, not a part's.
        mcus = {m["part"] for m in measure.MEASUREMENTS.values() if m["package"] != "app"}
        for part in mcus:
            self.assertTrue(list(self.mcus_with(part)), part)

    def test_every_stage0_has_the_measuring_build(self):
        m = measure.MEASUREMENTS["stage0-verify"]
        stage0s = list(self.mcus_with("stage0"))
        self.assertTrue(stage0s)
        for mcu, folder in stage0s:
            cargo = tomllib.loads((folder / "stage0/Cargo.toml").read_text(encoding="utf-8"))
            self.assertIn(m["feature"], cargo["features"], mcu)

    def test_every_boot_core_has_the_measuring_builds(self):
        cores = list(self.mcus_with("bootcore"))
        self.assertTrue(cores)
        for name in ["listen-time", "decide-time"]:
            m = measure.MEASUREMENTS[name]
            for mcu, folder in cores:
                # The boot crate's own feature (its stamp keeps a default
                # line of its own features) reaches the boot core library's.
                own = measure.feature_of(m, mcu)
                self.assertNotIn("/", own)
                tpl = (folder / "bootcore/template/Cargo.toml.tpl").read_text(encoding="utf-8")
                self.assertIn(f'\n{own} = ["dagon-{mcu}-bootcore/{own}"]\n', tpl, mcu)
                cargo = tomllib.loads((folder / "bootcore/Cargo.toml").read_text(encoding="utf-8"))
                self.assertEqual(cargo["package"]["name"], f"dagon-{mcu}-bootcore")
                self.assertIn(own, cargo["features"], mcu)
                # Kept compiling by the firmware lint.
                self.assertIn(own, cargo["package"]["metadata"]["dagon"]["lint"]["features"], mcu)

    def test_the_boot_core_builds_where_measure_looks(self):
        flash = (REPO / "crates/dagon-cli/src/flash.rs").read_text(encoding="utf-8")
        self.assertIn('cfg.base.join("out/boot/target")', flash)
        self.assertEqual(measure.elf_folder("p", "n", measure.MEASUREMENTS["listen-time"]),
                         Path("p/out/boot/target"))

    def test_the_stamp_keeps_a_default_of_own_features(self):
        src = (REPO / "crates/dagon-topology/src/defs/boot_folder.rs").read_text(encoding="utf-8")
        self.assertIn("without_own_default(&without_own_version(&manifest", src)

    def test_the_app_packages_have_the_measuring_builds(self):
        for name in ("masked-time", "erase-time"):
            m = measure.MEASUREMENTS[name]
            with_it = []
            for d in sorted((REPO / "targets/mcu").glob("*/Cargo.toml")):
                cargo = tomllib.loads(d.read_text(encoding="utf-8"))
                mcu = cargo["package"].get("metadata", {}).get("dagon", {}).get("mcu")
                if mcu is None or name not in cargo.get("features", {}):
                    continue
                with_it.append(mcu)
                lib, feature = measure.feature_of(m, mcu).split("/")
                self.assertEqual(cargo["package"]["name"], lib)
                # Kept compiling by the firmware lint.
                self.assertIn(feature, cargo["package"]["metadata"]["dagon"]["lint"]["features"], mcu)
            self.assertEqual(with_it, ["esp32s3", "rp2040", "stm32f401re"], name)

    def test_symbols_are_kept_by_name(self):
        sources = "".join(
            p.read_text(encoding="utf-8") for p in (REPO / "targets/mcu").rglob("*.rs") if "target" not in p.parts
        )
        for m in measure.MEASUREMENTS.values():
            for s in m["symbols"]:
                self.assertRegex(sources, rf"#\[no_mangle\]\s*(pub )?static {s}:", s)

    def test_boot_crate_template_has_a_features_table(self):
        for mcu, folder in self.mcus_with("bootcore"):
            tpl = (folder / "bootcore/template/Cargo.toml.tpl").read_text(encoding="utf-8")
            self.assertTrue(re.search(r"(?m)^\[features\]$", tpl))


class Runs(unittest.TestCase):
    """measure() with dagon flash, the probe, the wait and the question faked."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def project(self, writer, mcu="stm32f401re"):
        src = self.root / "src"
        (src / "targets/mcu" / mcu / "stage0").mkdir(parents=True)
        self.cargo = src / "targets/mcu" / mcu / "stage0/Cargo.toml"
        self.cargo.write_text('[package]\nname = "s"\n\n[features]\nverify-time = []\n')
        proj = self.root / "proj"
        (proj / "boot/n").mkdir(parents=True)
        (proj / "dagon.toml").write_text('[dagon]\npath = "../src"\n')
        w = ", ".join(f'{k} = "{v}"' for k, v in writer.items())
        (proj / "boot/n/mcu.toml").write_text(f'id = "{mcu}"\nwriter = {{ {w} }}\n')
        rel = proj / "out/flash/target/stage0/thumb/release"
        (rel / "build/s-1/out").mkdir(parents=True)
        (rel / "build/s-1/out/clock.rs").write_text('pub const SOURCE: &str = "crystal";\npub const OUT_HZ: u32 = 125000000;\n')
        (rel / "stage0").write_bytes(elf32({"DAGON_VERIFY_CYCLES": 0x20000008, "DAGON_VERIFY_COUNT": 0x20000004}))
        return proj

    def args(self, proj, **kw):
        base = dict(project=str(proj), dagon="dagon", node="n", key="k", probe=None, chip=None,
                    drive=None, out=str(self.root / "rec"))
        base.update(kw)
        return measure.argparse.Namespace(**base)

    def run_it(self, a, flash_fails=(), words=None, name="stage0-verify", answer="",
               measured="boot verify value=48750000 count=1"):
        self.flashes = []

        def flash(cmd, project):
            self.flashes.append((cmd, self.cargo.read_text()))
            if len(self.flashes) in flash_fails:
                raise SystemExit("dagon flash exited 1")

        self.reads = []

        def read(chip, probe, address, count=1):
            self.reads.append((chip, probe, address))
            return [(words or {}).get(address, 0)], ["probe-rs"]

        # One answer for every question, or answers by the question's start.
        def ask(q):
            if isinstance(answer, dict):
                return next(v for k, v in answer.items() if q.startswith(k))
            return answer

        self.released = []

        def release(chip, probe):
            self.released.append((chip, probe))
            return [{"command": c, "rc": 0} for c in measure.release_commands(chip, probe)]

        # `dagon status`, with the node's `measured:` line when it has one.
        self.statuses = []

        def status(cmd, project):
            self.statuses.append(cmd)
            return f"n: measured: {measured}\n" if measured else "n: versions: ...\n"

        return measure.measure(a, name, flash=flash, read=read, wait=lambda s: None, ask=ask,
                               release=release, status=status)

    def test_probe_rs_node_measured_and_written_back(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        original = self.cargo.read_text()
        rc = self.run_it(self.args(proj, probe="0483:374b", hub_port="COM7"))
        self.assertEqual(rc, 0)
        (first, during), (second, after) = self.flashes
        self.assertIn('default = ["verify-time"]', during)
        self.assertEqual(after, original)
        self.assertEqual(first[-2:], ["--probe", "0483:374b"])
        # Stage0 started the app, which reports the check over its link.
        self.assertEqual(self.reads, [])
        self.assertEqual(self.statuses, [["dagon", "status", "--port", "COM7"]])
        r = measure.json.loads(next((self.root / "rec").glob("*/result.json")).read_text())
        self.assertEqual((r["verify_cycles"], r["verify_s"]), (48_750_000, 0.39))
        self.assertEqual(self.cargo.read_text(), original)
        # The probe let the core go before the write back (issue #161).
        self.assertEqual(self.released, [("STM32F401RETx", "0483:374b")])

    def test_the_core_is_let_go_after_the_probe(self):
        cmds = measure.release_commands("STM32F401RETx", "0483:374b")
        self.assertEqual(cmds[0][-3:], ["b32", "0xe000edfc", "0"])
        self.assertEqual(cmds[1][-3:], ["b32", "0xe000edf0", "0xa05f0000"])
        self.assertTrue(all(c[:2] == ["probe-rs", "write"] and "--probe" in c for c in cmds))
        self.assertNotIn("--probe", measure.release_commands("RP2040", None)[0])
        self.assertTrue(measure.cortex_m("RP2040"))
        self.assertFalse(measure.cortex_m("esp32s3"))
        # A probe-rs that cannot run is recorded, never raised.
        def missing(cmd, **kw):
            raise FileNotFoundError("probe-rs")
        recs = measure.release_debug("STM32F401RETx", None, run=missing)
        self.assertEqual(len(recs), 2)
        self.assertTrue(all("error" in r for r in recs))

    def test_failed_measurement_and_failed_write_back_exit_2(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        self.assertEqual(self.run_it(self.args(proj), flash_fails=(1, 2)), 2)

    def test_failed_measurement_with_the_normal_build_back_exits_1(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        self.assertEqual(self.run_it(self.args(proj), flash_fails=(1,)), 1)

    def test_uf2_node_written_through_its_drive(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        a = self.args(proj, probe="2e8a:000c", chip="RP2040", drive="E:")
        self.assertEqual(self.run_it(a), 0)
        for cmd, _ in self.flashes:
            self.assertNotIn("--probe", cmd)
            self.assertEqual(cmd[-2:], ["--drive", "E:"])
        self.assertEqual(self.reads, [])
        self.assertEqual(self.statuses, [["dagon", "status"]])

    def test_a_node_that_reports_no_record_fails_and_is_written_back(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        original = self.cargo.read_text()
        self.assertEqual(self.run_it(self.args(proj, drive="E:"), measured=None), 1)
        self.assertEqual(len(self.statuses), measure.STATUS_TRIES)
        self.assertEqual(self.flashes[-1][1], original)
        result = next((self.root / "rec").glob("*/result.json")).read_text()
        self.assertIn("no `measured: boot verify` record", result)
        # A record of another step is not this one's.
        again = self.args(proj, drive="E:", out=str(self.root / "rec2"))
        self.assertEqual(self.run_it(again, measured="boot listen value=1 count=1"), 1)

    def test_boot_core_reports_its_step_over_the_link(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        boot = proj / "boot/n/Cargo.toml"
        boot.write_text('[package]\nname = "n"\n\n[features]\nlisten-time = ["c/listen-time"]\n')
        rel = proj / "out/boot/target/thumb/release"
        rel.mkdir(parents=True)
        (rel / "boot").write_bytes(elf32({"DAGON_LISTEN_US": 0x20000010}))
        self.boot_flashes = []
        flash_seen = self.run_it(self.args(proj, drive="E:"), name="listen-time",
                                 measured="boot listen value=52000 count=1")
        self.assertEqual(flash_seen, 0)
        self.assertEqual(boot.read_text(), '[package]\nname = "n"\n\n[features]\nlisten-time = ["c/listen-time"]\n')
        self.assertEqual(self.reads, [])
        self.assertIn(b'"listen_us": 52000', next((self.root / "rec").glob("*/result.json")).read_bytes())

    def test_a_boot_crate_without_the_feature_is_refused_before_any_write(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        boot = proj / "boot/n/Cargo.toml"
        boot.write_text('[package]\nname = "n"\n\n[features]\nslot-b = []\n')
        self.assertEqual(self.run_it(self.args(proj), name="decide-time"), 1)
        self.assertEqual(self.flashes, [])
        result = next((self.root / "rec").glob("*/result.json")).read_text()
        self.assertIn("run `dagon gen`", result)

    def app(self, proj):
        """The node's app crate, `[build.n] package = "app"`, built."""
        (proj / "dagon.toml").write_text('[dagon]\npath = "../src"\n\n[build.n]\npackage = "app"\n')
        (proj / "app").mkdir()
        self.app_cargo = proj / "app/Cargo.toml"
        self.app_cargo.write_text('[package]\nname = "app"\n')
        rel = proj / "app/target/thumb/release"
        rel.mkdir(parents=True)
        (rel / "app").write_bytes(elf32({"DAGON_MASKED_MAX_US": 0x20000020, "DAGON_MASKED_COUNT": 0x20000024}))

    def test_masked_time_switches_the_app_and_reads_by_probe(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        self.app(proj)
        original = self.app_cargo.read_text()
        self.cargo = self.app_cargo  # what each faked flash records
        rc = self.run_it(self.args(proj, probe="0483:374b"), name="masked-time",
                         words={0x20000020: 38, 0x20000024: 9_000}, answer="")
        self.assertEqual(rc, 0)
        (_, during), (_, after) = self.flashes
        self.assertIn('default = ["dagon-mcu-stm32f401re/masked-time"]', during)
        self.assertEqual(after, original)
        result = next((self.root / "rec").glob("*/result.json")).read_text()
        self.assertIn('"masked_max_us = 76"', result)

    def test_masked_time_without_a_probe_reads_over_the_link(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        self.app(proj)
        self.cargo = self.app_cargo
        rc = self.run_it(self.args(proj, drive="E:"), name="masked-time", measured="masked max_us=38 count=9000")
        self.assertEqual(rc, 0)
        self.assertEqual(self.reads, [])
        self.assertIn('"masked_max_us = 76"', next((self.root / "rec").glob("*/result.json")).read_text())

    def test_the_line_is_the_cli_s(self):
        # The keys measure.py reads are the ones dagon status prints.
        src = (REPO / "crates/dagon-cli/src/device.rs").read_text(encoding="utf-8")
        for words in ('"erase max_us={} count={} lost_max_us={} feed_gap_max_ms={} recover_max_ms={} '
                      'flash_jedec={:#010x}"', '"masked max_us={} count={}"',
                      '"boot {kind} value={} count={}"', '"{name}: measured: {}"'):
            self.assertIn(words, src)

    def erase_app(self, proj, regions):
        self.app(proj)
        mcu = proj / "boot/n/mcu.toml"
        mcu.write_text(mcu.read_text() + "[watchdog]\nconfirmed_ms = 8000\n[execution]\nerase_regions = [" + regions + "]\n")
        rel = proj / "app/target/thumb/release"
        (rel / "app").write_bytes(elf32({f"DAGON_{s}": 0x20000040 + 4 * i for i, s in enumerate(
            ["ERASE_MAX_US", "ERASE_COUNT", "ERASE_LOST_MAX_US", "FEED_GAP_MAX_MS", "RECOVER_MAX_MS"])}))

    def test_erase_time_reads_its_five_records_by_probe(self):
        proj = self.project({"kind": "probe-rs", "chip": "STM32F401RETx"})
        self.erase_app(proj, "{ unit = 0x20000, unit_max_ms = 4000 }, { unit = 0x4000, unit_max_ms = 800 }")
        self.cargo = self.app_cargo
        words = {0x20000040: 1_980_000, 0x20000044: 6, 0x20000048: 1_200, 0x2000004C: 2_100, 0x20000050: 12}
        self.assertEqual(self.run_it(self.args(proj, probe="0483:374b"), name="erase-time", words=words, answer=""), 0)
        self.assertIn('default = ["dagon-mcu-stm32f401re/erase-time"]', self.flashes[0][1])
        r = measure.json.loads(next((self.root / "rec").glob("*/result.json")).read_text())
        self.assertEqual((r["unit_max_ms"], r["feed_gap_max_ms"], r["watchdog_margin_ms"]), (4000, 2100, 5900))
        self.assertEqual((r["clock_continues"], r["recover_max_ms"], r["verdict"]), (True, 12, "PASS"))

    def test_erase_time_without_a_probe_reads_its_records_and_the_board_s_part(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        self.erase_app(proj, "{ unit = 0x1000, unit_max_ms = { unverified = 500 } }")
        (proj / "boot/n/board.toml").write_text("[flash]\nerase_regions = [{ unit = 0x1000, unit_max_ms = 400 }]\n")
        self.cargo = self.app_cargo
        # W25Q128JV answers EF 40 18.
        line = ("erase max_us=45000 count=1 lost_max_us=45000 feed_gap_max_ms=45 recover_max_ms=5 "
                "flash_jedec=0x00ef4018")
        self.assertEqual(self.run_it(self.args(proj, drive="E:"), name="erase-time", measured=line), 0)
        self.assertEqual(self.reads, [])
        r = measure.json.loads(next((self.root / "rec").glob("*/result.json")).read_text())
        # 45 ms erases, 45 ms lost: the board's 400 ms part, not the MCU's 500;
        # the 45 ms feed gap as the node records it, the loss already in.
        self.assertEqual((r["erase_max_us"], r["unit_max_ms"], r["unit_max_unverified"]), (45_000, 400, False))
        self.assertEqual((r["clock_continues"], r["feed_gap_max_ms"]), (False, 45))
        self.assertEqual((r["flash_jedec"], r["flash_capacity_bytes"]), ("EF4018", 16 * 1024 * 1024))

    def test_a_probe_without_its_chip_is_refused_before_any_write(self):
        proj = self.project({"kind": "uf2-drive"}, mcu="rp2040")
        with self.assertRaises(SystemExit):
            self.run_it(self.args(proj, probe="2e8a:000c"))
        self.assertEqual(self.flashes, [])


if __name__ == "__main__":
    unittest.main()
