"""Publish github.com/tinkle-org/syntra/go from a reviewed release-plz squash.

Run by release-plz.yml, never from the requested retry revision. identify emits
no SHA for an ordinary push; dispatch on main requires the full original SHA.
sha authorizes Rust publication. go_sha is emitted only for an SDK-era
workspace version change relative to the squash parent; no prior tag is needed.
The PR association alone is insufficient (GitHub also reports a merge SHA for
rebases). Require our signed GitHub squash convention: one parent, (#PR)
subject different from the signed bot-authored PR tip. Custom squash messages
or a maintainer's edit to the release branch can fail this check. Trust rests
on main review/protection and the repo's built-in Actions bot, not a PR label.

download accepts only this run's two named go-sdk.yml artifacts and checks the
Actions digest BEFORE reading the sole archive member. install and publish
independently reconstruct the same package commit in a temporary bare repo.
The child projects the reviewed gen/go tree to go/ and adds only the two
archives and their manifest there. The source tree stays intact. Provenance
is content-based (not a run timestamp); different rebuild bytes conflict.
Both native runners must install the actual tag from local Git into empty Go
caches. No replace, live proxy, registry, Rust build or Release asset fallback.

publish only creates a lightweight tag and a Release. A partial tag-only
publication is recoverable; mismatched values are never edited. Protect
go/v* against deletion/update by other actors with repository rules. This
does not attest the builder independently of GitHub, test public proxy
propagation, or support majors >=2 or noncanonical Go versions (+metadata).
Retry a failed job while its unique run artifacts still exist; otherwise
dispatch Release-plz on main with release_commit=<original full SHA>. If
rebuilt archives, builder recipe or tag differ, inspect; do not retag.
"""

import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
from typing import Any
from urllib.parse import quote
import zipfile


REPO = 'tinkle-org/syntra'
BOT_ID = 41898282
URL = f'https://github.com/{REPO}'
MODULE = f'github.com/{REPO}/go'
FFI = 'go/internal/ffi/'
INCLUDE = 'crates/syntra-ffi/include/'
CONSUMER = 'crates/syntra-ffi/tests/go-consumer/'
ARCHES = ('amd64', 'arm64')
HEADERS = ('syntra_go.h', 'syntra_managed.h', 'syntra_production.h', 'syntra_recovery.h')
MANIFEST = 'release-provenance.json'
BUILDER = '.github/workflows/go-sdk.yml'
API = f'repos/{REPO}'
MIB = 1024 * 1024


def require(condition, message):
    if not condition:
        raise ValueError(message)


def oid(value):
    require(re.fullmatch('[0-9a-f]{40}', value), 'expected a full lowercase Git SHA')
    return value


def git(repo, *args, **kwargs):
    return subprocess.check_output(['git', '-C', repo, *args], **kwargs).decode().strip()


def api(path, *, missing_ok=False) -> Any:
    # gh prints LF after the status and CRLF after headers. Text mode folds
    # both on Linux too; do not split the resulting string on CRLF.
    r = subprocess.run(['gh', 'api', '--include', f'{API}/{path}'], capture_output=True,
                       encoding='utf-8', env=dict(os.environ, NO_COLOR='1', GH_FORCE_TTY='', CLICOLOR_FORCE='0'))
    if missing_ok and re.match(r'^HTTP/\S+ 404\b', r.stdout):
        return None
    if r.returncode:
        raise RuntimeError(f'gh api {path}: {r.stderr.strip()}')
    _, separator, body = r.stdout.partition('\n\n')
    require(separator, 'gh api: missing HTTP header terminator')
    return json.loads(body)


def output(key, value):
    with Path(os.environ['GITHUB_OUTPUT']).open('a') as f:
        print(f'{key}={oid(value)}', file=f)


def trusted_pr(pr, sha):
    return (pr['state'] == 'closed' and pr['merged_at'] and pr['merge_commit_sha'] == sha
            and pr['base']['ref'] == 'main' and pr['head']['ref'].startswith('release-plz-')
            and all((pr[k]['repo'] or {}).get('full_name') == REPO
                    and pr[k]['repo']['fork'] is False for k in ('base', 'head'))
            and is_bot(pr['user']))


def is_bot(user):
    return user and user['login'] == 'github-actions[bot]' and user['id'] == BOT_ID


def identify(repo, event, sha, payload):
    oid(sha)
    require(event in ('push', 'workflow_dispatch'), 'unexpected event')
    require(sha in git(repo, 'rev-list', '--first-parent', 'origin/main').splitlines(),
            'target not on main first-parent history')
    prs = api(f'commits/{sha}/pulls?per_page=100')
    if not any(trusted_pr(pr, sha) for pr in prs):
        require(event == 'push', 'retry is not a merged release-plz PR')
        print('Not a release-plz merge; skipping publication.')
        return None
    require(len(prs) == 1, 'ambiguous PR association')
    pr, = prs
    parents = git(repo, 'show', '-s', '--format=%P', sha).split()
    require(len(parents) == 1, 'not a single-parent release commit')
    if event == 'push':
        require(payload['after'] == sha and payload['before'] == parents[0]
                and payload['forced'] is False, 'not the original squash push')
    merged = api(f'commits/{sha}')
    head = oid(pr['head']['sha'])
    original = api(f'commits/{head}')
    require(original['sha'] == head and is_bot(original['author'])
            and original['commit']['verification']['verified'] is True, 'not a signed release bot tip')
    subject = merged['commit']['message'].splitlines()[0]
    require(merged['sha'] == sha and merged['commit']['verification']['verified'] is True
            and merged['committer']['login'] == 'web-flow'
            and subject.endswith(f' (#{pr["number"]})')
            and subject != original['commit']['message'].splitlines()[0], 'not the signed GitHub squash')
    return sha


def workspace_version(repo, revision):
    return tomllib.loads(git(repo, 'show', f'{revision}:Cargo.toml'))['workspace']['package']['version']


def go_eligible(repo, sha):
    # The first addition on main is the SDK boundary, not file presence at
    # HEAD or at the retry target. A later deletion must not mask a bad build.
    if not git(repo, 'log', '-1', '--format=%H', '--first-parent', '--no-renames', '--diff-filter=A',
               sha, '--', 'gen/go/go.mod'):
        print('Release predates the Go SDK; Rust only.')
        return False
    if workspace_version(repo, sha) == workspace_version(repo, sha + '^'):
        print('Workspace version unchanged in this release PR; Rust only.')
        return False
    return True


def go_version(version):
    # Go's unsuffixed module path supports v0 and v1, and drops build metadata.
    n = r'(?:0|[1-9][0-9]*)'
    ident = rf'(?:{n}|[0-9A-Za-z-]*[A-Za-z-][0-9A-Za-z-]*)'
    require(re.fullmatch(rf'[01]\.{n}\.{n}(?:-{ident}(?:\.{ident})*)?', version),
            'workspace version is not canonical SemVer for this Go module path')
    return 'v' + version


def archive(arch):
    return f'libsyntra_linux_{arch}.a'


def unpack(data, digest, name):
    require(digest == 'sha256:' + hashlib.sha256(data).hexdigest(), 'Actions digest mismatch')
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        require(z.namelist() == [name], 'unexpected artifact files')
        entry = z.getinfo(name)
        require(stat.S_IFMT(entry.external_attr >> 16) in (0, stat.S_IFREG)
                and 8 < entry.file_size < 100 * MIB, 'invalid archive type or size')
        raw = z.read(entry)
    require(raw.startswith(b'!<arch>\n'), 'not a static archive')
    return raw


def download(dest, run_id):
    require(re.fullmatch('[1-9][0-9]*', run_id), 'invalid run id')
    dest.mkdir()
    for arch in ARCHES:
        name = f'go-native-{arch}'
        result = api(f'actions/runs/{run_id}/artifacts?name={name}')
        require(result['total_count'] == 1, 'missing or ambiguous run artifact')
        item, = result['artifacts']
        require(item['name'] == name and item['expired'] is False and type(item['id']) is int
                and 0 < item['size_in_bytes'] <= 101 * MIB, 'invalid run artifact')
        data = subprocess.check_output(['gh', 'api', f'repos/{REPO}/actions/artifacts/{item["id"]}/zip'])
        (dest / archive(arch)).write_bytes(unpack(data, item['digest'], archive(arch)))


def package(source, sha, artifacts, repo):
    """Assemble a private tag. No working tree, hooks, checkout filters or git add -f."""
    oid(sha)
    subprocess.run(['git', 'init', '-q', '--bare', repo], check=True)
    git(repo, 'fetch', '-q', '--no-tags', str(source.resolve()), sha)
    version = go_version(workspace_version(repo, sha))
    tag = 'go/' + version
    sdk = f'{sha}:gen/go'
    require(not git(repo, 'ls-tree', sha, 'go'), 'go/ already exists at release source')
    sources = {'LICENSE', 'NOTICE', 'README.md', 'go.mod', 'syntra_gen.go', *('internal/ffi/' + h for h in HEADERS)}
    expected = {'040000 internal', '040000 internal/ffi', *('100644 ' + path for path in sources)}
    entries = set(git(repo, 'ls-tree', '-rtz', '--format=%(objectmode) %(path)', sdk).split('\0')[:-1])
    require(entries == expected, f'unexpected gen/go tree entries: {sorted(entries ^ expected)}')
    git(repo, 'read-tree', sha)
    git(repo, 'read-tree', '-i', '--prefix=go/', sdk)

    names = {archive(a) for a in ARCHES}
    require(not artifacts.is_symlink() and {p.name for p in artifacts.iterdir()} == names,
            'expected exactly the two downloaded native archives')
    files = {}
    for name in names:
        artifact = artifacts / name
        info = artifact.lstat()
        require(stat.S_ISREG(info.st_mode) and 8 < info.st_size < 100 * MIB, f'invalid native archive: {name}')
        files[name] = artifact.read_bytes()
        require(files[name].startswith(b'!<arch>\n'), f'not a static archive: {name}')
    hashes = {n: hashlib.sha256(data).hexdigest() for n, data in files.items()}
    for name in HEADERS:
        path = INCLUDE + name
        blob = git(repo, 'rev-parse', f'{sdk}/internal/ffi/{name}')
        require(git(repo, 'ls-tree', sha, path) == f'100644 blob {blob}\t{path}',
                f'missing or conflicting canonical header: {path}')
        header = subprocess.check_output(['git', '-C', repo, 'cat-file', 'blob', blob])
        hashes[name] = hashlib.sha256(header).hexdigest()

    # Local reusable workflows come from the caller's revision (HEAD), which
    # on manual dispatch need not equal the revision the native jobs built.
    provenance = {'source': f'{URL}/commit/{sha}', 'tag': tag,
                  'builder': {'path': BUILDER, 'git_blob': oid(git(source, 'rev-parse', 'HEAD:' + BUILDER))},
                  'artifacts': {archive(a): f'go-native-{a}' for a in ARCHES}, 'sha256': hashes}
    files[MANIFEST] = (json.dumps(provenance, sort_keys=True, indent=2) + '\n').encode()
    for name, data in files.items():
        path = FFI + name
        blob = git(repo, 'hash-object', '-w', '--stdin', input=data)
        git(repo, 'update-index', '--add', '--cacheinfo', f'100644,{blob},{path}')
    tree = git(repo, 'write-tree')
    require(git(repo, 'diff-tree', '--no-renames', '--name-status', sha, tree) == 'A\tgo', 'unexpected source diff')
    changes = git(repo, 'diff-tree', '--no-renames', '-r', '--name-status', sdk, tree + ':go').splitlines()
    require(set(changes) == {'A\tinternal/ffi/' + n for n in files}, 'unexpected projection diff')
    stamp = git(repo, 'show', '-s', '--format=%ct', sha) + ' +0000'
    env = os.environ.copy()
    for role in ('AUTHOR', 'COMMITTER'):
        env.update({f'GIT_{role}_NAME': 'github-actions[bot]', f'GIT_{role}_DATE': stamp,
                    f'GIT_{role}_EMAIL': '41898282+github-actions[bot]@users.noreply.github.com'})
    commit = git(repo, 'commit-tree', tree, '-p', sha, '-m', f'Package {tag} from {sha}', env=env)
    git(repo, 'update-ref', 'refs/tags/' + tag, commit, '0' * 40)
    return version, commit, {**hashes, MANIFEST: hashlib.sha256(files[MANIFEST]).hexdigest()}


def install(repo, work, version, commit, hashes):
    # Let cmd/go perform Git subdirectory/tag resolution, file filtering, module
    # zip construction and extraction, including its own 500 MiB limits.
    env = dict(os.environ, GOWORK='off', GOENV='off', GOFLAGS='-modcacherw', GOTOOLCHAIN='local',
               GOPATH=str(work / 'gopath'), GOCACHE=str(work / 'cache'), GOMODCACHE=str(work / 'modules'),
               GOPROXY='off', GONOPROXY=MODULE, GOSUMDB='off', CGO_ENABLED='1',
               GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull, GIT_ALLOW_PROTOCOL='file',
               GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0=f'url.{repo.as_uri()}.insteadOf', GIT_CONFIG_VALUE_0=URL)
    def go(*args):
        try:
            return subprocess.check_output(['go', *args], cwd=work, env=env, text=True)
        except subprocess.CalledProcessError as e:
            print(e.output, file=sys.stderr)
            raise

    go('mod', 'init', 'example.org/consumer')
    go('mod', 'edit', '-go=1.23', f'-require={MODULE}@{version}')
    info = json.loads(go('mod', 'download', '-json', f'{MODULE}@{version}'))
    require(info['Origin']['Hash'] == commit and info['Version'] == version, 'Go resolved another revision')
    require(json.loads(go('mod', 'edit', '-json', info['GoMod']))['Module']['Path'] == MODULE,
            'unexpected module path')
    zip_path = Path(info['Zip'])
    with zipfile.ZipFile(zip_path) as z:
        require(max(zip_path.stat().st_size, sum(i.file_size for i in z.infolist())) <= 500 * MIB,
                'module zip exceeds Go limit')
    downloaded = Path(info['Dir'])
    # cmd/go can omit files when forming a module zip. Compare every byte with the candidate tree.
    tree = git(repo, 'ls-tree', '-r', commit + ':go').splitlines()
    actual = sorted(p.relative_to(downloaded).as_posix() for p in downloaded.rglob('*') if p.is_file())
    require(sorted(row.split('\t', 1)[1] for row in tree) == actual, 'module download file list differs from Git')
    for row in tree:
        entry, path = row.split('\t', 1)
        require(entry == '100644 blob ' + git(repo, 'hash-object', '--no-filters', downloaded / path),
                f'module download differs from Git: {path}')
    for name, expected in hashes.items():
        require(hashlib.sha256((downloaded / 'internal/ffi' / name).read_bytes()).hexdigest() == expected,
                f'module download lost or changed {name}')
    # Use the release source's public acceptance cases, not a later checkout or its local replace.
    for name in ('syntra_test.go', 'example_test.go'):
        (work / name).write_bytes(subprocess.check_output(['git', '-C', repo, 'show', f'{commit}:{CONSUMER}{name}']))
    print(go('test', '-mod=readonly', '-count=1', '-v', '.'))
    go('mod', 'vendor')
    for path in ('LICENSE', 'NOTICE', *('internal/ffi/' + archive(a) for a in ARCHES)):
        require((work / 'vendor' / MODULE / path).read_bytes() == (downloaded / path).read_bytes(),
                f'vendor lost or changed {path}')
    env.update(GONOPROXY='none', GOMODCACHE=str(work / 'empty-modules'), GOCACHE=str(work / 'vendor-cache'))
    print(go('test', '-mod=vendor', '-count=1', '-v', '.'))


def publish(repo, sha, version, commit):
    tag = 'go/' + version
    ref = 'refs/tags/' + tag
    wanted = {'tag_name': tag, 'name': tag, 'draft': False,
              'prerelease': '-' in version, 'body': f'Packaged from {URL}/commit/{sha}. Checksums: `{FFI}{MANIFEST}`.'}
    for attempt in range(4):  # Three create attempts, always read back; never PATCH or force-push.
        release = api(f'releases/tags/{quote(tag, safe="")}', missing_ok=True)
        remote = api(f'git/ref/tags/{tag}', missing_ok=True)
        if remote is not None:
            require(remote['ref'] == ref and remote['object']['type'] == 'commit'
                    and remote['object']['sha'] == commit, 'immutable tag conflict')
        if release is not None:
            require(remote is not None and all(release[k] == v for k, v in wanted.items()), 'GitHub Release conflict')
            print(f'Confirmed {tag} -> {commit} (parent {sha})')
            return
        require(attempt < 3, 'publication incomplete; inspect remote state before manual retry')
        if remote is None:
            subprocess.run(['git', '-C', repo, '-c', 'credential.helper=', '-c',
                            'credential.helper=!gh auth git-credential', 'push', URL, f'{commit}:{ref}'], check=False)
        else:
            subprocess.run(['gh', 'api', '--silent', '-X', 'POST', f'repos/{REPO}/releases', '--input', '-'],
                           input=json.dumps({**wanted, 'target_commitish': commit, 'make_latest': 'false'}).encode(), check=False)
        time.sleep(2 ** attempt)


def main(command):
    env = os.environ
    require(env['GITHUB_ACTIONS'] == 'true' and env['GITHUB_REPOSITORY'] == REPO
            and env['GITHUB_REF'] == 'refs/heads/main', 'must run on canonical main')
    root = Path.cwd()
    require(git(root, 'rev-parse', 'HEAD') == oid(env['GITHUB_SHA']), 'unexpected workflow checkout')
    if command == 'identify':
        event = env['GITHUB_EVENT_NAME']
        sha = identify(root, event, env['GITHUB_SHA'] if event == 'push' else env['RELEASE_COMMIT'],
                       json.loads(Path(env['GITHUB_EVENT_PATH']).read_text()))
        if sha:
            output('sha', sha)
            if go_eligible(root, sha):
                output('go_sha', sha)
        return
    artifacts = Path(env['RUNNER_TEMP']) / 'go-native-release'
    if command == 'download':
        download(artifacts, env['GITHUB_RUN_ID'])
        return
    sha = oid(env['RELEASE_COMMIT'])
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        repo = work / 'candidate.git'
        version, commit, hashes = package(root, sha, artifacts, repo)
        if command == 'install':
            arch = env['VERIFY_ARCH']
            require(arch in ARCHES and subprocess.check_output(['go', 'env', 'GOOS', 'GOARCH'], text=True)
                    .splitlines() == ['linux', arch], 'not the native install runner')
            install(repo, work, version, commit, hashes)
            output(arch, commit)
        elif command == 'publish':
            require(commit == env['VERIFIED_AMD64'] == env['VERIFIED_ARM64'], 'not the two tested package commits')
            publish(repo, sha, version, commit)
        else:
            raise ValueError('unknown command')


if __name__ == '__main__':
    main(sys.argv[1])
