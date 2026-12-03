"""Offline release regression tests. Every Git write is in a temporary fixture."""

import copy
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import call, patch
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import go_release as r


# Keep the fixture's distribution contract independent of the packager's allowlist.
GO_SOURCES = (
    'client_controls.go', 'gateway.go', 'provider_gateway.go', 'provider_media.go',
    'provider_terminal.go', 'recovery_client.go', 'recovery_host.go', 'routes.go', 'wss.go',
)
CALLBACK_HEADER = 'syntra_go_callbacks.h'


def pack_artifact(names, raw):
    out = io.BytesIO()
    with zipfile.ZipFile(out, 'w') as z:
        for name in names:
            z.writestr(name, raw)
    data = out.getvalue()
    return data, 'sha256:' + hashlib.sha256(data).hexdigest()


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.work = Path(self.tmp.name)
        self.source = self.work / 'reviewed'
        self.artifacts = self.work / 'artifacts'
        self.artifacts.mkdir()
        r.git(self.work, 'init', '-q', '-b', 'main', str(self.source))
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.8"\n')
        self.write(r.RELEASE_WORKFLOW, '# shared release workflow\n')
        for name, path in r.CRATES.items():
            registry = 'publish = ["crates-io"]\n' if name == 'syntra-net' else ''
            self.write(f'{path}/Cargo.toml', f'[package]\nname = "{name}"\nversion.workspace = true\n{registry}')
            self.write(f'{path}/CHANGELOG.md', '# Changelog\n')
        self.write('Cargo.lock', '# Workspace lock\n')
        self.write(r.BUILDER, '# fixture builder\n')
        self.write('go/go.mod', 'module github.com/tinkle-org/syntra/go\n\ngo 1.23\n')
        self.write('go/syntra_gen.go', 'package syntra\n')
        self.write('go/LICENSE', 'fixture license\n')
        self.write('go/NOTICE', 'fixture notice\n')
        self.write('go/README.md', 'fixture guide\n')
        for name in GO_SOURCES:
            data = f'package syntra\n\n// {name}\n'
            self.write('rust/bridge/go/' + name, data)
            self.write('go/' + name, data)
        for header in r.HEADERS:
            data = '#define SYNTRA_ABI_VERSION 17u\n' if header == 'syntra_production.h' else f'/* {header} */\n'
            self.write(r.INCLUDE + header, data)
            self.write(r.FFI + header, data)
        self.write(r.FFI + CALLBACK_HEADER, '/* generated from Rust ABI */\n')
        for arch in r.ARCHES:
            (self.artifacts / r.archive(arch)).write_bytes(b'!<arch>\n' + arch.encode())
        self.base = self.commit('base')
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.9"\n')
        self.write('rust/bridge/ffi/CHANGELOG.md', '# Changelog\n\n## 1.0.0-rc.9\n')
        self.sha = self.commit('chore: release v1.0.0-rc.9 (#52)')
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.sha)
        self.payload = {'before': self.base, 'after': self.sha, 'forced': False}
        repo = {'full_name': r.REPO, 'fork': False}
        self.pr = {'number': 52, 'state': 'closed', 'merged_at': '2026-12-02T12:00:00Z', 'merge_commit_sha': self.sha,
                   'user': {'login': 'github-actions[bot]', 'id': 41898282},
                   'base': {'ref': 'main', 'repo': repo.copy()},
                   'head': {'ref': 'release-plz-2026-11-28', 'repo': repo.copy(), 'sha': 'b' * 40}}
        self.merged = {'sha': self.sha, 'committer': {'login': 'web-flow'}, 'commit': {
             'verification': {'verified': True}, 'message': 'chore: release v1.0.0-rc.9 (#52)'}}
        self.tip = {'sha': self.pr['head']['sha'], 'author': self.pr['user'].copy(), 'committer': {'login': 'web-flow'},
                    'commit': {'verification': {'verified': True}, 'message': 'release bump',
                               'tree': {'sha': r.git(self.source, 'rev-parse', self.sha + '^{tree}')}}}
        self.review = {'state': 'APPROVED', 'commit_id': self.pr['head']['sha'],
                       'submitted_at': '2026-12-02T11:59:59Z', 'user': {'login': 'alice', 'id': 42, 'type': 'User'}}

    def write(self, path, data):
        path = self.source / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)

    def commit(self, message):
        r.git(self.source, 'add', '.')
        r.git(self.source, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.org',
              '-c', 'commit.gpgsign=false', 'commit', '-qm', message, '--allow-empty')
        return r.git(self.source, 'rev-parse', 'HEAD')

    def identify(self, prs, event='push', original='release bump', reviews=None, permission='write'):
        self.tip['commit']['message'] = original
        with patch.object(r, 'api', side_effect=[prs, self.merged, self.tip,
                          [self.review] if reviews is None else reviews, {'permission': permission}]):
            return r.identify(self.source, event, self.sha, self.payload)

    def release(self, parent, changes):
        r.git(self.source, 'switch', '-q', '--detach', parent)
        for path, data in changes.items():
            self.write(path, data)
        self.sha = self.commit('chore: release (#52)')
        self.payload.update(before=parent, after=self.sha)
        self.merged['sha'] = self.pr['merge_commit_sha'] = self.sha
        self.tip['commit']['tree']['sha'] = r.git(self.source, 'rev-parse', self.sha + '^{tree}')
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.sha)

    def test_merge_and_retry_require_exact_same_repo_bot_pr(self):
        # A later commit on main is *not* the revision a dispatch is releasing.
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.commit('later main'))
        for event in ('push', 'workflow_dispatch'):
            self.assertEqual(self.identify([self.pr], event), self.pr['number'])
        self.assertIsNone(self.identify([]))
        for path, rejected in [('head.ref', 'feature/release'),
                               ('head.ref', 'release-please--branches--main--components--go-sdk-source'),
                               ('head.repo.full_name', 'elsewhere/syntra'),
                               ('head.repo.fork', True), ('head.repo', None), ('base.ref', 'other'),
                               ('base.repo.full_name', 'other/repo'), ('user.login', 'alice'), ('user.id', 1),
                               ('merge_commit_sha', self.base), ('merged_at', None), ('state', 'open')]:
            with self.subTest(path=path):
                pr = copy.deepcopy(self.pr)
                obj = pr
                *parents, key = path.split('.')
                for k in parents:
                    obj = obj[k]
                obj[key] = rejected
                self.assertIsNone(self.identify([pr]))
                with self.assertRaises(ValueError):
                    self.identify([pr], 'workflow_dispatch')

    def test_refuse_rebase_unsigned_merge_ambiguous_and_off_main(self):
        self.tip['author']['login'] = 'maintainer'
        with self.assertRaisesRegex(ValueError, 'signed release bot tip'):
            self.identify([self.pr])
        self.tip['author']['login'] = 'github-actions[bot]'
        self.tip['committer']['login'] = 'maintainer'
        with self.assertRaisesRegex(ValueError, 'signed release bot tip'):
            self.identify([self.pr])
        self.tip['committer']['login'] = 'web-flow'
        with self.assertRaisesRegex(ValueError, 'signed GitHub squash'):
            self.identify([self.pr], original=self.merged['commit']['message'])
        with self.assertRaisesRegex(ValueError, 'ambiguous'):
            self.identify([self.pr, self.pr])
        self.merged['commit']['verification']['verified'] = False
        with self.assertRaisesRegex(ValueError, 'signed GitHub squash'):
            self.identify([self.pr])
        self.payload['before'] = '0' * 40
        with self.assertRaisesRegex(ValueError, 'original squash push'):
            self.identify([self.pr])
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.base)
        with self.assertRaisesRegex(ValueError, 'first-parent'):
            self.identify([self.pr], 'workflow_dispatch')
        self.sha = 'main^{commit}'
        with self.assertRaisesRegex(ValueError, 'full lowercase'):
            self.identify([self.pr], 'workflow_dispatch')

    def test_even_a_trusted_associated_pr_cannot_publish_a_two_parent_commit(self):
        tree = r.git(self.source, 'rev-parse', self.sha + '^{tree}')
        self.sha = r.git(self.source, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.org',
                         'commit-tree', tree, '-p', self.sha, '-p', self.base, '-m', 'merge (#52)')
        self.pr['merge_commit_sha'] = self.sha
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.sha)
        with self.assertRaisesRegex(ValueError, 'single-parent'):
            self.identify([self.pr], 'workflow_dispatch')

    def test_only_canonical_go_versions(self):
        for good in ('0.0.0', '1.0.0-rc.7', '0.12.456-a-b.123.01a', '1.0.0'):
            self.assertEqual(r.go_version(good), 'v' + good)
        for bad in ('2.0.0', '01.1.0', '1.01.0', '1.0', 'v1.0.0', '1.0.0-01', '1.0.0+meta',
                    '1.0.0-a..b', '1.0.0\nfoo=bar', '$(id)', '1.2.3-'):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                r.go_version(bad)

    def test_retries_cannot_promote_rust_only_history(self):
        (self.source / r.RELEASE_WORKFLOW).unlink()
        parent = self.commit('historical parent')
        self.release(parent, {'Cargo.toml': '[workspace.package]\nversion = "1.0.0-rc.10"\n'})
        with self.assertRaisesRegex(ValueError, 'predates the shared workflow'):
            self.identify([self.pr], 'workflow_dispatch')

    def test_requires_current_premerge_human_approval_of_exact_tree(self):
        for reviews in ([], [{**self.review, 'commit_id': self.base}],
                        [{**self.review, 'submitted_at': '2026-12-02T13:00:00Z'}],
                        [{**self.review, 'user': {**self.review['user'], 'type': 'Bot'}}],
                        [self.review, {**self.review, 'state': 'CHANGES_REQUESTED'}],
                        [{**self.review, 'state': 'DISMISSED'}]):
            with self.subTest(reviews=reviews), self.assertRaisesRegex(ValueError, 'approval'):
                self.identify([self.pr], 'workflow_dispatch', reviews=reviews)
        with self.assertRaisesRegex(ValueError, 'approval'):
            self.identify([self.pr], permission='read')
        self.tip['commit']['tree']['sha'] = '0' * 40
        with self.assertRaisesRegex(ValueError, 'reviewed tree'):
            self.identify([self.pr])

    def test_rejects_mixed_changes_version_decrease_and_divergent_crate(self):
        bump = {'Cargo.toml': '[workspace.package]\nversion = "1.0.0-rc.10"\n'}
        parent = self.sha
        for changes, error in [({'Cargo.lock': '# Locks only'}, 'must modify only'),
                               ({**bump, 'go/syntra_gen.go': 'mixed release'}, 'must modify only'),
                               ({**bump, 'rust/net/Cargo.toml': '[package]\nname = "syntra-net"\nversion = "1.0.0-rc.9"\n'},
                                'syntra-net must publish the shared version'),
                               ({'Cargo.toml': '[workspace.package]\nversion = "1.0.0-rc.7"\n'}, 'did not increase')]:
            with self.subTest(changes=changes):
                self.release(parent, changes)
                with self.assertRaisesRegex(ValueError, error):
                    self.identify([self.pr], 'workflow_dispatch')

    def test_cached_go_rc8_cannot_pass_admission_or_publish(self):
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.7"\n')
        parent = self.commit('previous Go release')
        self.release(parent, {'Cargo.toml': '[workspace.package]\nversion = "1.0.0-rc.8"\n'})
        for event in ('push', 'workflow_dispatch'):
            with self.subTest(event=event), self.assertRaisesRegex(ValueError, 'permanently reserved'):
                self.identify([self.pr], event)

        version, child, _ = self.package()  # Scratch assembly is still generic.
        self.assertEqual(version, 'v1.0.0-rc.8')
        with patch.object(r, 'api') as api, patch.object(r, 'confirm_cargo') as cargo, patch.object(subprocess, 'run') as run:
            with self.assertRaisesRegex(ValueError, 'permanently reserved'):
                r.publish(self.work / 'candidate.git', self.sha, version, child)
            api.assert_not_called()
            cargo.assert_not_called()
            run.assert_not_called()

    @unittest.skipUnless(shutil.which('gh'), 'needs GitHub CLI')
    def test_real_gh_include_with_piped_actions_environment(self):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(int(self.path[1:]))
                self.send_header('Content-Type', 'application/json')
                self.end_headers()
                self.wfile.write(b'{"message":"fixture"}')

            def log_message(self, format, *args):
                pass

        with HTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                env = {'PATH': os.environ['PATH'], 'HOME': str(self.work), 'GH_TOKEN': 'fixture', 'CI': 'true',
                       'GITHUB_ACTIONS': 'true', 'GH_NO_UPDATE_NOTIFIER': '1', 'LC_ALL': 'C'}
                with patch.dict(os.environ, env, clear=True), patch.object(r, 'API', f'http://127.0.0.1:{server.server_port}'):
                    self.assertEqual(r.api('200'), {'message': 'fixture'})
                    self.assertIsNone(r.api('404', missing_ok=True))
                    with self.assertRaises(RuntimeError):
                        r.api('403', missing_ok=True)
            finally:
                server.shutdown()
                thread.join()

    def test_actions_digest_and_exact_artifact_member(self):
        name = r.archive('amd64')
        raw = (self.artifacts / name).read_bytes()
        data, digest = pack_artifact([name], raw)
        self.assertEqual(r.unpack(data, digest, name), raw)
        for args in ((data, ''), pack_artifact([name, 'extra'], raw), pack_artifact(['../' + name], raw),
                     pack_artifact([r.archive('arm64')], raw), pack_artifact([name], b'wrong file contents')):
            with self.assertRaises(ValueError):
                r.unpack(*args, name)

    def package(self, directory='candidate.git'):
        return r.package(self.source, self.sha, self.artifacts, self.work / directory)

    def test_download_extracts_both_archives_from_this_run(self):
        responses, archives, expected = [], [], {}
        for arch, artifact_id in (('amd64', 1234), ('arm64', 5678)):
            name = f'libsyntra_linux_{arch}.a'
            raw = (self.artifacts / name).read_bytes()
            data, digest = pack_artifact([name], raw)
            responses.append({'total_count': 1, 'artifacts': [{
                'name': f'go-native-{arch}', 'expired': False, 'id': artifact_id,
                'size_in_bytes': len(data), 'digest': digest,
            }]})
            archives.append(data)
            expected[name] = raw

        dest = self.work / 'downloads'
        with patch.object(r, 'api', side_effect=responses) as api, \
                patch.object(subprocess, 'check_output', side_effect=archives) as binary:
            r.download(dest, '4242')
        self.assertEqual(api.call_args_list, [
            call('actions/runs/4242/artifacts?name=go-native-amd64'),
            call('actions/runs/4242/artifacts?name=go-native-arm64'),
        ])
        self.assertEqual(binary.call_args_list, [
            call(['gh', 'api', f'repos/{r.REPO}/actions/artifacts/1234/zip']),
            call(['gh', 'api', f'repos/{r.REPO}/actions/artifacts/5678/zip']),
        ])
        self.assertEqual({path.name: path.read_bytes() for path in dest.iterdir()}, expected)

    def test_download_selects_only_exact_unexpired_names_from_this_run(self):
        for count, name, expired in ((0, '', False), (2, 'go-native-amd64', False),
                                     (1, 'go-native-arm64', False), (1, 'go-native-amd64', True)):
            with self.subTest(count=count, name=name, expired=expired), tempfile.TemporaryDirectory() as t:
                result = {'total_count': count, 'artifacts': [{'name': name, 'expired': expired,
                          'id': 1234, 'size_in_bytes': 12}]}
                with patch.object(r, 'api', return_value=result) as api, \
                        patch.object(subprocess, 'check_output') as binary, self.assertRaises(ValueError):
                    r.download(Path(t) / 'downloads', '4242')
                api.assert_called_once_with('actions/runs/4242/artifacts?name=go-native-amd64')
                binary.assert_not_called()

    def test_v0_and_manual_retry_from_newer_workflow(self):
        self.write('Cargo.toml', '[workspace.package]\nversion = "0.10.1"\n')
        self.sha = self.commit('old release')
        self.write('Cargo.toml', '[workspace.package]\nversion = "0.11.0"\n')
        self.write('go/syntra_gen.go', 'newer source must not ship\n')
        self.write(r.BUILDER, '# newer workflow\n')
        self.commit('main has moved on')
        v, c, hashes = self.package()
        self.assertEqual(v, 'v0.10.1')
        self.assertIn('syntra_go.h', hashes)
        self.assertEqual(r.git(self.work / 'candidate.git', 'show', f'{c}:go/syntra_gen.go'), 'package syntra')
        manifest = json.loads(r.git(self.work / 'candidate.git', 'show', f'{c}:{r.FFI}{r.MANIFEST}'))
        self.assertEqual(manifest['builder']['git_blob'], r.git(self.source, 'rev-parse', 'HEAD:' + r.BUILDER))

    def test_exact_deterministic_child_with_only_allowlisted_blobs(self):
        v, c, hashes = self.package()
        # Even a retry from a different HEAD/worktree uses only the original source and verified inputs.
        self.write('go/syntra_gen.go', 'newer source')
        self.write('rust/bridge/go/gateway.go', 'newer canonical source')
        later = self.commit('main moved; builder unchanged')
        self.write('go/untracked.key', 'junk')
        self.write(r.FFI + r.archive('amd64'), 'untracked native bytes')
        self.write(r.INCLUDE + r.HEADERS[0], 'wrong')
        self.assertEqual(self.package('again.git'), (v, c, hashes))
        repo = self.work / 'candidate.git'
        self.assertEqual(r.git(repo, 'rev-parse', 'refs/tags/go/' + v), c)
        self.assertEqual(r.git(repo, 'show', '-s', '--format=%P', c), self.sha)
        added = {*map(r.archive, r.ARCHES), r.MANIFEST}
        self.assertEqual(set(hashes), added | set(r.HEADERS) | {CALLBACK_HEADER})
        changes = r.git(repo, 'diff', '--no-renames', '--name-status', self.sha, c).splitlines()
        self.assertEqual(set(changes), {'A\t' + r.FFI + f for f in added})
        for arch in r.ARCHES:
            name = r.archive(arch)
            self.assertEqual(hashes[name], hashlib.sha256((self.artifacts / name).read_bytes()).hexdigest())
        callback = (self.source / r.FFI / CALLBACK_HEADER).read_bytes()
        self.assertEqual(hashes[CALLBACK_HEADER], hashlib.sha256(callback).hexdigest())
        manifest = json.loads(r.git(repo, 'show', f'{c}:{r.FFI}{r.MANIFEST}'))
        self.assertEqual(manifest['source'], f'{r.URL}/commit/{self.sha}')
        self.assertEqual(manifest['workspace_version'], '1.0.0-rc.9')
        self.assertEqual(manifest['abi_version'], 17)
        self.assertEqual(manifest['tag'], 'go/v1.0.0-rc.9')
        self.assertEqual(manifest['sha256'], {k: v for k, v in hashes.items() if k != r.MANIFEST})
        (self.artifacts / r.archive('arm64')).write_bytes(b'!<arch>\nchanged rebuild')
        _, changed, _ = self.package('changed.git')
        self.assertNotEqual(changed, c)
        self.assertTrue((self.source / 'go/go.mod').exists())
        self.assertEqual(r.git(self.source, 'rev-parse', 'main'), later)
        self.assertEqual(r.git(self.source, 'tag', '-l'), '')

    def test_header_conflict(self):
        header = r.FFI + r.HEADERS[0]
        self.write(header, 'conflicting header')
        self.sha = self.commit('conflict fixture')
        with self.assertRaisesRegex(ValueError, 'conflicting canonical header'):
            self.package()

    def test_package_requires_ordinary_go_and_headers_in_module(self):
        release = self.sha
        for path in ('go/wss.go', r.FFI + CALLBACK_HEADER, r.FFI + 'syntra_go.h'):
            with self.subTest(path=path):
                r.git(self.source, 'switch', '-q', '--detach', release)
                (self.source / path).unlink()
                self.sha = self.commit('missing module file')
                with self.assertRaisesRegex(ValueError, 'unexpected go tree entries'):
                    self.package(f'missing-{Path(path).name}.git')

    def test_shipped_go_source_requires_same_regular_canonical_blob(self):
        path = self.source / 'rust/bridge/go/provider_gateway.go'
        release = self.sha
        for state in ('missing', 'different bytes', 'symlink'):
            with self.subTest(state=state):
                r.git(self.source, 'switch', '-q', '--detach', release)
                data = path.read_bytes()
                path.unlink()
                if state == 'different bytes':
                    path.write_bytes(data + b'\n')
                elif state == 'symlink':
                    path.symlink_to('../../../go/provider_gateway.go')
                self.sha = self.commit('invalid canonical Go source')
                with self.assertRaisesRegex(ValueError, 'canonical Go source: .*provider_gateway.go'):
                    self.package(f'{state}.git')

    def test_vendored_header_cannot_substitute_for_missing_canonical_go_header(self):
        (self.source / (r.INCLUDE + 'syntra_go.h')).unlink()
        self.sha = self.commit('missing native header')
        with self.assertRaisesRegex(ValueError, 'missing or conflicting canonical header: .*syntra_go.h'):
            self.package()

    def test_package_refuses_unexpected_sources_and_preexisting_package_files(self):
        self.write(r.INCLUDE + 'syntra_gateway.h', 'must not ship')  # Even a matching native header is not authorized.
        self.write('rust/bridge/go/extra.go', 'package syntra\n')
        for i, path in enumerate(('go/CHANGELOG.md', 'go/extra.go', 'go/gateway_gen.go', r.FFI + 'syntra_gateway.h',
                                  r.FFI + r.archive('arm64'), r.FFI + r.MANIFEST, r.FFI + 'extra.h')):
            with self.subTest(path=path):
                self.write(path, 'package syntra\n' if path == 'go/extra.go' else 'must not ship')
                self.sha = self.commit('conflicting file')
                with self.assertRaisesRegex(ValueError, 'unexpected go tree entries'):
                    self.package(f'conflict-{i}.git')
                (self.source / path).unlink()

    def test_package_refuses_symlink_in_place_of_generated_file(self):
        path = self.source / 'go/NOTICE'
        path.unlink()
        path.symlink_to('LICENSE')
        self.sha = self.commit('symlink in reviewed module')
        with self.assertRaisesRegex(ValueError, 'unexpected go tree entries.*120000 NOTICE'):
            self.package()

    def test_package_requires_exact_regular_native_inputs(self):
        extra = self.artifacts / 'extra'
        extra.write_bytes(b'not a release input')
        with self.assertRaisesRegex(ValueError, 'exactly the two'):
            self.package()
        extra.unlink()
        arm = self.artifacts / r.archive('arm64')
        arm.unlink()
        with self.assertRaisesRegex(ValueError, 'exactly the two'):
            self.package('missing.git')
        arm.symlink_to(r.archive('amd64'))
        with self.assertRaisesRegex(ValueError, 'invalid native archive'):
            self.package('symlink.git')

    @unittest.skipUnless(shutil.which('go'), 'needs Go')
    def test_installer_rejects_module_files_filtered_out_by_go(self):
        # Hand-roll a bad candidate: the packager itself rejects this extra go.mod.
        self.write('go/fixture/go.mod', 'module example.org/nested\n')
        c = self.commit('cmd/go omits nested modules from its zip')
        v = 'v1.0.0-rc.7'
        r.git(self.source, 'update-ref', 'refs/tags/go/' + v, c)
        consumer = self.work / 'consumer'
        consumer.mkdir()
        with self.assertRaisesRegex(ValueError, 'module download file list differs from Git'):
            r.install(self.source, consumer, v, c, {})

    @unittest.skipUnless(shutil.which('go') and shutil.which('cc') and shutil.which('ar'), 'needs Go, cc and ar')
    def test_clean_download_link_and_execute_from_private_tag(self):
        # A host-native C library stands in for Rust; this tests shipping/linking, not the Syntra ABI.
        lib = self.artifacts / r.archive('amd64')
        lib.unlink()
        obj = self.work / 'fixture.o'
        subprocess.run(['cc', '-x', 'c', '-c', '-', '-o', obj], input=b'int probe(void) {return 42;}', check=True)
        subprocess.run(['ar', 'rcs', lib, obj], check=True)
        # Like the generated facade, import no internal Go package: embed keeps its link inputs in vendor.
        self.write('go/syntra_gen.go', 'package syntra\nimport "embed"\n'
                   '//go:embed internal/ffi/*.h internal/ffi/libsyntra_linux_*.a\nvar _ embed.FS\n')
        gateway = ('package syntra\n// #cgo LDFLAGS: ${SRCDIR}/internal/ffi/' + lib.name +
                   '\n// #include "internal/ffi/syntra_go.h"\n// #include "internal/ffi/syntra_go_callbacks.h"\n'
                   '// int probe(void);\nimport "C"\nfunc Probe() int {return int(C.probe())}\n')
        self.write('rust/bridge/go/gateway.go', gateway)
        self.write('go/gateway.go', gateway)
        tests = r.CONSUMER
        probe = (f'package syntra_test\nimport ("testing"; "{r.MODULE}")\n'
                 'func TestPackaged(t *testing.T) {if syntra.Probe() != 42 {t.Fatal("wrong library")}}\n')
        self.write(tests + 'syntra_test.go', probe)
        self.write(tests + 'example_test.go', f'package syntra_test\nimport ("fmt"; "{r.MODULE}")\n'
                   'func Example() { fmt.Println(syntra.Probe())\n// Output: 42\n}\n')
        self.write(tests + 'gateway_test.go', 'package syntra_test\nimport "testing"\nfunc TestGateway(t *testing.T) {}\n')
        wss = 'package syntra_test\nimport "testing"\nfunc TestWSSProtectedRPCAndJoinedShutdown(t *testing.T) {%s}\n'
        gated = ''.join(f'func {name}(t *testing.T) {{}}\n' for name in r.ACCEPTANCE
                        if name != 'TestWSSProtectedRPCAndJoinedShutdown')
        self.write(tests + 'wss_test.go', (wss % '') + gated)
        self.sha = self.commit('cgo consumer fixture')
        v, c, hashes = self.package()
        consumer = self.work / 'consumer'
        consumer.mkdir()
        self.write(r.CONSUMER + 'syntra_test.go', 'wrong source revision')
        with patch('builtins.print') as log:
            r.install(self.work / 'candidate.git', consumer, v, c, hashes)
        self.assertEqual(len(log.call_args_list), 2)  # Download and isolated vendor build both executed the cases.
        for call in log.call_args_list:
            self.assertIn('--- PASS: TestPackaged', call.args[0])
            self.assertIn('--- PASS: Example', call.args[0])
            self.assertIn('--- PASS: TestGateway', call.args[0])
            self.assertIn('--- PASS: TestWSSProtectedRPCAndJoinedShutdown', call.args[0])

        self.write(tests + 'syntra_test.go', probe)
        self.write(tests + 'wss_test.go', (wss % 't.Skip("not exercised")') + gated)
        self.sha = self.commit('skipped WSS acceptance test')
        v, c, hashes = self.package('skipped-wss.git')
        consumer = self.work / 'skipped-wss'
        consumer.mkdir()
        with patch('builtins.print'), self.assertRaisesRegex(ValueError, 'did not pass.*WSS'):
            r.install(self.work / 'skipped-wss.git', consumer, v, c, hashes)

    def test_create_readback_conflicts_and_bounded_partial_recovery(self):
        # Fake only the GitHub service; never pass a GitHub URL to git push.
        remote = self.work / 'origin.git'
        r.git(self.work, 'init', '-q', '--bare', str(remote))
        v, c, _ = self.package()
        tag = 'go/' + v
        repo = self.work / 'candidate.git'
        release = None
        fail_post = True
        posts = []
        real_run = subprocess.run

        def api(path, *, missing_ok):
            if path == 'releases/tags/' + v:
                return release
            self.assertIn(path, ['git/ref/tags/' + t for t in (tag, v)])
            ref = 'refs/tags/' + path.removeprefix('git/ref/tags/')
            sha = r.git(remote, 'for-each-ref', '--format=%(objectname)', ref)
            return {'ref': ref, 'object': {'type': 'commit', 'sha': sha}} if sha else None

        def run(cmd, **kw):
            nonlocal release
            if cmd[0] != 'gh':
                if 'push' in cmd:
                    self.assertEqual(cmd[-4:], ['--atomic', str(remote), c + ':refs/tags/' + tag,
                                      self.sha + ':refs/tags/' + v])
                return real_run(cmd, **kw)
            posts.append(json.loads(kw['input']))
            if not fail_post:
                # GitHub ignores the supplied target_commitish when the tag exists.
                release = {**posts[-1], 'target_commitish': 'main'}
            return subprocess.CompletedProcess(cmd, int(fail_post))

        with patch.object(r, 'URL', str(remote)), patch.object(r, 'api', api), patch.object(r.time, 'sleep'), \
                patch.object(subprocess, 'run', run), patch.object(r, 'confirm_cargo'):
            def publish():
                r.publish(repo, self.sha, v, c)

            with self.assertRaisesRegex(ValueError, 'incomplete'):
                publish()
            self.assertEqual(len(posts), 2)
            self.assertEqual(r.git(remote, 'rev-parse', 'refs/tags/' + tag), c)
            marker = 'refs/tags/' + v
            self.assertEqual(r.git(remote, 'rev-parse', marker), self.sha)
            self.assertEqual(r.publication_state(self.sha, v, c)[1:], ([], False))
            fail_post = False
            publish()
            publish()
            self.assertEqual(len(posts), 3)
            self.assertTrue(posts[-1]['prerelease'])
            self.assertEqual(posts[-1]['target_commitish'], self.sha)
            self.assertEqual(posts[-1]['tag_name'], v)
            self.assertEqual(r.publication_state(self.sha, v, c)[1:], ([], True))
            (self.artifacts / r.archive('arm64')).write_bytes(b'!<arch>\nchanged rebuild')
            _, different, _ = self.package('changed.git')
            with self.assertRaisesRegex(ValueError, 'tag conflict'):
                r.publish(self.work / 'changed.git', self.sha, v, different)
            r.git(remote, 'update-ref', marker, c)
            with self.assertRaisesRegex(ValueError, 'tag conflict: ' + v):
                publish()
            self.assertEqual(r.git(remote, 'rev-parse', marker), c)
            r.git(remote, 'update-ref', marker, self.sha)
            release = {**posts[-1], 'prerelease': False}
            with self.assertRaisesRegex(ValueError, 'Release conflict'):
                publish()
            release = posts[-1].copy()  # Even a matching target_commitish cannot override the wrong Git ref.
            r.git(remote, 'update-ref', 'refs/tags/' + tag, self.sha)
            with self.assertRaisesRegex(ValueError, 'tag conflict'):
                publish()
            self.assertEqual(r.git(remote, 'rev-parse', 'refs/tags/' + tag), self.sha)
            self.assertEqual(len(posts), 3)

    def test_cargo_requires_all_exact_tags_and_unyanked_registry_versions(self):
        version = 'v1.0.0-rc.9'
        tags = {f'refs/tags/{name}-{version}': self.sha for name in r.CRATES}
        annotated = f'refs/tags/syntra-net-{version}'
        tags[annotated + '^{}'] = tags[annotated]
        tags[annotated] = self.base
        missing = f'refs/tags/syntra-ffi-{version}'

        def index(url, *, timeout):
            name = url.removeprefix('https://index.crates.io/sy/nt/')
            self.assertIn(name, r.CRATES)
            return io.BytesIO(json.dumps({'name': name, 'vers': version[1:], 'yanked': yanked}).encode())

        yanked = False
        with patch.object(r, 'git') as git, patch.object(r, 'urlopen', side_effect=index) as registry, \
                patch.object(r, 'api') as api, patch.object(subprocess, 'run') as run:
            git.return_value = '\n'.join(f'{sha}\t{ref}' for ref, sha in tags.items())
            r.confirm_cargo(self.source, self.sha, version)
            self.assertEqual(registry.call_count, len(r.CRATES))
            yanked = True
            with self.assertRaisesRegex(ValueError, 'Cargo registry is missing'):
                r.publish(self.source, self.sha, version, 'b' * 40)
            del tags[missing]
            yanked = False
            git.return_value = '\n'.join(f'{sha}\t{ref}' for ref, sha in tags.items())
            with self.assertRaisesRegex(ValueError, 'missing or conflicting Cargo tag'):
                r.publish(self.source, self.sha, version, 'b' * 40)
            api.assert_not_called()
            run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
