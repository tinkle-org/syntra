"""Verify one reviewed release source, then package and publish its Go SDK.

The verifier runs from canonical main, never from the retry input. Both install
runners and the publisher reconstruct the Go child from digest-checked artifacts.
The canonical release tag names the source; the Go module tag names the child.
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
from urllib.request import urlopen
import zipfile


REPO = 'tinkle-org/syntra'
BOT_ID = 41898282
URL = f'https://github.com/{REPO}'
MODULE = f'github.com/{REPO}/go'
FFI = 'go/internal/ffi/'
INCLUDE = 'rust/bridge/ffi/include/'
CONSUMER = 'rust/bridge/go/tests/'
RELEASE_WORKFLOW = '.github/workflows/release.yml'
CRATES = {'syntra-core': 'rust/core', 'syntra-runtime': 'rust/runtime',
          'syntra-net': 'rust/net', 'syntra-ffi': 'rust/bridge/ffi'}
RELEASE_FILES = {
    'Cargo.toml', 'Cargo.lock', 'rust/integration/Cargo.toml',
    'rust/core/fuzz/Cargo.lock', 'rust/runtime/fuzz/Cargo.lock',
    *(f'{path}/{name}' for path in CRATES.values() for name in ('Cargo.toml', 'CHANGELOG.md')),
}
ARCHES = ('amd64', 'arm64')
HEADERS = ('syntra_go.h', 'syntra_managed.h', 'syntra_production.h', 'syntra_recovery.h')
CALLBACK_HEADER = 'syntra_go_callbacks.h'  # Generated from the Rust ABI, not copied from INCLUDE.
# The generator copies these reviewed files from rust/bridge/go without rewriting them.
GO_SOURCES = (
    'client_controls.go', 'gateway.go', 'provider_gateway.go', 'provider_media.go',
    'provider_terminal.go', 'recovery_client.go', 'recovery_host.go', 'routes.go', 'wss.go',
)
MANIFEST = 'release-provenance.json'
BUILDER = '.github/workflows/go-sdk.yml'
ACCEPTANCE = (
    'TestProviderAttemptLimitsValidateAndServeProtectedTCP',
    'TestProviderAuthorizationGroupSnapshot',
    'TestProviderLifecycleBeforeReadyAndWithoutRPC',
    'TestProviderLifecycleJoinsAfterFailedAuthorization',
    'TestProviderTCPEmptyHello',
    'TestProviderContextUsesAcceptedPeerAndVerifiedHandshake',
    'TestProviderGatewayRestartsWithDurableAuthority',
    'TestProviderMaxRequestBudgetAppliesBeforePermit',
    'TestProviderMediaTransferAndAuthority',
    'TestProviderOwnedCloseRetainsOnlyExactLiveReservation',
    'TestProviderSocketClosedDoesNotJoinWorkOrTargetSibling',
    'TestProviderSharedBudgetSocketsAcrossBinds',
    'TestProviderSharedBudgetPerSocketAndRetainedExecution',
    'TestProviderTerminalRequestBudgetBeforePermit',
    'TestProviderTerminalRequestBudgetLeavesOrdinaryAndChecksWrappedMatch',
    'TestProviderTerminalWrapperClassifiesExactPayloadAndScopesOperation',
    'TestProviderTerminalWrapperExpiredClassifierRetainsLease',
    'TestServerWaitDoesNotStopOrJoin',
    'TestTCPRoutesRotateOnConnectionLoss',
    'TestWSAndWSSDoNotSubstituteForNoiseOrEachOther',
    'TestWSSProtectedRPCAndJoinedShutdown',
)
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
    branch = pr['head']['ref']
    return (pr['state'] == 'closed' and pr['merged_at'] and pr['merge_commit_sha'] == sha
            and pr['base']['ref'] == 'main'
            and branch.startswith('release-plz-')
            and all((pr[k]['repo'] or {}).get('full_name') == REPO
                    and pr[k]['repo']['fork'] is False for k in ('base', 'head'))
            and is_bot(pr['user']))


def is_bot(user):
    return user and user['login'] == 'github-actions[bot]' and user['id'] == BOT_ID


def approved(pr):
    """Require a write-capable human's effective approval of the final bot tip before merge."""
    opinions = {}
    page = 1
    while True:
        reviews = api(f'pulls/{pr["number"]}/reviews?per_page=100&page={page}')
        for review in reviews:  # REST returns chronological order, including superseded reviews.
            user = review['user']
            if (user and user['type'] == 'User' and review['state'] in ('APPROVED', 'CHANGES_REQUESTED', 'DISMISSED')
                    and review['submitted_at'] <= pr['merged_at']):
                opinions[user['id']] = review
        if len(reviews) < 100:
            break
        page += 1
    for review in opinions.values():
        if review['state'] == 'APPROVED' and review['commit_id'] == pr['head']['sha']:
            login = quote(review['user']['login'], safe='')
            if api(f'collaborators/{login}/permission')['permission'] in ('admin', 'write'):
                return True
    return False


def identify(repo, event, sha, payload):
    oid(sha)
    require(event in ('push', 'workflow_dispatch'), 'unexpected event')
    require(sha in git(repo, 'rev-list', '--first-parent', 'origin/main').splitlines(),
            'target not on main first-parent history')
    prs = api(f'commits/{sha}/pulls?per_page=100')
    if not any(trusted_pr(pr, sha) for pr in prs):
        require(event == 'push', 'retry is not a merged Syntra release PR')
        print('Not a Syntra release merge; skipping publication.')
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
    require(original['sha'] == head and is_bot(original['author']) and original['committer']['login'] == 'web-flow'
            and original['commit']['verification']['verified'] is True, 'not a signed release bot tip')
    subject = merged['commit']['message'].splitlines()[0]
    require(merged['sha'] == sha and merged['commit']['verification']['verified'] is True
            and merged['committer']['login'] == 'web-flow'
            and subject.endswith(f' (#{pr["number"]})')
            and subject != original['commit']['message'].splitlines()[0], 'not the signed GitHub squash')
    require(original['commit']['tree']['sha'] == git(repo, 'rev-parse', sha + '^{tree}'),
            'squash differs from reviewed tree; keep release PR up to date')
    parent, = parents
    require(git(repo, 'ls-tree', parent, RELEASE_WORKFLOW).startswith('100644 blob '),
            'release predates the shared workflow')
    changes = git(repo, 'diff-tree', '-r', '--no-renames', '-z', '--name-status', parent, sha).split('\0')
    files = changes[1:-1:2]
    require('Cargo.toml' in files and set(files) <= RELEASE_FILES and all(s == 'M' for s in changes[:-1:2])
            and git(repo, 'ls-tree', '-r', '--format=%(objectmode)', sha, '--', *files).splitlines()
            == ['100644'] * len(files), 'release PR must modify only regular version, lock and changelog files')
    version = go_version(workspace_version(repo, sha))
    require_publishable_go_version(version)
    require(version_order(version) > version_order(go_version(workspace_version(repo, parent))),
            'shared version did not increase')
    for name, path in CRATES.items():
        package = tomllib.loads(git(repo, 'show', f'{sha}:{path}/Cargo.toml'))['package']
        require(package['name'] == name and package['version'] == {'workspace': True}
                and package.get('publish', True) in (True, ['crates-io']), f'{name} must publish the shared version')
    require(approved(pr), 'missing pre-merge approval of the final bot tip by a repository writer')
    return pr['number']


def workspace_version(repo, revision):
    return tomllib.loads(git(repo, 'show', f'{revision}:Cargo.toml'))['workspace']['package']['version']


def version_order(version):
    """SemVer precedence on a validated canonical Go version (no build metadata)."""
    core, _, pre = version[1:].partition('-')
    return (tuple(map(int, core.split('.'))), not pre,
            tuple((0, int(x)) if x.isdigit() else (1, x) for x in pre.split('.')))


def require_publishable_go_version(version):
    """Reject the version cached by the public Go proxy even if GitHub has no tag."""
    require(version != 'v1.0.0-rc.8', 'Go v1.0.0-rc.8 is permanently reserved by the public Go proxy')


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
    """Validate the reviewed module tree and assemble a private tag without a checkout."""
    oid(sha)
    subprocess.run(['git', 'init', '-q', '--bare', repo], check=True)
    git(repo, 'fetch', '-q', '--no-tags', str(source.resolve()), sha)
    release_version = workspace_version(repo, sha)
    version = go_version(release_version)
    tag = 'go/' + version
    sdk = f'{sha}:go'
    headers = (*HEADERS, CALLBACK_HEADER)
    sources = {'LICENSE', 'NOTICE', 'README.md', 'go.mod', 'syntra_gen.go', *GO_SOURCES,
               *('internal/ffi/' + h for h in headers)}
    expected = {'040000 internal', '040000 internal/ffi', *('100644 ' + path for path in sources)}
    entries = set(git(repo, 'ls-tree', '-rtz', '--format=%(objectmode) %(path)', sdk).split('\0')[:-1])
    require(entries == expected, f'unexpected go tree entries: {sorted(entries ^ expected)}')
    for name in GO_SOURCES:
        path = 'rust/bridge/go/' + name
        blob = git(repo, 'rev-parse', f'{sdk}/{name}')
        require(git(repo, 'ls-tree', sha, '--', path) == f'100644 blob {blob}\t{path}',
                f'missing or conflicting canonical Go source: {path}')
    git(repo, 'read-tree', sha)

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
    for name in headers:
        blob = git(repo, 'rev-parse', f'{sdk}/internal/ffi/{name}')
        if name in HEADERS:
            path = INCLUDE + name
            require(git(repo, 'ls-tree', sha, path) == f'100644 blob {blob}\t{path}',
                    f'missing or conflicting canonical header: {path}')
        header = subprocess.check_output(['git', '-C', repo, 'cat-file', 'blob', blob])
        hashes[name] = hashlib.sha256(header).hexdigest()
        if name == 'syntra_production.h':
            definitions = re.findall(rb'^#define SYNTRA_ABI_VERSION ([0-9]+)u$', header, re.M)
            require(len(definitions) == 1, 'missing or ambiguous SYNTRA_ABI_VERSION')
            abi_version = int(definitions[0])

    # Local reusable workflows come from the caller's revision (HEAD), which
    # on manual dispatch need not equal the revision the native jobs built.
    provenance = {'source': f'{URL}/commit/{sha}', 'tag': tag,
                  'workspace_version': release_version, 'abi_version': abi_version,
                  'builder': {'path': BUILDER, 'git_blob': oid(git(source, 'rev-parse', 'HEAD:' + BUILDER))},
                  'artifacts': {archive(a): f'go-native-{a}' for a in ARCHES}, 'sha256': hashes}
    files[MANIFEST] = (json.dumps(provenance, sort_keys=True, indent=2) + '\n').encode()
    for name, data in files.items():
        path = FFI + name
        blob = git(repo, 'hash-object', '-w', '--stdin', input=data)
        git(repo, 'update-index', '--add', '--cacheinfo', f'100644,{blob},{path}')
    tree = git(repo, 'write-tree')
    changes = git(repo, 'diff-tree', '--no-renames', '-r', '--name-status', sha, tree).splitlines()
    require(set(changes) == {'A\t' + FFI + n for n in files}, 'unexpected package diff')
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
    consumer_tree = commit + ':' + CONSUMER.rstrip('/')
    tests = {n for n in git(repo, 'ls-tree', '-z', '--name-only', consumer_tree).split('\0') if n.endswith('_test.go')}
    require({'syntra_test.go', 'example_test.go'} <= tests, 'missing public acceptance tests')
    for name in sorted(tests):
        require(re.fullmatch(r'[A-Za-z0-9_]+_test\.go', name) and
                git(repo, 'ls-tree', consumer_tree, name).startswith('100644 blob '), 'invalid consumer test file')
        (work / name).write_bytes(subprocess.check_output(['git', '-C', repo, 'show', f'{commit}:{CONSUMER}{name}']))
    def acceptance(mode):
        result = go('test', f'-mod={mode}', '-count=1', '-v', '.')
        print(result, file=sys.stderr)
        passed = set(re.findall(r'^--- PASS: (Test\w+) \(', result, re.M))
        missing = sorted(set(ACCEPTANCE) - passed)
        require(not missing, f'acceptance did not pass in -mod={mode}: {missing}')

    acceptance('readonly')
    go('mod', 'vendor')
    for path in ('LICENSE', 'NOTICE', *('internal/ffi/' + archive(a) for a in ARCHES)):
        require((work / 'vendor' / MODULE / path).read_bytes() == (downloaded / path).read_bytes(),
                f'vendor lost or changed {path}')
    env.update(GONOPROXY='none', GOMODCACHE=str(work / 'empty-modules'), GOCACHE=str(work / 'vendor-cache'))
    acceptance('vendor')


def confirm_cargo(repo, sha, version):
    """A successful release-plz invocation can be a no-op; verify its outputs."""
    tags = {name: f'refs/tags/{name}-{version}' for name in CRATES}
    refs = dict(line.split('\t', 1)[::-1] for line in git(
        repo, 'ls-remote', URL, *(ref + suffix for ref in tags.values() for suffix in ('', '^{}'))).splitlines())
    for name, ref in tags.items():
        require(ref in refs and refs.get(ref + '^{}', refs[ref]) == sha, f'missing or conflicting Cargo tag: {ref}')
        # crates.io's public sparse index; the tag is not proof of registry availability.
        with urlopen(f'https://index.crates.io/sy/nt/{name}', timeout=15) as index:
            matches = [row for line in index if (row := json.loads(line))['vers'] == version[1:]]
        require(len(matches) == 1 and matches[0]['name'] == name and matches[0]['yanked'] is False,
                f'Cargo registry is missing a usable {name} {version}')


def publication_state(sha, version, commit):
    """Check the existing GitHub state without writing, including partial retries."""
    tag = 'go/' + version
    notes = ', '.join(f'[{name}]({URL}/blob/{sha}/{path}/CHANGELOG.md)' for name, path in CRATES.items())
    wanted = {'tag_name': version, 'name': f'Syntra {version}', 'draft': False, 'prerelease': '-' in version,
              'body': f'Source: {URL}/commit/{sha}\n\nRust changelogs: {notes}.\n\n'
                      f'Go module: `{MODULE}@{version}` ([{tag}]({URL}/tree/{commit}/go)). '
                      f'Checksums: `{FFI}{MANIFEST}`.'}
    release = api(f'releases/tags/{version}', missing_ok=True)
    missing = []
    for name, target in ((tag, commit), (version, sha)):
        ref = 'refs/tags/' + name
        remote = api(f'git/ref/tags/{name}', missing_ok=True)
        if remote is None:
            missing.append(f'{target}:{ref}')
        else:
            require(remote['ref'] == ref and remote['object']['type'] == 'commit'
                    and remote['object']['sha'] == target, f'immutable tag conflict: {name}')
    if release is not None:
        require(not missing and all(release[k] == v for k, v in wanted.items()), 'GitHub Release conflict')
    return wanted, missing, release is not None


def publish(repo, sha, version, commit):
    require_publishable_go_version(version)
    confirm_cargo(repo, sha, version)
    tag = 'go/' + version
    for attempt in range(4):  # Three create attempts, always read back; never PATCH or force-push.
        wanted, missing, complete = publication_state(sha, version, commit)
        if complete:
            print(f'Confirmed {version} -> {sha} and {tag} -> {commit}')
            return
        require(attempt < 3, 'publication incomplete; inspect remote state before manual retry')
        if missing:
            subprocess.run(['git', '-C', repo, '-c', 'credential.helper=', '-c',
                            'credential.helper=!gh auth git-credential', 'push', '--atomic', URL, *missing], check=False)
        else:
            subprocess.run(['gh', 'api', '--silent', '-X', 'POST', f'repos/{REPO}/releases', '--input', '-'],
                           input=json.dumps({**wanted, 'target_commitish': sha, 'make_latest': 'false'}).encode(), check=False)
        time.sleep(2 ** attempt)


def main(command):
    env = os.environ
    require(env['GITHUB_ACTIONS'] == 'true' and env['GITHUB_REPOSITORY'] == REPO
            and env['GITHUB_REF'] == 'refs/heads/main', 'must run on canonical main')
    root = Path.cwd()
    require(git(root, 'rev-parse', 'HEAD') == oid(env['GITHUB_SHA']), 'unexpected workflow checkout')
    if command == 'identify':
        event = env['GITHUB_EVENT_NAME']
        sha = env['GITHUB_SHA'] if event == 'push' else env['RELEASE_COMMIT']
        pr = identify(root, event, sha, json.loads(Path(env['GITHUB_EVENT_PATH']).read_text()))
        if pr is not None:
            output('sha', sha)
        return
    artifacts = Path(env['RUNNER_TEMP']) / 'go-native-release'
    if command == 'download':
        download(artifacts, env['GITHUB_RUN_ID'])
        return
    sha = oid(env['RELEASE_COMMIT'])
    if command == 'preflight':
        version = go_version(workspace_version(root, sha))
        require_publishable_go_version(version)
        publication_state(sha, version, oid(env['VERIFIED_PACKAGE']))
        return
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        repo = work / 'candidate.git'
        version, commit, hashes = package(root, sha, artifacts, repo)
        if command == 'install':
            arch = env['VERIFY_ARCH']
            require(arch in ARCHES and subprocess.check_output(['go', 'env', 'GOOS', 'GOARCH'], text=True)
                    .splitlines() == ['linux', arch], 'not the native install runner')
            install(repo, work, version, commit, hashes)
            print(commit)  # Only stdout from the offline install container. The host owns GITHUB_OUTPUT.
        elif command == 'publish':
            require(commit == env['VERIFIED_AMD64'] == env['VERIFIED_ARM64'], 'not the two tested package commits')
            publish(repo, sha, version, commit)
        else:
            raise ValueError('unknown command')


if __name__ == '__main__':
    main(sys.argv[1])
