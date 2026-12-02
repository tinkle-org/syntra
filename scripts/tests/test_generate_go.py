"""The generated SDK must be rebuildable even when there is no gen/go/ to consult."""

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
ARTIFACTS = {
    'internal/ffi/libsyntra_linux_amd64.a',
    'internal/ffi/libsyntra_linux_arm64.a',
    'internal/ffi/release-provenance.json',
}


def relative_files(directory):
    return {p.relative_to(directory).as_posix() for p in directory.rglob('*') if p.is_file()}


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
            checkout = ROOT / 'gen/go'
            generated = relative_files(sdk)
            self.assertEqual(generated, relative_files(checkout) - ARTIFACTS)
            for name in sorted(generated):
                self.assertEqual((sdk / name).read_bytes(), (checkout / name).read_bytes(), name)
            (sdk / 'syntra_gen.go').write_text('// stale output\n')
            for extra, expected in ((False, 'stale generated Go files'), (True, 'unexpected files')):
                if extra:
                    (sdk / 'manual.go').touch()
                result = subprocess.run([*cmd, '--check'], cwd=repo, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)
