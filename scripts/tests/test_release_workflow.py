"""Release automation must preserve merge events and publication gates."""

from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest

import yaml


ROOT = Path(__file__).resolve().parents[2]


class ReleaseWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # BaseLoader keeps GitHub's `on` key and scalar spellings intact.
        cls.workflow = yaml.load(
            (ROOT / ".github/workflows/release.yml").read_text(), Loader=yaml.BaseLoader)
        cls.config = tomllib.loads((ROOT / "release-plz.toml").read_text())

    def test_single_release_workflow_replaces_the_old_proposal_paths(self):
        self.assertEqual(self.workflow["name"], "Release")
        self.assertEqual(set(self.workflow["on"]), {"push", "workflow_dispatch"})
        self.assertEqual(set(self.workflow["jobs"]), {
            "release-source", "validate-release", "go-native", "go-package",
            "release-plz-release", "go-release", "release-plz-pr",
        })
        for path in (
            ".github/workflows/release-plz.yml", ".github/workflows/go-release.yml",
            ".release-please-manifest.json", "release-please-config.json",
            "scripts/tests/test_go_release_proposal.cjs", "rust/bridge/go/CHANGELOG.md",
        ):
            self.assertFalse((ROOT / path).exists(), path)

    def test_merge_events_are_not_replaced_by_workflow_concurrency(self):
        self.assertEqual(self.workflow["on"]["push"], {"branches": ["main"]})
        self.assertNotIn("concurrency", self.workflow)
        jobs = self.workflow["jobs"]
        for name, job in jobs.items():
            if name != "release-plz-pr":
                self.assertNotIn("concurrency", job)
        self.assertEqual(jobs["release-plz-pr"]["concurrency"]["cancel-in-progress"], "false")

    def test_both_test_lanes_gate_cargo_then_cargo_gates_final_publication(self):
        jobs = self.workflow["jobs"]
        release = jobs["release-plz-release"]
        self.assertEqual(set(release["needs"]), {"release-source", "validate-release", "go-native", "go-package"})
        self.assertEqual(release["environment"], "crates-io-publish")
        self.assertEqual(set(release["if"].split(" && ")), {
            "needs.release-source.outputs.sha != ''", "needs.validate-release.result == 'success'",
            "needs.go-native.result == 'success'", "needs.go-package.result == 'success'",
        })
        match, = [step for step in release['steps'] if step.get('name') == 'Require one tested Go package commit']
        cargo, = [step for step in release['steps'] if step.get('with', {}).get('command') == 'release']
        self.assertLess(release['steps'].index(match), release['steps'].index(cargo))
        self.assertEqual(match['env'], {f'VERIFIED_{arch.upper()}': '${{ needs.go-package.outputs.' + arch + ' }}'
                                        for arch in ('amd64', 'arm64')})
        self.assertIn('"$VERIFIED_AMD64" == "$VERIFIED_ARM64"', match['run'])
        final = jobs["go-release"]
        self.assertEqual(set(final["needs"]), {"release-source", "go-package", "release-plz-release"})
        self.assertEqual(final["if"], "needs.release-source.outputs.sha != '' && needs.release-plz-release.result == 'success'")
        for name in ("validate-release", "go-native", "go-package", "release-plz-release", "go-release"):
            job = jobs[name]
            self.assertNotIn("continue-on-error", job)
            for step in job.get("steps", []):
                self.assertNotIn("continue-on-error", step)

    def test_crate_publication_retains_verification_and_tags_without_github_releases(self):
        config = self.config["workspace"]
        self.assertFalse(config["release_always"])
        self.assertFalse(config["publish_no_verify"])
        self.assertFalse(config["publish_all_features"])
        self.assertFalse(config["publish_allow_dirty"])
        self.assertFalse(config["git_release_enable"])
        self.assertTrue(config["git_tag_enable"])
        self.assertTrue(config["changelog_update"])
        self.assertTrue(config["semver_check"])

    def test_job_permissions_are_isolated(self):
        self.assertEqual(self.workflow["permissions"], {"contents": "read"})
        expected = {
            "release-source": {"contents": "read", "pull-requests": "read"},
            "validate-release": {"contents": "read"},
            "go-native": {"contents": "read"},
            "go-package": {"contents": "read", "actions": "read"},
            "release-plz-release": {"contents": "write", "pull-requests": "read"},
            "go-release": {"contents": "write", "actions": "read"},
            "release-plz-pr": {"contents": "write", "pull-requests": "write"},
        }
        self.assertEqual({name: job["permissions"] for name, job in self.workflow["jobs"].items()}, expected)

    def test_both_release_plz_jobs_use_only_the_builtin_github_token(self):
        for job, command in (
            ("release-plz-pr", "release-pr"),
            ("release-plz-release", "release"),
        ):
            steps = self.workflow["jobs"][job]["steps"]
            action, = [step for step in steps if step.get("with", {}).get("command") == command]
            self.assertEqual(action["env"]["GITHUB_TOKEN"], "${{ secrets.GITHUB_TOKEN }}")
            expected = {"GITHUB_TOKEN"}
            if command == "release":
                expected.add("CARGO_REGISTRY_TOKEN")
                self.assertEqual(action["env"]["CARGO_REGISTRY_TOKEN"], "${{ secrets.CARGO_REGISTRY_TOKEN }}")
            self.assertEqual(set(action["env"]), expected)
        for path in (ROOT / ".github/workflows").glob("*.yml"):
            # Comments may document the prohibition, but no parsed workflow
            # field may introduce this credential (including checkout inputs).
            workflow = yaml.load(path.read_text(), Loader=yaml.BaseLoader)
            self.assertNotIn("RELEASE_PLZ_TOKEN", str(workflow), str(path))

    def test_registry_secret_is_scoped_only_to_the_publication_step(self):
        workflow = yaml.load(
            (ROOT / ".github/workflows/release.yml").read_text(), Loader=yaml.BaseLoader)
        release = workflow["jobs"]["release-plz-release"]
        action, = [step for step in release["steps"] if step.get("with", {}).get("command") == "release"]
        del action["env"]["CARGO_REGISTRY_TOKEN"]
        self.assertNotIn("CARGO_REGISTRY_TOKEN", str(workflow))

    def test_release_bump_refreshes_both_fuzz_locks_atomically(self):
        steps = self.workflow["jobs"]["release-plz-pr"]["steps"]
        action, = [s for s in steps if s.get("with", {}).get("command") == "release-pr"]
        sync, = [s for s in steps if "fuzz/Cargo.lock" in s.get("run", "")]
        self.assertLess(steps.index(action), steps.index(sync))
        self.assertEqual(sync["if"], f"steps.{action['id']}.outputs.prs_created == 'true'")
        script = sync["run"]
        commands, commit = script.split('gh api graphql -f query=', 1)
        self.assertIn('.author.login == "github-actions[bot]" and .author.id == 41898282', commands)
        self.assertIn('.committer.login == "web-flow" and .commit.verification.verified', commands)
        self.assertIn('[.parents[].sha] == [$base]', commands)
        self.assertLess(commands.index('.commit.verification.verified'), commands.index('git switch --detach'))
        self.assertIn('expectedHeadOid:$head', commit)
        self.assertEqual(commit.count('createCommitOnBranch('), 1)
        self.assertIn('git diff --quiet -- rust/core/fuzz/Cargo.lock rust/runtime/fuzz/Cargo.lock', commands)
        for name in ('core', 'runtime'):
            lock = f'rust/{name}/fuzz/Cargo.lock'
            self.assertIn(f'{name}=$(base64 -w0 {lock})', commands)
            self.assertIn(f'{{path:"{lock}",contents:${name}}}', commit)
            self.assertIn(f'-f {name}="${name}"', commit)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for path, name, extra in (
                ('rust/core', 'core', ''),
                ('rust/runtime', 'runtime', '[dependencies]\ncore = { path = "../core" }\n'),
                ('rust/core/fuzz', 'core-fuzz', '[workspace]\n[dependencies]\ncore = { path = ".." }\n'),
                ('rust/runtime/fuzz', 'runtime-fuzz', '[workspace]\n[dependencies]\nruntime = { path = ".." }\n'),
            ):
                crate = root / path
                (crate / 'src').mkdir(parents=True)
                (crate / 'src/lib.rs').touch()
                (crate / 'Cargo.toml').write_text(
                    f'[package]\nname = "{name}"\nversion = "1.0.0-rc.1"\nedition = "2021"\n' + extra)

            def cargo(args, check=True):
                return subprocess.run([*args, "--offline"], cwd=root, capture_output=True, check=check)

            def bump(name):
                manifest = root / f'rust/{name}/Cargo.toml'
                manifest.write_text(manifest.read_text().replace('rc.1', 'rc.2'))

            cases = {}
            for name in ('core', 'runtime'):
                workspace = f'rust/{name}/fuzz'
                update, fetch = [line.split() for line in commands.splitlines()
                                 if line.startswith('cargo ') and line.endswith(f'--manifest-path {workspace}/Cargo.toml')]
                cargo(update)
                cargo(fetch)
                cases[name] = (update, fetch, root / workspace / 'Cargo.lock')

            for bumped in ('core', 'runtime'):
                bump(bumped)
                for name, (update, fetch, lock) in cases.items():
                    changed = bumped == 'core' or name == 'runtime'
                    self.assertEqual(cargo(fetch, check=False).returncode != 0, changed)
                    before = lock.read_text()
                    old = f'name = "{bumped}"\nversion = "1.0.0-rc.1"'
                    expected = before.replace(old, old.replace('rc.1', 'rc.2'))
                    self.assertEqual(expected != before, changed)
                    for _ in range(2):
                        cargo(update)
                        cargo(fetch)
                        self.assertEqual(lock.read_text(), expected)

    def test_single_source_verifier_runs_at_workflow_sha_before_candidate_checkout(self):
        dispatch = self.workflow["on"]["workflow_dispatch"]
        self.assertEqual(set(dispatch["inputs"]), {"release_commit"})
        self.assertEqual(dispatch["inputs"]["release_commit"]["required"], "true")
        self.assertEqual(dispatch["inputs"]["release_commit"]["type"], "string")
        jobs = self.workflow["jobs"]
        pr = jobs['release-plz-pr']
        self.assertEqual(pr['if'], "github.repository == 'tinkle-org/syntra' && github.event_name == 'push' && github.ref == 'refs/heads/main'")
        self.assertNotIn('needs', pr)
        proof = jobs['release-source']
        self.assertEqual(proof['if'], "github.repository == 'tinkle-org/syntra' && github.ref == 'refs/heads/main'")
        checkout, verify = proof['steps']
        self.assertEqual(checkout['with']['ref'], '${{ github.sha }}')  # NOT the retry input
        self.assertEqual(checkout['with']['persist-credentials'], 'false')
        self.assertEqual(checkout['with']['fetch-depth'], '0')
        self.assertEqual(verify['env'], {'RELEASE_COMMIT': '${{ inputs.release_commit }}', 'GH_TOKEN': '${{ github.token }}'})
        self.assertEqual(verify['run'], 'python3 -I scripts/go_release.py identify')
        self.assertEqual(proof['outputs'], {'sha': '${{ steps.proof.outputs.sha }}'})
        runs = [step.get('run', '') for job in jobs.values() for step in job.get('steps', [])]
        self.assertEqual(sum('scripts/go_release.py identify' in run for run in runs), 1)
        self.assertEqual(str(self.workflow).count('inputs.release_commit'), 1)
        validation = jobs['validate-release']
        self.assertEqual(validation['needs'], ['release-source'])
        # Ordinary main pushes still get Rust validation, but an empty dispatch cannot use HEAD.
        self.assertEqual(validation['if'], "needs.release-source.outputs.sha != '' || github.event_name == 'push'")
        steps = validation['steps']
        eligibility, = [step for step in steps if "buf.gen.yaml" in step.get("run", "")]
        self.assertEqual(eligibility["if"], "github.event_name == 'workflow_dispatch'")
        setup, = [step for step in steps if step.get("uses", "").startswith("bufbuild/buf-setup-action@")]
        self.assertLess(steps.index(eligibility), steps.index(setup))
        for name in ("validate-release", "release-plz-release"):
            checkout, = [step for step in jobs[name]["steps"] if step.get("uses", "").startswith("actions/checkout@")]
            self.assertEqual(checkout["with"]["persist-credentials"], "false")
            if name == "validate-release":
                self.assertEqual(checkout["with"]["ref"], "${{ needs.release-source.outputs.sha || github.sha }}")
                self.assertLess(steps.index(checkout), steps.index(eligibility))
            else:
                self.assertEqual(checkout["with"]["ref"], "${{ needs.release-source.outputs.sha }}")

    def test_go_packages_approved_source_and_passes_both_tested_children_to_publisher(self):
        jobs = self.workflow['jobs']
        native, package, publish = (jobs[k] for k in ('go-native', 'go-package', 'go-release'))
        self.assertEqual(native['needs'], ['release-source'])
        self.assertEqual(native['if'], "needs.release-source.outputs.sha != ''")
        self.assertEqual(native['uses'], './.github/workflows/go-sdk.yml')
        self.assertEqual(native['with'], {'ref': '${{ needs.release-source.outputs.sha }}', 'artifacts': 'true'})
        self.assertNotIn('secrets', native)
        self.assertEqual(package['needs'], ['release-source', 'go-native'])
        sdk = yaml.safe_load((ROOT / '.github/workflows/go-sdk.yml').read_text())
        linux = sdk['jobs']['linux']
        self.assertEqual(package['strategy']['matrix'], linux['strategy']['matrix'])
        self.assertEqual(package['runs-on'], '${{ matrix.runner }}')
        install, preflight = package['steps'][-2:]
        self.assertEqual(preflight['run'], 'python3 -I scripts/go_release.py preflight')
        self.assertEqual(preflight['env']['VERIFIED_PACKAGE'], '${{ steps.install.outputs[matrix.arch] }}')
        self.assertEqual(install['env']['GO_IMAGE'], linux['env']['GO_IMAGE'])
        self.assertEqual(install['env']['VERIFY_ARCH'], '${{ matrix.arch }}')
        self.assertIn('--network none', install['run'])
        self.assertIn('python3 -I scripts/go_release.py install', install['run'])
        self.assertNotIn('GH_TOKEN', install['run'])
        _, download, final = publish['steps']
        self.assertEqual(download['run'], 'python3 -I scripts/go_release.py download')
        self.assertEqual(final['run'], 'python3 -I scripts/go_release.py publish')
        self.assertEqual(set(final['env']), {'VERIFIED_AMD64', 'VERIFIED_ARM64', 'GH_TOKEN'})
        self.assertEqual(final['env']['GH_TOKEN'], '${{ github.token }}')
        for arch in ('amd64', 'arm64'):
            self.assertEqual(package['outputs'][arch], '${{ steps.install.outputs.' + arch + ' }}')
            self.assertEqual(final['env']['VERIFIED_' + arch.upper()],
                             '${{ needs.go-package.outputs.' + arch + ' }}')
        for job in (package, publish):
            self.assertEqual(job['env']['RELEASE_COMMIT'], '${{ needs.release-source.outputs.sha }}')
            self.assertEqual(job['steps'][0]['with']['ref'], '${{ github.sha }}')
            self.assertEqual(job['steps'][0]['with']['persist-credentials'], 'false')
            for step in job['steps']:
                self.assertNotIn('${{', step.get('run', ''))

    def test_retry_target_must_supply_its_own_generation_inputs(self):
        steps = self.workflow["jobs"]["validate-release"]["steps"]
        guard, = [step["run"] for step in steps if "buf.gen.yaml" in step.get("run", "")]
        # Discover from the current modules, not the incomplete retry checkout or the guard's list.
        modules = yaml.safe_load((ROOT / "buf.yaml").read_text())["modules"]
        schemas = sorted(path.relative_to(ROOT) for module in modules
                         for path in (ROOT / module["path"]).rglob("*.proto"))
        self.assertTrue(schemas, "expected .proto inputs in the Buf modules")
        with tempfile.TemporaryDirectory() as target:
            inputs = [Path(target) / name for name in (
                *schemas, "buf.yaml", "buf.gen.yaml",
                "scripts/check-generated.py", "scripts/local_inputs.py",
            )]
            for path in inputs:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
            subprocess.run(["bash", "-ec", guard], cwd=target, check=True)
            for path in inputs:
                with self.subTest(missing=path.name):
                    path.unlink()
                    result = subprocess.run(["bash", "-ec", guard], cwd=target, capture_output=True, text=True)
                    path.touch()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(path.relative_to(target).as_posix(), result.stderr)

    def test_validation_checks_local_contract_and_generated_sources_before_builds(self):
        validation = self.workflow["jobs"]["validate-release"]
        self.assertEqual(self.workflow["env"]["RUSTUP_TOOLCHAIN"], "1.89.0")
        steps = validation["steps"]
        runs = [step["run"] for step in steps if "run" in step]
        setup, = [step for step in steps if step.get("uses", "").startswith("bufbuild/buf-setup-action@")]
        self.assertRegex(setup["uses"], r"@[0-9a-f]{40}$")
        self.assertEqual(setup["with"]["version"], "1.59.0")
        drift, = [step for step in steps if "python3 scripts/check-generated.py" in step.get("run", "").splitlines()]
        self.assertEqual(drift["run"].splitlines(), [
            "python3 scripts/check-generated.py", "python3 -B scripts/conformance_evidence.py",
        ])
        self.assertLess(steps.index(setup), steps.index(drift))
        self.assertLess(steps.index(drift), next(i for i, step in enumerate(steps) if "cargo test" in step.get("run", "")))
        for gate in (setup, drift):
            self.assertNotIn("if", gate)
        checks = "\n".join(runs)
        for required in (
            "cargo test --locked\n", "cargo test --locked --workspace",
            "--features managed,proxy,tls-rustls,native-enrollment,http",
            "--features file-store",
            "--features production", "--features test-fixture",
            "python3 scripts/cargo_contracts.py isolation", "python3 scripts/cargo_contracts.py websocket",
            "python3 scripts/cargo_contracts.py managed-websocket", "python3 scripts/cargo_contracts.py http",
            "net=$(manifest syntra-net)", 'python3 "${net%/*}/tests/target_contract.py"',
            "ffi=$(manifest syntra-ffi)", 'python3 "${ffi%/*}/tests/build_contract.py"',
            "--target wasm32-unknown-unknown", "cargo audit --deny warnings",
            "cargo deny --locked check advisories licenses sources",
            "cargo deny --locked --features syntra-net/http,", "cargo deny --locked --target wasm32-unknown-unknown",
            "cargo build --locked --release -p syntra-ffi",
            "syntra_client_open syntra_host_open syntra_abi_version", "syntra_(ffi_|v2_)", "syntra_open",
            "python3 scripts/cargo_contracts.py package",
        ):
            with self.subTest(required=required):
                self.assertIn(required, checks)
        self.assertNotIn("--all-features", checks)


if __name__ == "__main__":
    unittest.main()
