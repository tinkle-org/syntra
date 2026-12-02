"""Offline release regression tests. Every Git write is in a temporary fixture."""

import copy
from contextlib import chdir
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
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.6"\n')
        self.write('go/go.mod', 'module example.org/not-the-sdk\n')
        self.pre_sdk = self.commit('pre-SDK main; go/go.mod is not the eligibility sentinel')
        (self.source / 'go/go.mod').unlink()
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.7"\n')
        self.write(r.BUILDER, '# fixture builder\n')
        self.write('gen/go/go.mod', 'module github.com/tinkle-org/syntra/go\n\ngo 1.23\n')
        self.write('gen/go/syntra_gen.go', 'package syntra\n')
        self.write('gen/go/LICENSE', 'fixture license\n')
        self.write('gen/go/NOTICE', 'fixture notice\n')
        self.write('gen/go/README.md', 'fixture guide\n')
        for header in (*r.HEADERS, 'syntra.h'):
            self.write('crates/syntra-ffi/include/' + header, f'/* {header} */\n')
        for header in r.HEADERS:
            self.write('gen/go/internal/ffi/' + header, f'/* {header} */\n')
        for arch in r.ARCHES:
            (self.artifacts / r.archive(arch)).write_bytes(b'!<arch>\n' + arch.encode())
        self.base = self.commit('base')
        self.sha = self.commit('chore: release v1.0.0-rc.7 (#52)')
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.sha)
        self.payload = {'before': self.base, 'after': self.sha, 'forced': False}
        repo = {'full_name': r.REPO, 'fork': False}
        self.pr = {'number': 52, 'state': 'closed', 'merged_at': 'today', 'merge_commit_sha': self.sha,
                   'user': {'login': 'github-actions[bot]', 'id': 41898282},
                   'base': {'ref': 'main', 'repo': repo.copy()},
                   'head': {'ref': 'release-plz-2026-11-28', 'repo': repo.copy(), 'sha': 'b' * 40}}
        self.merged = {'sha': self.sha, 'committer': {'login': 'web-flow'}, 'commit': {
            'verification': {'verified': True}, 'message': 'chore: release v1.0.0-rc.7 (#52)'}}
        self.tip = {'sha': self.pr['head']['sha'], 'author': self.pr['user'].copy(),
                    'commit': {'verification': {'verified': True}, 'message': 'release bump'}}

    def write(self, path, data):
        path = self.source / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)

    def commit(self, message):
        r.git(self.source, 'add', '.')
        r.git(self.source, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.org',
              '-c', 'commit.gpgsign=false', 'commit', '-qm', message, '--allow-empty')
        return r.git(self.source, 'rev-parse', 'HEAD')

    def identify(self, prs, event='push', original='release bump'):
        self.tip['commit']['message'] = original
        with patch.object(r, 'api', side_effect=[prs, self.merged, self.tip]):
            return r.identify(self.source, event, self.sha, self.payload)

    def test_merge_and_retry_require_exact_same_repo_bot_pr(self):
        # A later commit on main is *not* the revision a dispatch is releasing.
        r.git(self.source, 'update-ref', 'refs/remotes/origin/main', self.commit('later main'))
        for event in ('push', 'workflow_dispatch'):
            self.assertEqual(self.identify([self.pr], event), self.sha)
        self.assertIsNone(self.identify([]))
        for path, rejected in [('head.ref', 'feature/release'), ('head.repo.full_name', 'elsewhere/syntra'),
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

    def test_independent_eligibility_outputs_use_target_history_not_current_files_or_tags(self):
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.8"\n')
        first_bump = self.commit('first post-SDK workspace bump; no existing Go tag')
        (self.source / 'gen/go/go.mod').unlink()
        self.write('Cargo.toml', '[workspace.package]\nversion = "1.0.0-rc.9"\n')
        broken = self.commit('later deletion must not masquerade as a pre-SDK release')
        event_file = self.work / 'dispatch.json'
        event_file.write_text('{}')
        out = self.work / 'outputs'
        env = dict(GITHUB_ACTIONS='true', GITHUB_REPOSITORY=r.REPO, GITHUB_REF='refs/heads/main',
                   GITHUB_SHA=broken, GITHUB_EVENT_NAME='workflow_dispatch', GITHUB_EVENT_PATH=str(event_file),
                   GITHUB_OUTPUT=str(out))
        # identify()'s origin proof is exercised above. Test its downstream decisions and actual job outputs.
        for verified, go in ((None, False), (self.pre_sdk, False), (self.base, True),
                             (self.sha, False), (first_bump, True), (broken, True)):
            with self.subTest(verified=verified), chdir(self.source), patch.object(r, 'identify', return_value=verified), \
                    patch.dict(os.environ, {**env, 'RELEASE_COMMIT': verified or self.sha}):
                out.write_text('')
                r.main('identify')
                self.assertEqual(out.read_text().splitlines(), ([] if not verified else [f'sha={verified}'])
                                 + ([f'go_sha={verified}'] if go else []))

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
        self.write('gen/go/syntra_gen.go', 'newer source must not ship\n')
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
        self.write('gen/go/syntra_gen.go', 'newer source')
        later = self.commit('main moved; builder unchanged')
        self.write('go/untracked.key', 'junk')
        self.write('gen/go/internal/ffi/' + r.archive('amd64'), 'untracked native bytes')
        self.write(r.INCLUDE + r.HEADERS[0], 'wrong')
        self.assertEqual(self.package('again.git'), (v, c, hashes))
        repo = self.work / 'candidate.git'
        self.assertEqual(r.git(repo, 'rev-parse', 'refs/tags/go/' + v), c)
        self.assertEqual(r.git(repo, 'show', '-s', '--format=%P', c), self.sha)
        expected = {*map(r.archive, r.ARCHES), *r.HEADERS, r.MANIFEST}
        self.assertEqual(set(hashes), expected)
        self.assertEqual(r.git(repo, 'ls-tree', self.sha, 'go'), '')
        self.assertEqual(r.git(repo, 'diff-tree', '--name-status', self.sha, c), 'A\tgo')
        changes = r.git(repo, 'diff', '--name-status', self.sha + ':gen/go', c + ':go').splitlines()
        self.assertEqual(set(changes), {'A\tinternal/ffi/' + f for f in expected - set(r.HEADERS)})
        for arch in r.ARCHES:
            name = r.archive(arch)
            self.assertEqual(hashes[name], hashlib.sha256((self.artifacts / name).read_bytes()).hexdigest())
        manifest = json.loads(r.git(repo, 'show', f'{c}:{r.FFI}{r.MANIFEST}'))
        self.assertEqual(manifest['source'], f'{r.URL}/commit/{self.sha}')
        self.assertEqual(manifest['sha256'], {k: v for k, v in hashes.items() if k != r.MANIFEST})
        (self.artifacts / r.archive('arm64')).write_bytes(b'!<arch>\nchanged rebuild')
        _, changed, _ = self.package('changed.git')
        self.assertNotEqual(changed, c)
        self.assertFalse((self.source / 'go/go.mod').exists())
        self.assertEqual(r.git(self.source, 'rev-parse', 'main'), later)
        self.assertEqual(r.git(self.source, 'tag', '-l'), '')

    def test_header_conflict_and_missing_generated_header(self):
        header = 'gen/go/internal/ffi/' + r.HEADERS[0]
        self.write(header, 'conflicting header')
        self.sha = self.commit('conflict fixture')
        with self.assertRaisesRegex(ValueError, 'conflicting canonical header'):
            self.package()
        (self.source / header).unlink()
        self.sha = self.commit('missing generated header')
        with self.assertRaisesRegex(ValueError, 'unexpected gen/go tree entries'):
            self.package('missing-header.git')

    def test_vendored_header_cannot_substitute_for_missing_canonical_go_header(self):
        (self.source / (r.INCLUDE + 'syntra_go.h')).unlink()
        self.sha = self.commit('missing native header')
        with self.assertRaisesRegex(ValueError, 'missing or conflicting canonical header: .*syntra_go.h'):
            self.package()

    def test_package_refuses_preexisting_go_and_unexpected_generated_files(self):
        for i, path in enumerate(('go/stray', 'gen/go/extra.go', 'gen/go/internal/ffi/' + r.archive('arm64'),
                                  'gen/go/internal/ffi/' + r.MANIFEST)):
            with self.subTest(path=path):
                self.write(path, 'must not ship')
                self.sha = self.commit('conflicting file')
                with self.assertRaisesRegex(ValueError, 'already exists|unexpected gen/go tree entries'):
                    self.package(f'conflict-{i}.git')
                (self.source / path).unlink()

    def test_package_refuses_symlink_in_place_of_generated_file(self):
        path = self.source / 'gen/go/NOTICE'
        path.unlink()
        path.symlink_to('LICENSE')
        self.sha = self.commit('symlink in reviewed module')
        with self.assertRaisesRegex(ValueError, 'unexpected gen/go tree entries.*120000 NOTICE'):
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
        shutil.copytree(self.source / 'gen/go', self.source / 'go', dirs_exist_ok=True)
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
        self.write('gen/go/syntra_gen.go', 'package syntra\n// #cgo LDFLAGS: ${SRCDIR}/internal/ffi/' + lib.name +
                   '\n// #include "internal/ffi/syntra_go.h"\n// int probe(void);\nimport "C"\nimport "embed"\n'
                   '//go:embed internal/ffi/*.h internal/ffi/libsyntra_linux_*.a\nvar _ embed.FS\n'
                   'func Probe() int {return int(C.probe())}\n')
        tests = 'crates/syntra-ffi/tests/go-consumer/'
        self.write(tests + 'syntra_test.go', f'package syntra_test\nimport ("testing"; "{r.MODULE}")\n'
                   'func TestPackaged(t *testing.T) {if syntra.Probe() != 42 {t.Fatal("wrong library")}}\n')
        self.write(tests + 'example_test.go', f'package syntra_test\nimport ("fmt"; "{r.MODULE}")\n'
                   'func Example() { fmt.Println(syntra.Probe())\n// Output: 42\n}\n')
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
            if path == 'releases/tags/go%2F' + v:
                return release
            self.assertEqual(path, 'git/ref/tags/' + tag)
            ref = 'refs/tags/' + tag
            sha = r.git(remote, 'for-each-ref', '--format=%(objectname)', ref)
            return {'ref': ref, 'object': {'type': 'commit', 'sha': sha}} if sha else None

        def run(cmd, **kw):
            nonlocal release
            if cmd[0] != 'gh':
                if 'push' in cmd:
                    self.assertEqual(cmd[-2:], [str(remote), c + ':refs/tags/' + tag])
                return real_run(cmd, **kw)
            posts.append(json.loads(kw['input']))
            if not fail_post:
                # GitHub ignores the supplied target_commitish when the tag exists.
                release = {**posts[-1], 'target_commitish': 'main'}
            return subprocess.CompletedProcess(cmd, int(fail_post))

        with patch.object(r, 'URL', str(remote)), patch.object(r, 'api', api), patch.object(r.time, 'sleep'), \
                patch.object(subprocess, 'run', run):
            def publish():
                r.publish(repo, self.sha, v, c)

            with self.assertRaisesRegex(ValueError, 'incomplete'):
                publish()
            self.assertEqual(len(posts), 2)
            self.assertEqual(r.git(remote, 'rev-parse', 'refs/tags/' + tag), c)
            fail_post = False
            publish()
            publish()
            self.assertEqual(len(posts), 3)
            self.assertTrue(posts[-1]['prerelease'])
            self.assertEqual(posts[-1]['target_commitish'], c)
            release = {**posts[-1], 'prerelease': False}
            with self.assertRaisesRegex(ValueError, 'Release conflict'):
                publish()
            release = posts[-1].copy()  # Even a matching target_commitish cannot override the wrong Git ref.
            r.git(remote, 'update-ref', 'refs/tags/' + tag, self.sha)
            with self.assertRaisesRegex(ValueError, 'tag conflict'):
                publish()
            self.assertEqual(r.git(remote, 'rev-parse', 'refs/tags/' + tag), self.sha)
            self.assertEqual(len(posts), 3)


if __name__ == '__main__':
    unittest.main()
