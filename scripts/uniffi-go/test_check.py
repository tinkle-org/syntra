"""Test provenance and integrity checks without building Rust or Go."""

import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import check


class ArtifactTests(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.staged = self.work / "staged"
        self.staged.mkdir()
        self.source = {
            "source_commit": "a" * 40,
            "source_state": "clean",
            "cargo_lock_sha256": "b" * 64,
            "crate_version": "1.0.0-rc.9",
        }

    def test_binding_pair_must_match_the_native_source(self):
        expected = {**self.source, "generator_revision": check.GENERATOR_REVISION}
        for name in check.BINDING_FILES:
            (self.work / name).write_bytes(b"raw fixture")
        check.write_manifest(self.work, check.BINDING_FILES, **expected)
        check.stage_verified(self.work, self.staged, check.BINDING_FILES, **expected)
        for key in expected:
            with self.subTest(key=key), self.assertRaisesRegex(SystemExit, f"{key} does not match"):
                check.stage_verified(self.work, self.staged, check.BINDING_FILES, **{**expected, key: ""})

        for name in check.BINDING_FILES:
            (self.work / name).write_bytes(b"changed")
            with self.subTest(name=name), self.assertRaisesRegex(SystemExit, f"{name}: SHA-256 mismatch"):
                check.stage_verified(self.work, self.staged, check.BINDING_FILES, **expected)
            (self.work / name).write_bytes(b"raw fixture")

    def test_smoke_requires_pinned_generator_version_and_json_false(self):
        """Reject missing or replaced binding metadata before invoking go test."""
        native, bindings = self.work / "native", self.work / "bindings"
        native.mkdir()
        bindings.mkdir()
        (native / check.ARCHIVE).write_bytes(b"!<arch>\nfixture")
        check.write_manifest(native, (check.ARCHIVE,), **self.source, target=check.HOSTS[("linux", "amd64")])
        for name in check.BINDING_FILES:
            (bindings / name).write_bytes(b"raw fixture")
        fields = {**self.source, "generator_revision": check.GENERATOR_REVISION,
                  "generator_version": check.GENERATOR_VERSION, "sdk_release": False}
        check.write_manifest(bindings, check.BINDING_FILES, **fields)

        with patch.object(check, "source_info", return_value=self.source), \
                patch.object(check, "run", return_value="linux\namd64\n") as run:
            check.smoke(native, bindings)
            self.assertEqual(run.call_args.args[:2], ("go", "test"))

            missing = object()
            for key, replacements in (
                ("generator_version", (missing, f"uniffi-bindgen 1.0.0+v{check.UNIFFI}",
                                       check.GENERATOR_VERSION + "-different")),
                ("sdk_release", (missing, True, 0, 0.0, "false", None)),
            ):
                for replacement in replacements:
                    with self.subTest(key=key, replacement="missing" if replacement is missing else replacement):
                        changed = fields.copy()
                        if replacement is missing:
                            del changed[key]
                        else:
                            changed[key] = replacement
                        check.write_manifest(bindings, check.BINDING_FILES, **changed)
                        run.reset_mock()
                        with self.assertRaisesRegex(SystemExit, f"{key} does not match"):
                            check.smoke(native, bindings)
                        run.assert_called_once()  # go env only

    def test_archive_must_match_target_and_sha(self):
        target = "aarch64-unknown-linux-gnu"
        archive = self.work / check.ARCHIVE
        archive.write_bytes(b"!<arch>\nfixture")
        check.write_manifest(self.work, (check.ARCHIVE,), **self.source, target=target)
        with self.assertRaisesRegex(SystemExit, "target does not match"):
            check.stage_verified(self.work, self.staged, (check.ARCHIVE,), **self.source, target="x86_64-unknown-linux-gnu")
        archive.write_bytes(b"!<arch>\nchanged")
        with self.assertRaisesRegex(SystemExit, "SHA-256 mismatch"):
            check.stage_verified(self.work, self.staged, (check.ARCHIVE,), **self.source, target=target)

    def test_dirty_checkout_is_local_only(self):
        commit = self.source["source_commit"]
        with patch.object(check, "run", side_effect=[commit, "?? dirty\n"]), patch.dict(os.environ, {}, clear=True):
            self.assertEqual(check.source_info()["source_state"], "dirty")
        with patch.object(check, "run", side_effect=[commit, "?? dirty\n"]), patch.dict(os.environ, {"CI": "true"}):
            with self.assertRaisesRegex(SystemExit, "CI requires a clean Rust checkout"):
                check.source_info()
