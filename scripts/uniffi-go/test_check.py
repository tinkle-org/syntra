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
