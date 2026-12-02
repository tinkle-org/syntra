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
            (ROOT / ".github/workflows/release-plz.yml").read_text(), Loader=yaml.BaseLoader)
        cls.config = tomllib.loads((ROOT / "release-plz.toml").read_text())

    def test_merge_events_are_not_replaced_by_workflow_concurrency(self):
        self.assertEqual(self.workflow["on"]["push"], {"branches": ["main"]})
        self.assertNotIn("concurrency", self.workflow)
        jobs = self.workflow["jobs"]
        self.assertNotIn("concurrency", jobs["release-plz-release"])
        self.assertEqual(jobs["release-plz-pr"]["concurrency"]["cancel-in-progress"], "false")

    def test_publication_requires_validation_without_oidc_permissions(self):
        jobs = self.workflow["jobs"]
        release = jobs["release-plz-release"]
        self.assertEqual(set(release["needs"]), {"release-source", "validate-release"})
        self.assertEqual(release["environment"], "crates-io-publish")
        self.assertEqual(release["if"], "needs.release-source.outputs.sha != ''")
        self.assertNotIn('if', jobs['validate-release'])  # An ordinary main push still validates.
        self.assertNotIn('needs', jobs['release-plz-pr'])
        for job in jobs.values():
            self.assertNotIn("id-token", job["permissions"])
        self.assertEqual(self.workflow["permissions"], {"contents": "read"})

    def test_rc_publication_retains_verification_and_release_pr_gate(self):
        config = self.config["workspace"]
        self.assertFalse(config["release_always"])
        self.assertFalse(config["publish_no_verify"])
        self.assertFalse(config["publish_all_features"])
        self.assertFalse(config["publish_allow_dirty"])
        self.assertEqual(config["git_release_type"], "auto")
        self.assertTrue(config["git_release_enable"])
        self.assertTrue(config["git_tag_enable"])

    def test_both_release_jobs_use_only_the_builtin_github_token(self):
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
            (ROOT / ".github/workflows/release-plz.yml").read_text(), Loader=yaml.BaseLoader)
        release = workflow["jobs"]["release-plz-release"]
        action, = [step for step in release["steps"] if step.get("with", {}).get("command") == "release"]
        del action["env"]["CARGO_REGISTRY_TOKEN"]
        self.assertNotIn("CARGO_REGISTRY_TOKEN", str(workflow))

    def test_release_bump_refreshes_the_separate_fuzz_lock(self):
        steps = self.workflow["jobs"]["release-plz-pr"]["steps"]
        action, = [s for s in steps if s.get("with", {}).get("command") == "release-pr"]
        sync, = [s for s in steps if "fuzz/Cargo.lock" in s.get("run", "")]
        self.assertLess(steps.index(action), steps.index(sync))
        self.assertEqual(sync["if"], f"steps.{action['id']}.outputs.prs_created == 'true'")
        update, fetch = [line.split() for line in sync["run"].splitlines() if line.startswith("cargo ")]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in ("core", "fuzz"):
                (root / name / "src").mkdir(parents=True)
                (root / name / "src/lib.rs").touch()
                (root / name / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion = "1.0.0-rc.1"\nedition = "2021"\n'
                    + ('[workspace]\n[dependencies]\ncore = { path = "../core" }\n' if name == "fuzz" else ''))
            def cargo(args, check=True):
                return subprocess.run([*args, "--offline"], cwd=root, capture_output=True, check=check)

            cargo(update)
            lock = root / "fuzz/Cargo.lock"
            before = lock.read_text()
            manifest = root / "core/Cargo.toml"
            manifest.write_text(manifest.read_text().replace("rc.1", "rc.2"))
            self.assertNotEqual(cargo(fetch, check=False).returncode, 0)
            cargo(update)
            cargo(fetch)
            expected = before.replace('name = "core"\nversion = "1.0.0-rc.1"', 'name = "core"\nversion = "1.0.0-rc.2"')
            self.assertNotEqual(expected, before)
            self.assertEqual(lock.read_text(), expected)
            cargo(update)
            self.assertEqual(lock.read_text(), expected)

    def test_manual_retry_checks_a_merged_release_commit_before_validation(self):
        dispatch = self.workflow["on"]["workflow_dispatch"]
        self.assertEqual(set(dispatch["inputs"]), {"release_commit"})
        self.assertEqual(dispatch["inputs"]["release_commit"]["required"], "true")
        self.assertEqual(dispatch["inputs"]["release_commit"]["type"], "string")
        jobs = self.workflow["jobs"]
        self.assertEqual(jobs["release-plz-pr"]["if"], "github.repository_owner == 'tinkle-org' && github.event_name == 'push'")
        proof = jobs['release-source']
        self.assertEqual(proof['if'], "github.repository == 'tinkle-org/syntra' && github.ref == 'refs/heads/main'")
        self.assertEqual(proof['permissions'], {'contents': 'read', 'pull-requests': 'read'})
        checkout, verify = proof['steps']
        self.assertEqual(checkout['with']['ref'], '${{ github.sha }}')  # NOT the retry input
        self.assertEqual(verify['env']['RELEASE_COMMIT'], '${{ inputs.release_commit }}')
        self.assertEqual(verify['run'], 'python3 -I scripts/go_release.py identify')
        self.assertEqual(proof['outputs']['sha'], '${{ steps.proof.outputs.sha }}')
        self.assertEqual(proof['outputs']['go_sha'], '${{ steps.proof.outputs.go_sha }}')
        self.assertEqual(jobs['validate-release']['needs'], ['release-source'])
        steps = jobs["validate-release"]["steps"]
        eligibility, = [step for step in steps if "buf.gen.yaml" in step.get("run", "")]
        self.assertEqual(eligibility["if"], "github.event_name == 'workflow_dispatch'")
        setup, = [step for step in steps if step.get("uses", "").startswith("bufbuild/buf-setup-action@")]
        self.assertLess(steps.index(eligibility), steps.index(setup))
        for name in ("validate-release", "release-plz-release"):
            checkout, = [step for step in jobs[name]["steps"] if step.get("uses", "").startswith("actions/checkout@")]
            self.assertEqual(checkout["with"]["persist-credentials"], "false")
            if name == "validate-release":
                self.assertEqual(checkout["with"]["ref"], "${{ inputs.release_commit || github.sha }}")
                self.assertLess(steps.index(checkout), steps.index(eligibility))
            else:
                self.assertEqual(checkout["with"]["ref"], "${{ needs.release-source.outputs.sha }}")

    def test_go_publication_requires_positive_source_and_both_native_install_results(self):
        jobs = self.workflow['jobs']
        native, package, publish = (jobs[k] for k in ('go-native', 'go-package', 'go-release'))
        self.assertEqual(native['needs'], ['release-source'])
        self.assertEqual(native['if'], "needs.release-source.outputs.go_sha != ''")
        self.assertEqual(native['uses'], './.github/workflows/go-sdk.yml')
        self.assertEqual(native['with'], {'ref': '${{ needs.release-source.outputs.go_sha }}', 'artifacts': 'true'})
        self.assertEqual(native['permissions'], {'contents': 'read'})
        self.assertNotIn('secrets', native)
        self.assertEqual(package['permissions'], {'contents': 'read', 'actions': 'read'})
        self.assertEqual(package['needs'], ['release-source', 'go-native'])
        sdk = yaml.safe_load((ROOT / '.github/workflows/go-sdk.yml').read_text())
        self.assertEqual(package['steps'][-1]['env']['GO_IMAGE'], sdk['jobs']['linux']['env']['GO_IMAGE'])
        self.assertIn('--network none', package['steps'][-1]['run'])
        self.assertEqual(publish['if'], native['if'])
        self.assertEqual(set(publish['needs']), {'release-source', 'go-package', 'release-plz-release'})
        self.assertEqual(publish['permissions'], {'contents': 'write', 'actions': 'read'})
        for arch in ('amd64', 'arm64'):
            self.assertEqual(package['outputs'][arch], '${{ steps.install.outputs.' + arch + ' }}')
            self.assertEqual(publish['steps'][-1]['env']['VERIFIED_' + arch.upper()],
                             '${{ needs.go-package.outputs.' + arch + ' }}')
        for job in (package, publish):
            self.assertEqual(job['env']['RELEASE_COMMIT'], '${{ needs.release-source.outputs.go_sha }}')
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
        for gate in (validation, setup, drift):
            self.assertNotIn("if", gate)
        checks = "\n".join(runs)
        for required in (
            "cargo test --locked\n", "cargo test --locked --workspace",
            "--features managed,proxy,tls-rustls,native-enrollment,http",
            "--features production", "--features test-fixture",
            "net=$(manifest syntra-net)", 'python3 "${net%/*}/tests/target_contract.py"',
            "ffi=$(manifest syntra-ffi)", 'python3 "${ffi%/*}/tests/build_contract.py"',
            "--target wasm32-unknown-unknown", "cargo audit --deny warnings",
            "cargo deny --locked check advisories licenses sources",
            "cargo build --locked --release -p syntra-ffi",
            "python3 scripts/cargo_contracts.py package",
        ):
            with self.subTest(required=required):
                self.assertIn(required, checks)
        self.assertNotIn("--all-features", checks)
        self.assertNotIn("continue-on-error", validation)
        for step in steps:
            self.assertNotIn("continue-on-error", step)


if __name__ == "__main__":
    unittest.main()
