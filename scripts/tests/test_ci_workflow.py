"""CI evidence and native validation must not weaken required validation gates."""

from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import shlex
import sys
import unittest
from unittest import mock

import yaml


ROOT = Path(__file__).resolve().parents[2]
NATIVE_COMMANDS = (
    "cargo test --locked",
    "cargo test --locked --workspace",
    "cargo test --locked -p syntra-net --no-default-features --features http",
    "cargo test --locked -p syntra-net --no-default-features --features managed,http,proxy --test http_connections --test network_http --test routes",
    "cargo test --locked -p syntra-net --no-default-features --features managed,websocket,proxy --test network_websocket --test routes",
    "cargo test --locked -p syntra-net --no-default-features --features managed,proxy,tls-rustls,native-enrollment,http",
    "cargo test --locked -p syntra-runtime --no-default-features --features file-store",
    "cargo test --locked -p syntra-ffi --no-default-features --features production",
    "cargo test --locked -p syntra-ffi --no-default-features --features test-fixture",
)


class CiWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        """Load CI and scheduled workflows for validation gate assertions."""
        cls.workflow = yaml.load(
            (ROOT / ".github/workflows/ci.yml").read_text(), Loader=yaml.BaseLoader)
        cls.scheduled = yaml.load(
            (ROOT / ".github/workflows/scheduled.yml").read_text(), Loader=yaml.BaseLoader)
        cls.steps = cls.workflow["jobs"]["rust"]["steps"]

    def test_pr_and_main_run_the_same_required_native_checks(self):
        """Keep workspace tests and exact-execution contracts blocking on PRs and main."""
        events = self.workflow["on"]
        self.assertIn("pull_request", events)
        self.assertFalse(events["pull_request"])
        self.assertIn("workflow_call", events)
        self.assertNotIn("push", events)
        for job_id in ("rust", "native-macos"):
            with self.subTest(job=job_id):
                job = self.workflow["jobs"][job_id]
                self.assertNotIn("if", job)
                self.assertNotIn("continue-on-error", job)
                self.assertIn(job_id, self.workflow["jobs"]["required"]["needs"])
                workspace, = [step for step in job["steps"]
                              if step.get("run") == "cargo test --locked --workspace"]
                self.assertNotIn("if", workspace)
                self.assertNotIn("continue-on-error", workspace)
        contract, = [step for step in self.steps
                     if step.get("run") == "python3 crates/syntra-net/tests/target_contract.py"]
        self.assertNotIn("if", contract)
        self.assertNotIn("continue-on-error", contract)

    def test_generation_check_uses_pinned_buf_and_remote_plugin(self):
        job = self.workflow['jobs']['generated-rust']
        steps = job['steps']
        setup, = [s for s in steps if s.get('uses', '').startswith('bufbuild/buf-setup-action@')]
        self.assertRegex(setup['uses'], r'@[0-9a-f]{40}$')
        self.assertEqual(setup['with']['version'], '1.59.0')
        check, = [s for s in steps if s.get('run') == 'python3 scripts/check-generated.py']
        self.assertLess(steps.index(setup), steps.index(check))
        for gate in (job, setup, check):
            self.assertNotIn('if', gate)
            self.assertNotIn('continue-on-error', gate)
        template = yaml.safe_load((ROOT / 'buf.gen.yaml').read_text())
        self.assertEqual(template['plugins'], [{
            'remote': 'buf.build/community/neoeinstein-prost:v0.4.0', 'revision': 1,
            'out': 'crates/syntra-core/src/generated',
        }])

    def test_buf_checks_compare_candidate_to_immutable_event_base(self):
        job = self.workflow['jobs']['generated-rust']
        steps = job['steps']
        self.assertEqual(job['permissions'], {'contents': 'read'})
        self.assertEqual(job['env']['BUF_BASE_SHA'],
                         "${{ github.event_name == 'push' && github.event.before == '" + '0' * 40 + "' "
                          "&& 'b99f56bf66cfc60e5c883fce5ec707e8581364a2' || inputs.base_commit || github.event.pull_request.base.sha }}")
        base, candidate = [s for s in steps if s.get('uses', '').startswith('actions/checkout@')]
        self.assertEqual(base['with'], {'ref': '${{ env.BUF_BASE_SHA }}', 'fetch-depth': '0',
                                        'persist-credentials': 'false'})
        self.assertEqual(candidate['with'], {'ref': '${{ inputs.release_commit || github.sha }}',
                                              'persist-credentials': 'false'})
        setup, = [s for s in steps if s.get('uses', '').startswith('bufbuild/buf-setup-action@')]
        build, = [s for s in steps if 'buf build' in s.get('run', '')]
        image = '"$RUNNER_TEMP/buf-base.binpb"'
        self.assertIn(f'buf build ".git#ref=$base" -o {image}', build['run'].splitlines())
        check, = [s for s in steps if s.get('run', '').splitlines() == [
            'buf lint', f'buf breaking --against {image}']]
        order = [base, setup, build, candidate, check]
        self.assertEqual(order, sorted(order, key=steps.index))
        for gate in order:
            self.assertNotIn('if', gate)
            self.assertNotIn('continue-on-error', gate)
        config = yaml.safe_load((ROOT / 'buf.yaml').read_text())
        self.assertEqual(config['lint'], {'use': ['STANDARD']})
        self.assertEqual(config['breaking'], {'use': ['FILE']})

    def test_parser_budgets_and_main_only_benchmark_trigger(self):
        for workflow, inputs in ((self.workflow, {"seconds": "60", "release_commit": "${{ inputs.release_commit }}"}),
                                 (self.scheduled, {"seconds": "900", "large_frame": "true"})):
            self.assertEqual(workflow["jobs"]["parser-checks"], {
                "uses": "./.github/workflows/parser-checks.yml", "with": inputs,
            })
        bench = yaml.load((ROOT / ".github/workflows/benchmarks.yml").read_text(), Loader=yaml.BaseLoader)
        self.assertEqual(bench["on"], {"workflow_call": {"inputs": {
            "commit": {"required": "true", "type": "string"},
            "base_commit": {"required": "true", "type": "string"},
        }}})
        job = bench["jobs"]["benches"]
        self.assertEqual(job["runs-on"], "blacksmith-4vcpu-ubuntu-2404-arm")
        self.assertNotIn("if", job)
        checkout, = [step for step in job["steps"] if step.get("uses", "").startswith("actions/checkout@")]
        self.assertEqual(checkout, job["steps"][0])
        self.assertEqual(checkout["with"], {
            "ref": "${{ github.sha }}", "fetch-depth": "0", "persist-credentials": "false",
        })

    def test_parser_failure_upload_is_short_lived_and_allowlisted(self):
        workflow = yaml.load((ROOT / '.github/workflows/parser-checks.yml').read_text(), Loader=yaml.BaseLoader)
        self.assertEqual(workflow['permissions'], {'contents': 'read'})
        upload, = [s for s in workflow['jobs']['parsers']['steps'] if 'upload-artifact' in s.get('uses', '')]
        self.assertEqual(upload['if'], "failure() && steps.checks.outcome == 'failure' && steps.checks.outputs.replay == 'true'")
        self.assertEqual(upload['with']['retention-days'], '1')
        self.assertEqual(upload['with']['path'].splitlines(), [
            '${{ runner.temp }}/parser-failure/input.bin', '${{ runner.temp }}/parser-failure/replay.txt',
        ])

    def test_uniffi_go_artifacts_are_reusable_only_within_the_run(self):
        """Keep named smoke inputs available for reruns without cross-run access."""
        jobs = yaml.load((ROOT / ".github/workflows/uniffi-go.yml").read_text(), Loader=yaml.BaseLoader)["jobs"]
        uploads = [s["with"] for s in jobs["build"]["steps"] if s.get("uses", "").startswith("actions/upload-artifact@")]
        downloads = [s["with"] for s in jobs["smoke"]["steps"] if s.get("uses", "").startswith("actions/download-artifact@")]
        names = ["uniffi-go-smoke-native-linux-${{ matrix.arch }}", "uniffi-go-smoke-bindings"]
        self.assertCountEqual([upload["name"] for upload in uploads], names)
        self.assertCountEqual([download["name"] for download in downloads], names)
        for upload in uploads:
            self.assertEqual(upload["overwrite"], "true")
            self.assertGreaterEqual(int(upload["retention-days"]), 30)
        for download in downloads:
            self.assertFalse({"github-token", "repository", "run-id"} & download.keys())

    def test_uniffi_go_build_and_smoke_use_the_release_commit(self):
        path = ".github/workflows/uniffi-go.yml"
        workflow = yaml.load((ROOT / path).read_text(), Loader=yaml.BaseLoader)
        self.assertEqual(workflow["on"]["workflow_call"]["inputs"]["release_commit"]["type"], "string")
        self.assertIn("workflow_dispatch", workflow["on"])
        self.assertEqual(self.workflow["jobs"]["uniffi-go"], {
            "uses": f"./{path}", "with": {"release_commit": "${{ inputs.release_commit }}"},
        })
        for job in ("build", "smoke"):
            checkout, = [step for step in workflow["jobs"][job]["steps"]
                         if step.get("uses", "").startswith("actions/checkout@")]
            self.assertEqual(checkout["with"]["ref"], "${{ inputs.release_commit || github.sha }}")

    def test_main_workflows_preserve_each_release_candidate_run(self):
        for workflow, prefix in (("ci", "ci"),
                                 ("codeql", "codeql-${{ github.event_name }}"),
                                 ("integration", "integration-${{ github.event_name }}")):
            with self.subTest(workflow=workflow):
                config = yaml.load((ROOT / f".github/workflows/{workflow}.yml").read_text(), Loader=yaml.BaseLoader)
                self.assertIn("pull_request", config["on"])
                self.assertIn("workflow_call", config["on"])
                self.assertNotIn("push", config["on"])
                self.assertEqual(config["concurrency"], {
                    "group": prefix + "-${{ github.ref }}-${{ github.event_name == 'pull_request' && 'latest' || github.run_id }}",
                    "cancel-in-progress": "true",
                })

    def test_every_wss_scenario_runs_and_preserves_observations(self):
        sys.path.insert(0, str(ROOT / 'scripts'))
        from conformance_evidence import CHANNEL_LANES, SUPPLEMENTAL_SCENARIOS
        job = self.workflow['jobs']['manifest-cases']
        steps = job['steps']
        run, = [s for s in steps if 'scripts/conformance_evidence.py' in s.get('run', '')]
        for gate in (job, run):
            self.assertNotIn('if', gate)
            self.assertNotIn('continue-on-error', gate)
        # The folded YAML step must be one invocation, not flags in comments or another command.
        argv, = [words for line in run['run'].splitlines()
                 if (words := shlex.split(line, comments=True))]
        self.assertEqual(argv[:3], ['python3', '-B', 'scripts/conformance_evidence.py'])
        lanes = SUPPLEMENTAL_SCENARIOS.keys() | CHANNEL_LANES.keys()
        expected = [('--run-local', lane) for lane in lanes] + [('--output', '$RUNNER_TEMP/manifest-cases')]
        self.assertCountEqual(zip(argv[3::2], argv[4::2], strict=True), expected)
        upload, = [s for s in steps if 'upload-artifact' in s.get('uses', '')]
        self.assertLess(steps.index(run), steps.index(upload))
        self.assertEqual(upload['with']['path'], '${{ runner.temp }}/manifest-cases')
        self.assertEqual(upload['with']['if-no-files-found'], 'error')

    def test_native_commands_are_identical_ordered_and_individually_blocking(self):
        """Require identical ordered native commands with no optional jobs or steps."""
        windows_path = ".github/workflows/native-windows.yml"
        self.assertEqual(self.workflow["jobs"]["native-windows"], {
            "uses": f"./{windows_path}", "with": {"release_commit": "${{ inputs.release_commit }}"},
        })
        windows = yaml.load((ROOT / windows_path).read_text(), Loader=yaml.BaseLoader)
        self.assertEqual(windows["on"], {"workflow_call": {"inputs": {"release_commit": {"type": "string"}}}})
        self.assertEqual(windows["permissions"], {"contents": "read"})
        self.assertEqual(windows["jobs"]["windows"]["defaults"]["run"]["shell"], "pwsh")
        for workflow, job_id in ((self.workflow, "native-macos"),
                                 (windows, "windows"),
                                 (self.scheduled, "compat-macos"),
                                 (self.scheduled, "compat-windows")):
            with self.subTest(job=job_id):
                job = workflow["jobs"][job_id]
                self.assertNotIn("if", job)
                self.assertNotIn("continue-on-error", job)
                runs = [step for step in job["steps"] if "run" in step]
                self.assertEqual([step["run"].strip() for step in runs], list(NATIVE_COMMANDS))
                self.assertEqual(len({step["name"] for step in runs}), 9)
                for step in job["steps"]:
                    self.assertNotIn("if", step)
                    self.assertNotIn("continue-on-error", step)
                for step in runs:
                    self.assertTrue(step["name"])
                    self.assertEqual(len(step["run"].strip().splitlines()), 1)
                    if job_id == "compat-windows":
                        self.assertEqual(step["shell"], "pwsh")

    def test_macos_ci_job_uses_pinned_actions_and_minimal_permissions(self):
        """Check the macOS runner, timeout, permissions, and pinned actions and toolchain."""
        job = self.workflow["jobs"]["native-macos"]
        self.assertEqual(job["runs-on"], "macos-15")
        self.assertEqual(self.scheduled["jobs"]["compat-macos"]["runs-on"], "macos-15")
        self.assertEqual(job["timeout-minutes"], "45")
        self.assertEqual(job["permissions"], {"contents": "read"})
        actions = [step for step in job["steps"] if "uses" in step]
        self.assertEqual([step["uses"] for step in actions],
                         [step["uses"] for step in self.steps[:2]])
        for step in actions:
            self.assertRegex(step["uses"], r"@[0-9a-f]{40}$")
        self.assertEqual(actions[0]["with"]["persist-credentials"], "false")
        self.assertEqual(actions[1]["with"]["toolchain"], "1.89.0")

    def test_workflow_toolchains_and_cache_keys_are_migrated(self):
        """Require the migrated toolchain and cache keys in both workflows."""
        for name, workflow in (("ci", self.workflow), ("scheduled", self.scheduled)):
            with self.subTest(workflow=name):
                self.assertNotIn("1.88", (ROOT / f".github/workflows/{name}.yml").read_text())
                self.assertEqual(workflow["env"]["RUSTUP_TOOLCHAIN"], "1.89.0")
                for job in workflow["jobs"].values():
                    for step in job.get("steps", []):  # reusable workflow callers have no steps
                        action = step.get("uses", "")
                        if action.startswith("dtolnay/rust-toolchain@"):
                            self.assertEqual(step["with"]["toolchain"], "1.89.0")
                        if action.startswith("actions/cache@"):
                            for key in ("key", "restore-keys"):
                                self.assertIn("-1.89.0-", step["with"][key])
        self.assertEqual(self.scheduled["jobs"]["full-linux"]["name"],
                         "full validation (linux, 1.89.0)")
        self.assertEqual(self.scheduled["jobs"]["vuln-extended"]["name"],
                         "extended dependency security scan")

    def run_required_check(self, results):
        """Execute the workflow's required gate with supplied dependency results."""
        step, = self.workflow["jobs"]["required"]["steps"]
        self.assertNotIn("if", step)
        self.assertNotIn("continue-on-error", step)
        self.assertEqual(step["env"]["NEEDS_JSON"], "${{ toJSON(needs) }}")
        lines = step["run"].splitlines()
        self.assertEqual(lines[0], "python3 - <<'EOF'")
        self.assertEqual(lines[-1], "EOF")
        # Execute the workflow's actual gate, not a Python copy of its logic.
        with mock.patch.dict("os.environ", {"NEEDS_JSON": json.dumps(results)}), \
                redirect_stdout(io.StringIO()):
            exec(compile("\n".join(lines[1:-1]), "required CI status", "exec"), {})

    def test_required_aggregate_rejects_unsuccessful_or_missing_native_and_evidence_jobs(self):
        """Reject failed, cancelled, abandoned, skipped, or absent validation jobs."""
        required = self.workflow["jobs"]["required"]
        self.assertEqual(required["if"], "always()")
        self.assertNotIn("continue-on-error", required)
        self.assertEqual(required["needs"], [
            "clippy", "rust", "native-macos", "native-windows", "generated-rust", "manifest-cases",
            "package", "security", "parser-checks", "actionlint", "dependency-review", "uniffi-go",
        ])
        passing = {job: {"result": "success"} for job in required["needs"]}
        self.run_required_check(passing)
        for job in ("rust", "native-macos", "native-windows", "generated-rust", "manifest-cases", "parser-checks", "security", "uniffi-go"):
            for result in ("failure", "cancelled", "abandoned", "skipped", None):
                with self.subTest(job=job, result=result):
                    results = {**passing, job: {"result": result}}
                    if result is None:
                        del results[job]
                    with self.assertRaises(SystemExit):
                        self.run_required_check(results)

    def test_required_aggregate_preserves_dependency_review_exceptions(self):
        """Allow skipped dependency review or failure without manifests, but reject failure with manifests."""
        passing = {job: {"result": "success"}
                   for job in self.workflow["jobs"]["required"]["needs"]}
        for result, manifests, rejected in (
            ("skipped", None, False),
            ("failure", "false", False),
            ("failure", "true", True),
        ):
            with self.subTest(result=result, manifests=manifests):
                results = {**passing, "dependency-review": {
                    "result": result, "outputs": {"has_manifests": manifests},
                }}
                if rejected:
                    with self.assertRaises(SystemExit):
                        self.run_required_check(results)
                else:
                    self.run_required_check(results)


if __name__ == "__main__":
    unittest.main()
