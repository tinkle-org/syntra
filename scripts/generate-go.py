"""Rebuild or verify the entire Go source distribution, independently of gen/go/."""

import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SDK = ROOT / 'gen/go'
MAIN = ROOT / 'crates/syntra-ffi/bindgen/main.rs'
# Built separately from the generated sources; the release tag also records provenance.
ARTIFACTS = {f'internal/ffi/libsyntra_linux_{arch}.a' for arch in ('amd64', 'arm64')}
ARTIFACTS.add('internal/ffi/release-provenance.json')


def files(directory):
    if directory.is_symlink() or (directory.exists() and not directory.is_dir()):
        raise SystemExit(f'expected a directory: {directory}')
    result = {}
    for path in directory.rglob('*'):
        if path.is_symlink() or not (path.is_dir() or path.is_file()):
            raise SystemExit(f'unexpected file type: {path}')
        if path.is_file():
            result[path.relative_to(directory).as_posix()] = path
    return result


def sync(source, dest, write):
    expected, actual = files(source), files(dest)
    extra = actual.keys() - expected.keys() - ARTIFACTS
    if extra:
        raise SystemExit(f'unexpected files in {dest}; remove stale outputs explicitly: {sorted(extra)}')
    different = [n for n in sorted(expected)
                 if n not in actual or expected[n].read_bytes() != actual[n].read_bytes()]
    if different and not write:
        raise SystemExit('stale generated Go files (run --write): ' + ', '.join(different))
    for name in different:
        path = dest / name
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(expected[name], path)
    print(f'{len(expected)} Go module files verified ({len(different)} written)')


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    modes = cli.add_mutually_exclusive_group(required=True)
    modes.add_argument('--write', action='store_true', help='regenerate gen/go/ (preserves native archives)')
    modes.add_argument('--check', action='store_true', help='fail for missing, stale, or extra files')
    modes.add_argument('--out', type=Path, help='generate into a new or empty directory')
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix='syntra-go-gen-') as tmp:
        work = Path(tmp)
        binary = work / 'bindgen'
        cmd = ['rustc', '--edition=2021', str(MAIN)]
        if args.check:
            subprocess.run([*cmd, '--test', '-o', binary], cwd=ROOT, check=True)
            subprocess.run([binary], cwd=ROOT, check=True)
        subprocess.run([*cmd, '-o', binary], cwd=ROOT, check=True)
        output = args.out if args.out is not None else work / 'module'
        if output.is_symlink():
            cli.error('output must not be a symlink')
        output.mkdir(parents=True, exist_ok=True)
        subprocess.run([binary, ROOT, output.resolve()], cwd=ROOT, check=True)
        if args.out is None:
            sync(output, SDK, args.write)


if __name__ == '__main__':
    main()
