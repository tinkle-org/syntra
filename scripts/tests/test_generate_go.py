"""The generated SDK must be rebuildable even when there is no gen/go/ to consult."""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class GenerateGoTests(unittest.TestCase):
    def test_recreate_without_sdk_and_detect_stale_or_extra_sources(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            for name in ('LICENSE', 'scripts/generate-go.py', 'proto/syntra/v1/errors.proto',
                         'crates/syntra-ffi/bindgen', 'crates/syntra-ffi/include'):
                dest = repo / name
                dest.parent.mkdir(parents=True, exist_ok=True)
                if (ROOT / name).is_dir():
                    shutil.copytree(ROOT / name, dest)
                else:
                    shutil.copyfile(ROOT / name, dest)
            cmd = [sys.executable, str(repo / 'scripts/generate-go.py')]
            subprocess.run([*cmd, '--write'], cwd=repo, check=True, capture_output=True)
            sdk = repo / 'gen/go'
            for output in sdk.rglob('*'):
                if output.is_file():
                    self.assertEqual(output.read_bytes(), (ROOT / 'gen/go' / output.relative_to(sdk)).read_bytes(), output)
            (sdk / 'syntra_gen.go').write_text('// stale output\n')
            for extra, expected in ((False, 'stale generated Go files'), (True, 'unexpected files')):
                if extra:
                    (sdk / 'manual.go').touch()
                result = subprocess.run([*cmd, '--check'], cwd=repo, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)
