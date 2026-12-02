"""Regenerate (--write) or check the reviewed NOTICE input for the Go staticlibs."""

import argparse
from collections import defaultdict
import html
import json
import os
from pathlib import Path
import re
import subprocess
from urllib.request import urlopen


ROOT = Path(__file__).resolve().parents[1]
TARGETS = ('x86_64-unknown-linux-gnu', 'aarch64-unknown-linux-gnu')
# Gitlink src/llvm-project at rust-lang/rust tag 1.100.1. rust-src omits compiler-rt's C sources.
LLVM = 'https://raw.githubusercontent.com/rust-lang/llvm-project/0a5579eb649d3634a9c30ac873300cc2944fa070/compiler-rt'
LEGAL = re.compile(r'^(?:licen[cs]e|unlicense|copying|copyright|notice|acknowledg|credits|third.party)', re.I)


def graph(root, package, features, *, std=False):
    # The rust-src manifests require bootstrap even to read them. Never build with it.
    env = dict(os.environ, RUSTC_BOOTSTRAP='1') if std else os.environ

    def cargo(command, *args):
        # Run in each workspace so rust-src's own .cargo/config.toml selects its vendored sources.
        return subprocess.check_output(['cargo', command, '--locked',
                                        '--no-default-features', '--features', features, *args],
                                       cwd=root, env=env, text=True)

    found = {}
    for target in TARGETS:
        # Metadata locates sources; its workspace-wide resolution is NOT the product graph.
        meta = json.loads(cargo('metadata', '--filter-platform', target, '--format-version', '1'))
        paths = {}
        for p in meta['packages']:
            key = (p['name'], p['version'])
            if key in paths:
                raise ValueError(f'ambiguous Cargo sources: {key}')
            paths[key] = p
        tree = cargo('tree', '-p', package, '--target', target, '-e', 'normal,build',
                     '--prefix', 'none', '--format', '{p}|{f}')
        for row in tree.splitlines():
            ident, flags = row.removesuffix(' (*)').split('|')
            name, version, *_ = ident.split()
            p = paths[name, version.removeprefix('v')]
            if name == 'libsqlite3-sys' and ('bundled' not in flags.split(',') or 'sqlcipher' in flags):
                raise ValueError(f'review native SQLite notices for {flags}')
            if not p['source'] and (p['id'] in meta['workspace_members'] or std):
                continue  # Covered by Syntra LICENSE or the in-tree Rust notices below.
            found[p['id']] = p
        if not tree.startswith(package + ' v'):
            raise ValueError(f'missing {package} root for {target}')
    return sorted(found.values(), key=lambda p: (p['name'], p['version']))


def excerpt(path, start, end):
    """Reviewed source notices embedded in a larger file. Fail if either boundary moves away."""
    text = path.read_text(encoding='utf-8')
    i = text.index(start)
    return text[i:text.index(end, i) + len(end)]


def uncomment(text):
    return re.sub(r'^\s*(?://!?|\*\*?) ?', '', text, flags=re.M)


# Source comments supplement the standalone legal files. Paths are relative to the named crate.
EXCERPTS = {
    'chacha20': [('src/backends/neon.rs', 'Adapted from the Crypto++', 'in OpenSSL).')],
    'curve25519-dalek': [('src/scalar.rs', 'Portions Copyright', 'Brian Smith'),
                         ('src/backend/serial/scalar_mul/pippenger.rs', 'Copyright (c)', 'Oleg Andreev')],
    'gimli': [('src/constants.rs', 'This file originally', 'limitations under the License.')],
    'poly1305': [('src/backend/avx2.rs', 'The State struct', 'API of UniversalHash.'),
                 ('src/backend/soft.rs', 'Licensed under', 'https://github.com/floodyberry/poly1305-donna')],
    'sha2': [('src/sha256/aarch64_sha2.rs', 'Implementation adapted', 'from mbedtls.'),
             ('src/sha512/aarch64_sha3.rs', 'Implementation adapted', 'from mbedtls.')],
}


def crate_sources(p, prefix):
    root = Path(p['manifest_path']).parent
    label = f"{prefix}{p['name']} {p['version']}"
    files = {f for f in root.rglob('*') if LEGAL.match(f.name) and f.is_file()}
    if p['license_file']:
        files.add(root / p['license_file'])
    if not files:
        raise ValueError(f'{label}: missing license files; review upstream')
    for f in sorted(files):
        yield f'{label}: {f.relative_to(root)}', f.read_text(encoding='utf-8')
    for f in sorted(root.glob('README*')):
        for line in f.read_text(encoding='utf-8').splitlines():
            if re.match(r'^Copyright (?:\(c\)|©|\d)', line, re.I):
                yield f'{label}: {f.name}', line
    for path, start, end in EXCERPTS.get(p['name'], []):
        yield f'{label}: {path}', uncomment(excerpt(root / path, start, end))
    if p['name'] == 'libsqlite3-sys':
        c = root / 'sqlite3/sqlite3.c'
        version, = re.findall(r'^#define SQLITE_VERSION +"([\d.]+)"$', c.read_text(encoding='utf-8'), re.M)
        yield (f'{label}: bundled SQLite {version} (public domain), sqlite3/sqlite3.c',
               uncomment(excerpt(c, 'The author disclaims copyright', 'never taking more than you give.')))


def runtime_sources(lib, doc):
    # Use Rust's own in-tree attributions. For out-of-tree deps use the target graphs, not
    # the HTML's host-independent list (which also omits some linked backtrace crates).
    report = excerpt(doc / 'COPYRIGHT-library.html', '<h2 id="short-version"', '<h2 id="out-of-tree-dependencies"')
    text = html.unescape(re.sub('<[^>]*>', '', report.rsplit('<h2', 1)[0]))
    yield 'Rust: COPYRIGHT-library.html (in-tree files)', '\n'.join(line.strip() for line in text.splitlines() if line.strip())
    for name in ('MIT', 'Apache-2.0', 'Unicode-3.0', 'BSD-2-Clause'):
        yield f'Rust: licenses/{name}.txt', (doc / f'licenses/{name}.txt').read_text(encoding='utf-8')
    # library/vendor contains other targets and test dependencies. graph() covers the selected
    # registry sources; these are the additional in-tree projects incorporated into std/core.
    for directory in ('backtrace', 'compiler-builtins', 'compiler-builtins/libm', 'portable-simd',
                      'portable-simd/crates/core_simd', 'stdarch', 'stdarch/crates/core_arch'):
        for f in sorted((lib / directory).glob('LICENSE*')):
            yield f'Rust: library/{f.relative_to(lib)}', f.read_text(encoding='utf-8')
    for path, start, end in [
        ('core/src/slice/memchr.rs', 'Original implementation', 'Nicolas Koch'),
        ('std/src/sync/mpmc/mod.rs', 'The implementation comes from', 'DEALINGS IN THE SOFTWARE.'),
        ('compiler-builtins/compiler-builtins/src/probestack.rs', 'Copyright 2017', 'according to those terms.'),
        ('compiler-builtins/libm/src/math/cbrt.rs', 'Copyright (c)', 'Trevor Gross.'),
        ('compiler-builtins/libm/src/math/hypot.rs', 'Copyright (c)', '8ea8ea35c518'),
        ('compiler-builtins/libm/src/math/cbrtf.rs', 'Copyright (C)', 'is preserved.'),
        ('compiler-builtins/libm/src/math/pow.rs', 'Copyright (C)', 'is preserved.'),
        ('compiler-builtins/libm/src/math/k_tan.rs', 'Copyright 2004', 'is preserved.'),
        ('compiler-builtins/libm/src/math/exp2.rs', 'Copyright (c)', 'SUCH DAMAGE.'),
    ]:
        yield f'Rust: library/{path}', uncomment(excerpt(lib / path, start, end))
    for name in ('LICENSE.TXT', 'CREDITS.TXT'):
        with urlopen(f'{LLVM}/{name}', timeout=30) as response:
            yield f'Rust: LLVM compiler-rt/{name}', response.read().decode()


def notice(license_text):
    rust = subprocess.check_output(['rustc', '--version'], text=True).strip()
    if rust != 'rustc 1.100.1 (20ddd0171 2026-11-25)':
        raise ValueError(f'review the std features and compiler-rt revision for {rust}')
    sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
    doc = sysroot / 'share/doc/rust'
    lib = sysroot / 'lib/rustlib/src/rust/library'
    if not (lib / 'Cargo.lock').is_file():
        raise SystemExit('Install the pinned toolchain sources: rustup component add rust-src --toolchain 1.100.1')
    sources = []
    for p in graph(ROOT, 'syntra-ffi', 'syntra-ffi/go-tcp'):
        sources.extend(crate_sources(p, ''))
    for p in graph(lib, 'std', 'std/backtrace,std/panic-unwind,std/compiler-builtins-c', std=True):
        sources.extend(crate_sources(p, 'Rust std: '))
    sources.extend(runtime_sources(lib, doc))

    # Factor out only identical words (ignoring wrapping); never fold different copyrights.
    mit = excerpt(doc / 'licenses/MIT.txt', 'Permission is hereby', 'DEALINGS IN THE SOFTWARE.')
    terms, appendix = license_text.split('APPENDIX:', 1)
    appendix = 'APPENDIX:' + appendix
    shared = [(license_text, '[Apache License 2.0: see LICENSE]'),
              (terms[terms.index('TERMS AND CONDITIONS'):], '[see LICENSE, sections 1–9]'),
              (appendix, '[see LICENSE, appendix]'),
              (appendix.split('Copyright [yyyy]')[0], '[see LICENSE, appendix instructions]'),
              (mit, '[MIT terms below]')]
    patterns = [(re.compile(r'\s+'.join(map(re.escape, text.split()))), ref) for text, ref in shared]
    groups = defaultdict(set)
    for source, text in sorted(sources):
        if not text.strip():
            raise ValueError(f'empty notice: {source}')
        for pattern, ref in patterns:
            text = pattern.sub(ref, text)
        groups['\n'.join(line.rstrip() for line in text.strip().splitlines())].add(source)
    parts = ['Syntra Go SDK — third-party notices\n\n'
             'syntra-ffi/go-tcp, locked normal and build dependencies (including proc macros)\n'
             f'for {" and ".join(TARGETS)}.\n'
             f'Includes the standard library and runtime distributed with {rust}.\n'
             'Sources sharing a notice are listed together; not every component is linked on both targets.\n'
             'Retain this file and the accompanying LICENSE when redistributing.']
    for text, names in sorted(groups.items(), key=lambda item: min(item[1])):
        parts.append('\n'.join(sorted(names)) + '\n\n' + text)
    parts.append('Shared MIT terms\n\n' + mit.strip())
    return '\n\n---\n\n'.join(parts) + '\n'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--write', action='store_true')
    mode.add_argument('--check', action='store_true', help='check without writing (default)')
    args = parser.parse_args()
    data = notice((ROOT / 'LICENSE').read_text(encoding='utf-8')).encode()
    dest = ROOT / 'crates/syntra-ffi/bindgen/NOTICE'
    if dest.is_symlink():
        raise SystemExit(f'{dest}: expected a regular file, not a symlink')
    if args.write:
        dest.write_bytes(data)
    elif not dest.is_file() or dest.read_bytes() != data:
        raise SystemExit(f'missing or stale {dest.relative_to(ROOT)}; run python3 scripts/go-notices.py --write and review')
    print(f'{dest.relative_to(ROOT)}: {len(data)} bytes')


if __name__ == '__main__':
    main()
