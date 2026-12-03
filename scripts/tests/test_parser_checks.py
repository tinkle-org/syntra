"""Exercise the parser runner's input and retention policy without building Rust."""

from contextlib import redirect_stdout
from importlib import import_module
import io
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch

if os.name != "posix":
    raise unittest.SkipTest("the parser runner uses POSIX resource limits")

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
check = import_module("check-fuzz")
HOST = "x86_64-unknown-linux-gnu"


class ParserChecks(unittest.TestCase):
    def test_runner_fetches_each_lock_builds_offline_and_runs_all_targets(self):
        calls = Mock()
        env = {"CARGO_NET_OFFLINE": "false"}
        with patch.object(sys, "argv", ["check-fuzz.py", "60"]), patch.dict(os.environ, env, clear=True), \
                patch.object(os, "chdir", calls.chdir), patch.object(os, "umask"), \
                patch.object(check.resource, "setrlimit"), \
                patch.object(subprocess, "check_output", side_effect=[f"cargo-fuzz {check.TOOL}", HOST]), \
                patch.object(subprocess, "run", calls.cargo), patch.object(check, "run_target", calls.target):
            check.main()
        expected = [call.chdir(ROOT)]
        for workspace in (ROOT / "rust/core/fuzz", ROOT / "rust/runtime/fuzz"):
            expected.extend([
                call.cargo(["cargo", "fetch", "--locked"], cwd=workspace, check=True),
                call.cargo(["cargo", "fuzz", "build", "--fuzz-dir", ".", "--target-dir", "target", "--target", HOST],
                           cwd=workspace, env={"RUSTUP_TOOLCHAIN": check.NIGHTLY, "CARGO_NET_OFFLINE": "true"}, check=True),
            ])
        self.assertEqual(calls.mock_calls, expected + [
            *(call.target(name, HOST, 60, False, None) for name in ("frame", "stream", "recovery")),
        ])

    def test_only_large_frame_mode_adds_full_length_requests(self):
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("frame", "stream", "recovery"):
                for large in (False, True):
                    corpus = Path(tmp) / f"{name}-{large}"
                    limit = check.seed_corpus(corpus, name, large)
                    extra = sorted(corpus.glob("large-*"))
                    if name != "frame" or not large:
                        self.assertEqual(limit, 4096)
                        self.assertFalse(extra)
                        continue
                    self.assertEqual(limit, 1_048_577)
                    # Independent wire prefixes: version 1, ID 7, request, method,
                    # opaque payload. Both nested lengths must describe real bytes.
                    expected = [(8192, "9740", "8040"), (1_048_544, "f8ff3f", "e0ff3f"),
                                (1_048_545, "f9ff3f", "e1ff3f")]
                    self.assertEqual(len(extra), len(expected))
                    for path, (size, body_len, payload_len) in zip(extra, expected):
                        header = (bytes.fromhex("0801100762" + body_len + "0a12")
                                  + b"/example.Echo/Echo" + bytes.fromhex("12" + payload_len))
                        self.assertTrue(path.read_bytes() == header + b"\xa5" * size)

    def test_only_failed_run_with_an_emitted_unit_is_retained(self):
        for name, status, emitted in (("frame", 0, True), ("stream", 1, False),
                                      ("frame", 1, True), ("recovery", 1, True)):
            workspace = "rust/runtime/fuzz" if name == "recovery" else "rust/core/fuzz"
            limit = 1_048_577 if name == "frame" else 4096
            with self.subTest(name=name, status=status, emitted=emitted), tempfile.TemporaryDirectory() as tmp:
                dest, output = Path(tmp) / "replay", Path(tmp) / "step-output"
                console = io.StringIO()

                def fake_target(argv, *, cwd, stdout, stderr, timeout, env):
                    seed.assert_called_once_with(argv[1], name, True)
                    self.assertEqual(argv[0], ROOT / workspace / "target" / HOST / "release" / name)
                    self.assertIn(f"-max_len={limit}", argv)
                    self.assertIn("-timeout=5", argv)
                    self.assertIn("-rss_limit_mb=2048", argv)
                    self.assertEqual(timeout, 31)
                    self.assertEqual(set(env), {"PATH", "TMPDIR"})
                    argv[1].mkdir()
                    (argv[1] / "mutation").write_bytes(b"corpus only")
                    stderr.write(b"raw log\nstat::number_of_executed_units: 42\n")
                    if emitted:
                        path, = [a.split("=", 1)[1] for a in argv[2:] if a.startswith("-exact_artifact_path=")]
                        Path(path).write_bytes(b"\x00unit\xff")
                    return subprocess.CompletedProcess(argv, status)

                with patch.object(check, "seed_corpus", return_value=limit) as seed, \
                        patch.object(subprocess, "run", side_effect=fake_target), \
                        patch.object(subprocess, "check_output", return_value="a" * 40), \
                        patch.dict(os.environ, {"GITHUB_OUTPUT": str(output)}), redirect_stdout(console):
                    if status:
                        with self.assertRaisesRegex(SystemExit, "raw output withheld"):
                            check.run_target(name, HOST, 1, True, dest)
                    else:
                        check.run_target(name, HOST, 1, True, dest)
                self.assertNotIn("raw log", console.getvalue())
                if not (status and emitted):
                    self.assertFalse(dest.exists())
                    self.assertFalse(output.exists())
                    continue
                self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o700)
                self.assertEqual({p.name for p in dest.iterdir()}, {"input.bin", "replay.txt"})
                self.assertEqual((dest / "input.bin").read_bytes(), b"\x00unit\xff")
                replay = (dest / "replay.txt").read_text()
                for text in ("a" * 40, check.NIGHTLY, check.TOOL, f"\ncd {workspace}\n",
                             f'./target/{HOST}/release/{name} "$INPUT" -runs=1 -max_len={limit}'):
                    self.assertIn(text, replay)
                self.assertNotIn("raw log", replay)
                self.assertEqual(output.read_text(), "replay=true\n")

    def test_refuses_links_oversize_and_existing_destinations(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dest, unit, other = root / "replay", root / "unit", root / "other"
            other.write_bytes(b"unrelated")
            for kind in ("symlink", "hardlink", "oversized"):
                if kind == "symlink":
                    unit.symlink_to(other)
                elif kind == "hardlink":
                    os.link(other, unit)
                else:
                    unit.write_bytes(bytes(4097))
                with self.assertRaisesRegex(SystemExit, "refused"):
                    check.retain_failure(unit, dest, "stream", "host", 4096)
                self.assertFalse(dest.exists())
                unit.unlink()
            dest.mkdir()
            (dest / "input.bin").symlink_to(other)
            unit.write_bytes(b"unit")
            with self.assertRaises(FileExistsError), patch.object(subprocess, "check_output", return_value="a" * 40):
                check.retain_failure(unit, dest, "stream", "host", 4096)
            self.assertEqual(other.read_bytes(), b"unrelated")
