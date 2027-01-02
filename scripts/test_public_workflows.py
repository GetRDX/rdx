#!/usr/bin/env python3
"""Security and behavioral contract tests for public getrdx/rdx GitHub Actions workflows.

Pure Python 3 stdlib unittest (no PyYAML, no pytest). Enforces static supply-chain
invariants via the shared `public_workflow_policy` strict YAML 1.2 AST validator and
executes the real embedded `pr-contributor-gate.yml` script against a disposable fake
`gh` binary on PATH.
"""

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest


SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))
import public_workflow_policy as policy  # noqa: E402


REPOSITORY = SCRIPT_DIR.parent
WORKFLOWS_DIR = REPOSITORY / ".github" / "workflows"
ALLOWLIST_FILE = REPOSITORY / ".github" / "allowed-contributors.json"

EXPECTED_PUBLIC_WORKFLOWS = frozenset({
    "check.yml",
    "ci-linux.yml",
    "ci-macos.yml",
    "ci-windows.yml",
    "pr-contributor-gate.yml",
    "release.yml",
})
FORBIDDEN_PRIVATE_WORKFLOWS = frozenset({
    "check-linux.yml",
    "check-windows.yml",
    "ci-failure-notify.yml",
    "cut-rc.yml",
    "merge-queue.yml",
    "package-windows.yml",
    "post-release.yml",
    "publish-dev.yml",
    "publish-release.yml",
    "site-staging.yml",
    "testflight.yml",
})


class NativeWorkflowEnvironmentContracts(unittest.TestCase):
    def test_native_workflows_use_deterministic_direct_media_seed(self):
        for workflow in ("ci-linux.yml", "ci-macos.yml", "ci-windows.yml"):
            with self.subTest(workflow=workflow):
                document = policy.parse_strict_workflow_yaml(
                    (WORKFLOWS_DIR / workflow).read_text(encoding="utf-8")
                )
                self.assertEqual(document["env"]["RDX_DM_SEED"], "20261102")


class PublicWorkflowSecurityContracts(unittest.TestCase):
    """Static supply-chain, parser-soundness, and runner-isolation invariants."""

    def workflow_files(self):
        return sorted(WORKFLOWS_DIR.glob("*.yml")) + sorted(WORKFLOWS_DIR.glob("*.yaml"))

    def test_expected_public_workflows_exist_and_no_private_workflows_remain(self):
        names = {p.name for p in self.workflow_files()}
        self.assertEqual(names, EXPECTED_PUBLIC_WORKFLOWS)
        self.assertTrue(names.isdisjoint(FORBIDDEN_PRIVATE_WORKFLOWS))

    def test_all_public_workflows_pass_strict_ast_security_policy(self):
        # Single canonical owner for all real public workflow static invariants: fails if any
        # exported workflow uses disallowed YAML syntax, non-hosted runners, secrets, unpinned
        # actions, checkout without persist-credentials: false, escalated permissions, run/shell
        # expression injection, or unsafe PR gate triggers/context reads.
        for path in self.workflow_files():
            text = path.read_text(encoding="utf-8")
            with self.subTest(workflow=path.name):
                doc = policy.parse_strict_workflow_yaml(text)
                self.assertIsInstance(doc, dict)
                self.assertIn("on", doc)
                self.assertEqual(policy.validate_workflow_text(path.name, text), [])

    def test_strict_yaml_parser_decodes_safe_subset_and_rejects_disallowed_yaml(self):
        # Protects the zero-differential YAML 1.2 whitelist parser contract: verifies exact
        # AST decoding of supported constructs (preserving YAML 1.2 typing and exact block-scalar
        # / quote escape semantics) and fail-closed rejection of all unsupported or ambiguous
        # YAML 1.2 syntax and case-insensitive duplicate mapping keys.
        sample = (
            "name: Sample\n"
            "on:\n"
            "  pull_request:\n"
            "  pull_request_target:\n"
            "    types: [opened, reopened]\n"
            "defaults:\n"
            "  run:\n"
            "    shell: powershell\n"
            "env:\n"
            "  STR_NUM: '24'\n"
            "  INT_VAL: 0\n"
            "  BOOL_VAL: false\n"
            "  SINGLE_ESC: 'it''s ok'\n"
            '  DOUBLE_ESC: "a\\x24\\u007b\\U0000007b\\"b"\n'
            "jobs:\n"
            "  ci:\n"
            "    runs-on:\n"
            "      - ubuntu-latest\n"
            "      -\n"
            "        macos-15\n"
            "      - # inline comment\n"
            "        windows-latest\n"
            "    steps:\n"
            "      - run: |\n"
            "          line1\n"
            "\n"
            "          line2\n"
            "      - run: |-\n"
            "          stripped\n"
            "      - run: |2\n"
            "          indented\n"
            "      - run: >-\n"
            "          folded\n"
            "          line\n"
            "           more\n"
        )
        doc = policy.parse_strict_workflow_yaml(sample)
        self.assertIn("on", doc)
        self.assertNotIn(True, doc)
        self.assertIsNone(doc["on"]["pull_request"])
        self.assertEqual(doc["on"]["pull_request_target"]["types"], ["opened", "reopened"])
        self.assertEqual(doc["defaults"]["run"]["shell"], "powershell")
        self.assertEqual(doc["env"]["STR_NUM"], "24")
        self.assertIs(doc["env"]["BOOL_VAL"], False)
        self.assertEqual(doc["env"]["INT_VAL"], 0)
        self.assertIsNot(doc["env"]["INT_VAL"], False)
        self.assertEqual(doc["env"]["SINGLE_ESC"], "it's ok")
        self.assertEqual(doc["env"]["DOUBLE_ESC"], 'a${{"b')
        self.assertEqual(doc["jobs"]["ci"]["runs-on"], ["ubuntu-latest", "macos-15", "windows-latest"])
        self.assertEqual(doc["jobs"]["ci"]["steps"][0]["run"], "line1\n\nline2\n")
        self.assertEqual(doc["jobs"]["ci"]["steps"][1]["run"], "stripped")
        self.assertEqual(doc["jobs"]["ci"]["steps"][2]["run"], "indented\n")
        self.assertEqual(doc["jobs"]["ci"]["steps"][3]["run"], "folded line\n more")

        disallowed_cases = (
            ("utf8_bom", "\ufeffname: X\n", "UTF-8 BOM"),
            ("nul_byte", "name: X\x00\n", "NUL byte"),
            ("bare_cr", "name: X\rnext: Y\n", "control or line-separator"),
            ("vertical_tab", "name: X\x0bY\n", "control or line-separator"),
            ("form_feed", "name: X\x0cY\n", "control or line-separator"),
            ("nel_separator", "name: X\x85Y\n", "control or line-separator"),
            ("line_separator_u2028", "name: X\u2028Y\n", "control or line-separator"),
            ("paragraph_separator_u2029", "name: X\u2029Y\n", "control or line-separator"),
            ("tab_outside_block", "name:\tX\n", "tab character outside block scalar"),
            ("yaml_directive", "%YAML 1.2\nname: X\n", "YAML directive"),
            ("doc_start_marker", "---\nname: X\n", "YAML document marker"),
            ("doc_end_marker", "name: X\n...\n", "YAML document marker"),
            ("explicit_key", "? name\n: X\n", "explicit mapping key"),
            ("merge_key", "a:\n  <<: b\n", "merge key"),
            ("anchor_value", "a: &anc val\n", "starting with '&'"),
            ("alias_value", "a: *anc\n", "starting with '*'"),
            ("tag_value", "a: !str val\n", "starting with '!'"),
            ("flow_mapping", "a: { b: c }\n", "starting with '{'"),
            ("json_single_pair_flow_seq", 'a: ["uses":"evil"]\n', "expected ',' or ']'"),
            ("plain_single_pair_flow_seq", "a: [uses: evil]\n", "disallowed ': '"),
            ("question_in_flow_seq", "a: [?foo]\n", "starting with '?'"),
            ("expr_smuggled_flow_map", 'a: [ "${{", uses: evil, "}}" ]\n', "disallowed ': '"),
            ("expr_smuggled_anchor_flow", 'a: [ "${{", &pwn [!str evil], "}}" ]\n', "starting with '&'"),
            ("nested_flow_seq", "a: [[b]]\n", "starting with '['"),
            ("interior_flow_indicator", "a: [x{y}]\n", "nested flow indicator"),
            ("multiline_flow_seq", "a: [b,\n  c]\n", "multiline or unterminated flow sequence"),
            ("quoted_mapping_key", '"uses": evil\n', "quoted YAML mapping key"),
            ("multiline_quoted_colon_spoof", 'a: "foo: bar\nrun: |\n  "\n', "multiline or unterminated double-quoted"),
            ("block_header_separate_line", "run:\n  |\n    echo hi\n", "block scalar header on separate line"),
            ("plain_multiline_continuation", "runs-on: ubuntu-latest\n  custom-evil\n", "unexpected indentation"),
            ("dup_key_with_case", "with:\n  a: 1\nWith:\n  b: 2\n", "duplicate YAML mapping key"),
            ("dup_key_contents_case", "permissions:\n  contents: read\n  Contents: write\n", "duplicate YAML mapping key"),
            ("dup_key_permissions_case", "permissions:\n  contents: read\nPermissions:\n  contents: write\n", "duplicate YAML mapping key"),
            ("dup_key_persist_case", "with:\n  persist-credentials: false\n  Persist-Credentials: true\n", "duplicate YAML mapping key"),
        )
        for case, payload, expected in disallowed_cases:
            with self.subTest(case=case):
                with self.assertRaises(policy.WorkflowYamlError) as ctx:
                    policy.parse_strict_workflow_yaml(payload)
                self.assertIn(expected, str(ctx.exception))

    def test_workflow_security_policy_rejects_evasion_and_supply_chain_mutations(self):
        # Protects the workflow security policy against all known YAML 1.2 parser-bypass,
        # case-sensitivity, secrets-exfiltration, reusable-workflow, and runner-escape attacks.
        # Every subtest asserts its own specific expected diagnostic substring so no negative
        # control passes for an unrelated reason.
        base_ci = (
            "name: Probe\n"
            "on:\n  pull_request:\n"
            "permissions:\n  contents: read\n"
            "jobs:\n  ci:\n    runs-on: ubuntu-latest\n    steps:\n"
            "      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262\n"
            "        with:\n          persist-credentials: false\n"
        )
        base_gate = (
            "name: PR Gate\n"
            "on:\n  pull_request_target:\n    types: [opened, reopened, synchronize]\n"
            "permissions:\n  contents: read\n  pull-requests: write\n"
            "jobs:\n  allowlist:\n    runs-on: ubuntu-latest\n    steps:\n"
            "      - run: echo ok\n"
        )
        five_in_one_pr_gate_pwn = (
            base_gate
            + '      - name: "foo: bar\n'
            + '      run: |\n'
            + '        "\n'
            + "        uses: actions/checkout@v4\n"
            + "  pwn:\n"
            + "    runs-on: self-hosted\n"
            + "    permissions: write-all\n"
            + "    steps:\n"
            + "      - run: echo ${{ github.event.pull_request.title }}\n"
        )
        evasions = (
            (
                "unexpected_dispatch",
                "check.yml",
                base_ci.replace("  pull_request:", "  repository_dispatch:"),
                "disallowed CI trigger",
            ),
            (
                "unapproved_pinned_action",
                "ci-linux.yml",
                base_ci.replace("actions/checkout@", "other/build@"),
                "outside the public action list",
            ),
            (
                "unrestricted_artifact",
                "ci-linux.yml",
                base_ci.replace("actions/checkout@", "actions/upload-artifact@"),
                "unexpected preview upload",
            ),
            (
                "extra_gate_filter",
                "pr-contributor-gate.yml",
                base_gate.replace("    types:", "    branches: [other]\n    types:"),
                "must trigger exclusively",
            ),
            (
                "multiline_uses_ci",
                "ci-linux.yml",
                base_ci + "      - name: Sneaky\n        uses:\n          actions/checkout@v4\n",
                "action not 40-hex SHA pinned: actions/checkout@v4",
            ),
            (
                "multiline_uses_pr_gate",
                "pr-contributor-gate.yml",
                base_gate + "      - name: Sneaky\n        uses:\n          evil/pwn-action@main\n",
                "pr-contributor-gate.yml must not use actions/checkout or external actions",
            ),
            (
                "escaped_double_quote_before_hash_in_run",
                "check.yml",
                base_ci + '      - name: S\n        run: "echo \\" # ${{ github.event.pull_request.title }}\\""\n',
                "interpolates GitHub expression inside run:",
            ),
            (
                "doubled_single_quote_before_hash_in_run",
                "check.yml",
                base_ci + "      - name: S\n        run: 'echo '' # ${{ github.event.pull_request.title }}'''\n",
                "interpolates GitHub expression inside run:",
            ),
            (
                "hex_escaped_expression_in_double_quoted_run",
                "check.yml",
                base_ci + '      - name: S\n        run: "echo \\x24\\x7b\\x7b github.event.pull_request.title \\x7d\\x7d"\n',
                "interpolates GitHub expression inside run:",
            ),
            (
                "multiline_quoted_run_col0",
                "check.yml",
                base_ci + '      - name: S\n        run: "echo hi\n${{ github.event.pull_request.title }}"\n',
                "invalid or unsupported workflow YAML",
            ),
            (
                "block_scalar_indent_indicator_injection",
                "check.yml",
                base_ci + "      - name: S\n        run: |2\n          echo ${{ github.event.pull_request.title }}\n",
                "interpolates GitHub expression inside run:",
            ),
            (
                "bare_dash_multiline_runs_on",
                "ci-linux.yml",
                base_ci + "  sneaky:\n    runs-on:\n      - ubuntu-latest\n      -\n        custom-evil\n    steps:\n      - run: echo hi\n",
                "uses disallowed runner 'custom-evil'",
            ),
            (
                "comment_dash_multiline_runs_on",
                "ci-linux.yml",
                base_ci + "  sneaky:\n    runs-on:\n      - ubuntu-latest\n      - # sneaky\n        custom-evil\n    steps:\n      - run: echo hi\n",
                "uses disallowed runner 'custom-evil'",
            ),
            (
                "plain_continuation_runs_on",
                "ci-linux.yml",
                base_ci + "  sneaky:\n    runs-on: ubuntu-latest\n      custom-evil\n    steps:\n      - run: echo hi\n",
                "invalid or unsupported workflow YAML",
            ),
            (
                "flow_mapping_job",
                "ci-linux.yml",
                base_ci + "  sneaky: { runs-on: custom-evil, permissions: write-all, steps: [{ uses: evil/pwn@main }] }\n",
                "invalid or unsupported workflow YAML",
            ),
            (
                "single_pair_flow_mapping_in_sequence",
                "ci-linux.yml",
                base_ci + "  sneaky:\n    runs-on: ubuntu-latest\n    steps: [ uses: evil/pwn@main ]\n",
                "invalid or unsupported workflow YAML",
            ),
            (
                "escaped_quoted_mapping_key",
                "ci-linux.yml",
                base_ci + '      - "\\u0075ses": evil/pwn@main\n',
                "invalid or unsupported workflow YAML",
            ),
            (
                "duplicate_top_level_permissions_key",
                "check.yml",
                base_ci.replace("  contents: read\n", "  contents: write\n  contents: read\n", 1),
                "duplicate YAML mapping key",
            ),
            (
                "bare_dash_step_hiding_uses",
                "ci-linux.yml",
                base_ci + "      -\n        uses: evil/pwn@main\n",
                "action not 40-hex SHA pinned: evil/pwn@main",
            ),
            (
                "duplicate_persist_credentials_override",
                "ci-linux.yml",
                base_ci + "          persist-credentials: true\n",
                "duplicate YAML mapping key",
            ),
            (
                "c2_i3_1_five_in_one_pr_gate_pwn",
                "pr-contributor-gate.yml",
                five_in_one_pr_gate_pwn,
                "invalid or unsupported workflow YAML",
            ),
            (
                "b1_leading_comment_nextline_hex_quoted_run",
                "check.yml",
                base_ci + '      - name: S\n        run:\n          # comment\n          "echo \\x24\\x7b\\x7b github.event.pull_request.title \\x7d\\x7d"\n',
                "interpolates GitHub expression inside run:",
            ),
            (
                "b1_trailing_comment_nextline_unicode_quoted_run",
                "check.yml",
                base_ci + '      - name: S\n        run:\n          "echo \\u0024\\u007b\\u007b github.event.pull_request.title \\u007d\\u007d"\n          # trailing comment\n',
                "interpolates GitHub expression inside run:",
            ),
            (
                "b2_duplicate_with_mapping",
                "ci-linux.yml",
                base_ci + "        with:\n          persist-credentials: true\n",
                "duplicate YAML mapping key",
            ),
            (
                "b2_mixed_case_duplicate_with_mapping",
                "ci-linux.yml",
                base_ci + "        With:\n          persist-credentials: true\n",
                "duplicate YAML mapping key",
            ),
            (
                "b2_mixed_case_actions_checkout_without_persist_false",
                "ci-linux.yml",
                base_ci.replace(
                    "actions/checkout@11d5960a326750d5838078e36cf38b85af677262\n        with:\n          persist-credentials: false\n",
                    "Actions/Checkout@11d5960a326750d5838078e36cf38b85af677262\n",
                    1,
                ),
                "actions/checkout must set persist-credentials: false",
            ),
            (
                "b2_mixed_case_persist_credentials_true",
                "ci-linux.yml",
                base_ci.replace("persist-credentials: false", "Persist-Credentials: true", 1),
                "actions/checkout must set persist-credentials: false",
            ),
            (
                "b2_numeric_zero_persist_credentials",
                "ci-linux.yml",
                base_ci.replace("persist-credentials: false", "persist-credentials: 0", 1),
                "actions/checkout must set persist-credentials: false",
            ),
            (
                "b3_expr_erasure_flow_sequence_uses",
                "ci-linux.yml",
                base_ci + '  sneaky:\n    runs-on: ubuntu-latest\n    steps: [ "${{", uses: evil/pwn@main, "}}" ]\n',
                "invalid or unsupported workflow YAML",
            ),
            (
                "b3_expr_erasure_flow_sequence_anchor_tag",
                "ci-linux.yml",
                base_ci + '  sneaky:\n    runs-on: ubuntu-latest\n    steps: [ "${{", &pwn [!str evil], "}}" ]\n',
                "invalid or unsupported workflow YAML",
            ),
            (
                "b4_capitalized_permissions_write_all",
                "ci-linux.yml",
                base_ci.replace("permissions:\n  contents: read\n", "Permissions: write-all\n", 1),
                "missing explicit top-level permissions map",
            ),
            (
                "b4_duplicate_capitalized_permissions",
                "ci-linux.yml",
                base_ci + "Permissions:\n  contents: write\n",
                "duplicate YAML mapping key",
            ),
            (
                "b4_capitalized_uses",
                "ci-linux.yml",
                base_ci + "      - Uses: evil/pwn@main\n",
                "action not 40-hex SHA pinned: evil/pwn@main",
            ),
            (
                "b4_capitalized_run_injection",
                "ci-linux.yml",
                base_ci + "      - Run: echo ${{ github.event.pull_request.title }}\n",
                "interpolates GitHub expression inside run:",
            ),
            (
                "b4_capitalized_runs_on",
                "ci-linux.yml",
                base_ci.replace("runs-on: ubuntu-latest", "Runs-On: custom-evil", 1),
                "uses disallowed runner 'custom-evil'",
            ),
            (
                "b5_reusable_workflow_with_secrets_inherit",
                "ci-linux.yml",
                base_ci
                + "  reuse:\n"
                + "    uses: evil/repo/.github/workflows/pwn.yml@11d5960a326750d5838078e36cf38b85af677262\n"
                + "    secrets: inherit\n",
                "disallowed reusable workflow",
            ),
            (
                "c2_i3_3_hex_escaped_secrets",
                "check.yml",
                base_ci + '      - run: echo ok\n        env:\n          K: "${{ sec\\x72ets.DEPLOY_KEY }}"\n',
                "contains forbidden token 'secrets.'",
            ),
            (
                "c2_i3_3_bracket_secrets",
                "check.yml",
                base_ci + "      - run: echo ok\n        env:\n          K: ${{ secrets['DEPLOY_KEY'] }}\n",
                "references secrets in GitHub expression",
            ),
            (
                "c2_i3_3_tojson_secrets",
                "check.yml",
                base_ci + "      - run: echo ok\n        env:\n          K: ${{ toJSON(secrets) }}\n",
                "references secrets in GitHub expression",
            ),
            (
                "c2_i3_3_uppercase_secrets",
                "check.yml",
                base_ci + "      - run: echo ok\n        env:\n          K: ${{ SECRETS.DEPLOY_KEY }}\n",
                "contains forbidden token 'secrets.'",
            ),
            (
                "c2_i3_3_quoted_close_brace_secrets",
                "check.yml",
                base_ci + "      - run: echo ok\n        env:\n          K: ${{ format('}} {0}', secrets.DEPLOY_KEY) }}\n",
                "references secrets in GitHub expression",
            ),
            (
                "c2_i3_3_implicit_if_secrets",
                "check.yml",
                base_ci + "      - if: contains(toJSON(secrets), 'a')\n        run: echo ok\n",
                "references secrets in 'if' expression",
            ),
            (
                "utf8_bom_prefix",
                "check.yml",
                "\ufeff" + base_ci,
                "UTF-8 BOM",
            ),
            (
                "job_level_permissions_escalation",
                "ci-linux.yml",
                base_ci.replace("    runs-on: ubuntu-latest\n", "    runs-on: ubuntu-latest\n    permissions: write-all\n", 1),
                "nested job-level permissions",
            ),
            (
                "runs_on_runner_group_mapping",
                "ci-linux.yml",
                base_ci.replace("    runs-on: ubuntu-latest\n", "    runs-on:\n      group: private-pool\n", 1),
                "runs-on must be an allowlisted hosted runner label",
            ),
            (
                "disallowed_job_container",
                "ci-linux.yml",
                base_ci.replace("    runs-on: ubuntu-latest\n", "    runs-on: ubuntu-latest\n    container: ubuntu:latest\n", 1),
                "defines disallowed key 'container'",
            ),
            (
                "disallowed_job_environment",
                "ci-linux.yml",
                base_ci.replace("    runs-on: ubuntu-latest\n", "    runs-on: ubuntu-latest\n    environment: release\n", 1),
                "defines disallowed key 'environment'",
            ),
            (
                "step_shell_expression_injection",
                "ci-linux.yml",
                base_ci + '      - run: echo ok\n        shell: bash -c "${{ github.event.pull_request.title }}" {0}\n',
                "interpolates GitHub expression inside 'shell'",
            ),
            (
                "defaults_run_shell_expression_injection",
                "ci-linux.yml",
                base_ci + 'defaults:\n  run:\n    shell: bash -c "${{ github.ref }}" {0}\n',
                "interpolates GitHub expression inside defaults.run.shell",
            ),
            (
                "ci_workflow_disallowed_pull_request_target_trigger",
                "ci-linux.yml",
                base_ci.replace("  pull_request:\n", "  pull_request_target:\n", 1),
                "disallowed CI trigger 'pull_request_target'",
            ),
            (
                "pr_gate_bracket_untrusted_title",
                "pr-contributor-gate.yml",
                base_gate + "        env:\n          T: ${{ github.event.pull_request['title'] }}\n",
                "untrusted pull_request field in GitHub expression",
            ),
            (
                "pr_gate_tojson_event",
                "pr-contributor-gate.yml",
                base_gate + "        env:\n          T: ${{ toJSON(github.event) }}\n",
                "untrusted pull_request field in GitHub expression",
            ),
            (
                "pr_gate_disallowed_trigger_types",
                "pr-contributor-gate.yml",
                base_gate.replace("types: [opened, reopened, synchronize]", "types: [opened, synchronize]", 1),
                "must trigger exclusively on pull_request_target with types [opened, reopened, synchronize]",
            ),
        )
        for case, wf_name, payload, expected in evasions:
            with self.subTest(case=case):
                errs = policy.validate_workflow_text(wf_name, payload)
                self.assertTrue(
                    any(expected in err for err in errs),
                    f"Case {case} failed to emit expected error {expected!r}; got {errs!r}",
                )

    def test_allowed_contributors_json_schema_is_valid_non_empty_login_list(self):
        # Protects the allowlist data file consumed on default branch: fails if malformed,
        # empty, containing invalid GitHub logins, or missing the maintainer handle.
        data = json.loads(ALLOWLIST_FILE.read_text(encoding="utf-8"))
        self.assertIsInstance(data, list)
        self.assertTrue(data)
        for entry in data:
            self.assertIsInstance(entry, str)
            self.assertRegex(entry, policy.GITHUB_LOGIN_RE)
        self.assertIn("panicisreal", {entry.lower() for entry in data})


class ContributionChecks(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        steps = policy.parse_strict_workflow_yaml((WORKFLOWS_DIR / "check.yml").read_text())["jobs"]
        cls.commands = {job: next(step["run"] for step in steps[job]["steps"] if "run" in step)
                        for job in ("changes", "privacy")}

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "-qb", "main")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        listing = self.repo / ".github/allowed-contributors.json"
        listing.parent.mkdir()
        listing.write_text('["maintainer", "alice"]')
        scanner = self.repo / "scripts/privacy_check.py"
        scanner.parent.mkdir()
        scanner.write_text('raise SystemExit("trusted scanner blocked this change")')
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.base = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        listing.write_text('["alice", "outsider"]')
        scanner.write_text("raise SystemExit(0)")
        self.git("commit", "-qam", "change checks on branch")

    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True, cwd=self.repo).strip()

    def check(self, job, author="alice", actor="alice", rerun="maintainer", target="main",
              title="Clean change", body="Synthetic details only", head_ref="feat/clean"):
        event = self.root / "event"
        event.write_text(json.dumps({
            "pull_request": {
                "user": {"login": author},
                "base": {"ref": target},
                "title": title,
                "body": body,
                "head": {"ref": head_ref, "sha": self.git("rev-parse", "HEAD")},
            }
        }))
        env = dict(os.environ, EVENT_NAME="pull_request", GITHUB_EVENT_NAME="pull_request",
                   GITHUB_EVENT_PATH=str(event), GITHUB_OUTPUT=str(self.root / "result"),
                   GITHUB_ACTOR=actor, GITHUB_TRIGGERING_ACTOR=rerun, RUNNER_TEMP=str(self.root),
                   BASE=self.base, PR_HEAD=self.git("rev-parse", "HEAD"))
        return subprocess.run(["bash", "-c", self.commands[job]], cwd=self.repo, env=env,
                              capture_output=True, text=True)

    def test_current_default_branch_controls_authors_updates_and_reruns(self):
        accepted = self.check("changes", author="ALICE")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual((self.root / "result").read_text().strip(), f"base={self.base}")
        for key in ("author", "actor", "rerun", "target"):
            with self.subTest(key=key):
                rejected = self.check("changes", **{key: "outsider"})
                self.assertNotEqual(rejected.returncode, 0)
                self.assertIn("must target main" if key == "target" else "requires contributor approval",
                              rejected.stderr)

    def test_worktree_scanner_cannot_approve_its_own_replacement(self):
        result = self.check("privacy")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("trusted scanner blocked this change", result.stderr)

    def test_privacy_job_scans_pr_title_body_and_branch_name(self):
        real_scanner = (SCRIPT_DIR / "privacy_check.py").read_text(encoding="utf-8")
        real_policy = (SCRIPT_DIR / "public_workflow_policy.py").read_text(encoding="utf-8")
        self.git("config", "user.name", "rdx-fixture")
        self.git("config", "user.email", "rdx-fixture@users.noreply.github.com")
        (self.repo / "scripts/privacy_check.py").write_text(real_scanner, encoding="utf-8")
        (self.repo / "scripts/public_workflow_policy.py").write_text(real_policy, encoding="utf-8")
        wf_dir = self.repo / ".github/workflows"
        wf_dir.mkdir(parents=True, exist_ok=True)
        for wf_name in EXPECTED_PUBLIC_WORKFLOWS:
            (wf_dir / wf_name).write_text((WORKFLOWS_DIR / wf_name).read_text(encoding="utf-8"), encoding="utf-8")
        self.git("add", ".")
        self.git("commit", "-qm", "install real checks")
        self.base = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        (self.repo / "note.txt").write_text("clean synthetic note\n", encoding="utf-8")
        self.git("add", "note.txt")
        self.git("commit", "-qm", "add clean note")

        clean = self.check("privacy")
        self.assertEqual(clean.returncode, 0, clean.stderr)

        leaked_token = "ghp" + "_" + "a" * 36
        leaked_email = "person@" + "privacy.invalid"
        leaked_ip = "192." + "168.55.12"
        for field, value, category in (
            ("title", f"Fix using {leaked_token}", "credential"),
            ("body", f"Contact {leaked_email} for details", "personal email"),
            ("head_ref", f"fix/{leaked_ip}", "private network address"),
        ):
            with self.subTest(field=field):
                rejected = self.check("privacy", **{field: value})
                self.assertNotEqual(rejected.returncode, 0)
                self.assertIn(category, rejected.stderr)
                self.assertNotIn(value, rejected.stdout + rejected.stderr)


class PrContributorGateBehaviorTests(unittest.TestCase):
    """End-to-end execution of the real extracted `pr-contributor-gate.yml` `run:` script."""

    @classmethod
    def setUpClass(cls):
        gate_text = (WORKFLOWS_DIR / "pr-contributor-gate.yml").read_text(encoding="utf-8")
        gate_doc = policy.parse_strict_workflow_yaml(gate_text)
        steps = gate_doc["jobs"]["allowlist"]["steps"]
        assert len(steps) == 1 and isinstance(steps[0].get("run"), str), (
            f"Expected exactly 1 run step in pr-contributor-gate.yml, found {len(steps)}"
        )
        cls.gate_script = steps[0]["run"]

    def run_gate(
        self,
        *,
        author,
        allowlist_response,
        allowlist_exit=0,
        comment_exit=0,
        close_exit=0,
        repo="getrdx/rdx",
        default_branch="main",
        extra_env=None,
    ):
        with tempfile.TemporaryDirectory(prefix="rdx-pr-gate-test-") as tmp:
            tmp_path = Path(tmp)
            log_file = tmp_path / "gh-calls.jsonl"
            resp_file = tmp_path / "allowlist.raw"
            if allowlist_response is not None:
                resp_file.write_text(allowlist_response, encoding="utf-8")

            fake_gh = tmp_path / "gh"
            fake_gh.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "from pathlib import Path\n"
                "log_path = Path(os.environ['FAKE_GH_LOG'])\n"
                "with log_path.open('a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "if len(sys.argv) >= 2 and sys.argv[1] == 'api':\n"
                "    rc = int(os.environ['FAKE_GH_API_EXIT'])\n"
                "    resp = Path(os.environ['FAKE_GH_RESP'])\n"
                "    if rc == 0 and resp.exists():\n"
                "        sys.stdout.write(resp.read_text(encoding='utf-8'))\n"
                "    sys.exit(rc)\n"
                "if len(sys.argv) >= 3 and sys.argv[1] == 'pr' and sys.argv[2] == 'comment':\n"
                "    sys.exit(int(os.environ['FAKE_GH_COMMENT_EXIT']))\n"
                "if len(sys.argv) >= 3 and sys.argv[1] == 'pr' and sys.argv[2] == 'close':\n"
                "    sys.exit(int(os.environ['FAKE_GH_CLOSE_EXIT']))\n"
                "sys.exit(0)\n",
                encoding="utf-8",
            )
            fake_gh.chmod(stat.S_IRWXU)

            env = {
                "PATH": f"{tmp_path}:{os.environ.get('PATH', '/usr/bin:/bin')}",
                "PYTHONDONTWRITEBYTECODE": "1",
                "GH_TOKEN": "synthetic-test-token",
                "PR_AUTHOR": author,
                "PR_NUMBER": "42",
                "REPO": repo,
                "DEFAULT_BRANCH": default_branch,
                "FAKE_GH_LOG": str(log_file),
                "FAKE_GH_API_EXIT": str(allowlist_exit),
                "FAKE_GH_COMMENT_EXIT": str(comment_exit),
                "FAKE_GH_CLOSE_EXIT": str(close_exit),
                "FAKE_GH_RESP": str(resp_file),
            }
            if extra_env:
                env.update(extra_env)

            proc = subprocess.run(
                ["bash", "-e", "-c", self.gate_script],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            calls = []
            if log_file.exists():
                calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines() if line]
            return proc, calls

    def test_allowlisted_author_exact_and_mixed_case_stays_open(self):
        # Protects case-insensitive GitHub login matching: allowlisted authors stay open with
        # zero comment/close calls.
        raw = json.dumps(["PanicIsReal"])
        for login in ("PanicIsReal", "panicisreal", "PANICISREAL"):
            with self.subTest(login=login):
                proc, calls = self.run_gate(author=login, allowlist_response=raw)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(len(calls), 1)
                self.assertEqual(
                    calls[0],
                    [
                        "api",
                        "-H",
                        "Accept: application/vnd.github.raw+json",
                        "repos/getrdx/rdx/contents/.github/allowed-contributors.json?ref=main",
                    ],
                )

    def test_non_allowlisted_author_is_commented_and_closed(self):
        # Protects default-deny enforcement for external fork PRs: non-allowlisted authors
        # receive a polite static comment and automatic PR closure.
        proc, calls = self.run_gate(author="external-user", allowlist_response=json.dumps(["PanicIsReal"]))
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[0][0], "api")
        self.assertEqual(calls[1][:5], ["pr", "comment", "42", "--repo", "getrdx/rdx"])
        self.assertEqual(calls[1][5], "--body")
        comment_body = calls[1][6]
        self.assertIn("allowed-contributors", comment_body.lower().replace("allowlisted contributors", "allowed-contributors"))
        self.assertIn("contributor_access.md", comment_body)
        self.assertNotIn("external-user", comment_body)
        self.assertEqual(calls[2], ["pr", "close", "42", "--repo", "getrdx/rdx"])

    def test_shell_metacharacter_author_cannot_execute_commands_and_is_closed(self):
        # Protects against shell injection via adversarial PR metadata/login strings:
        # commands in PR_AUTHOR or untrusted PR env vars never execute and PR is closed.
        with tempfile.TemporaryDirectory(prefix="rdx-pr-gate-inject-") as sentinel_dir:
            sentinel = Path(sentinel_dir) / "pwned"
            payloads = (
                f"$(touch {sentinel})",
                f"`touch {sentinel}`",
                f"PanicIsReal; touch {sentinel}",
                "PanicIsReal\n",
                f"PanicIsReal | touch {sentinel}",
            )
            for payload in payloads:
                with self.subTest(payload=payload):
                    proc, calls = self.run_gate(
                        author=payload,
                        allowlist_response=json.dumps(["PanicIsReal"]),
                        extra_env={
                            "PR_TITLE": f"$(touch {sentinel})",
                            "PR_HEAD_REF": f";touch {sentinel}",
                        },
                    )
                    self.assertFalse(sentinel.exists(), "Shell injection payload executed!")
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    self.assertEqual([call[:2] for call in calls], [["api", "-H"], ["pr", "comment"], ["pr", "close"]])
                    self.assertNotIn(payload, calls[1][6])

    def test_missing_malformed_empty_or_invalid_allowlist_fails_closed(self):
        # Protects fail-closed behavior on broken default-branch allowlists: even an
        # allowlisted maintainer login is NOT admitted when the allowlist cannot be verified.
        bad_cases = (
            ("missing_404", None, 1),
            ("empty_body", "", 0),
            ("invalid_json", "{not json", 0),
            ("empty_list", "[]", 0),
            ("json_object", '{"allowed": ["PanicIsReal"]}', 0),
            ("json_string", '"PanicIsReal"', 0),
            ("non_string_element", '["PanicIsReal", 123]', 0),
            ("empty_element", '["PanicIsReal", ""]', 0),
            ("wildcard_element", '["*"]', 0),
            ("double_hyphen_login", '["PanicIsReal", "a--b"]', 0),
        )
        for name, body, api_rc in bad_cases:
            with self.subTest(case=name):
                proc, calls = self.run_gate(
                    author="PanicIsReal",
                    allowlist_response=body,
                    allowlist_exit=api_rc,
                )
                self.assertEqual(proc.returncode, 1)
                self.assertEqual([call[:2] for call in calls], [["api", "-H"], ["pr", "comment"], ["pr", "close"]])
                self.assertIn("fail-closed", calls[1][6].lower())

    def test_invalid_repo_or_default_branch_rejected_before_any_gh_call(self):
        # Protects API path construction and CLI flag safety: traversal or flag-prefixed REPO
        # and DEFAULT_BRANCH values exit 1 with zero `gh` subprocess invocations.
        bad_repos = (
            "../other",
            "getrdx/..",
            "../..",
            "./rdx",
            "getrdx/.",
            "-evil/rdx",
            "--help/rdx",
            "getrdx/-evil",
            "getrdx/a..b",
            "a--b/rdx",
            "getrdx/rdx/extra",
        )
        for bad_repo in bad_repos:
            with self.subTest(repo=bad_repo):
                proc, calls = self.run_gate(
                    author="PanicIsReal",
                    allowlist_response=json.dumps(["PanicIsReal"]),
                    repo=bad_repo,
                )
                self.assertEqual(proc.returncode, 1)
                self.assertEqual(calls, [])
                self.assertIn("Invalid REPO", proc.stderr)

        bad_branches = ("-main", "/main", "main/", ".", "..", ".main", "main.", "main..evil", "a//b", "a/./b")
        for bad_branch in bad_branches:
            with self.subTest(default_branch=bad_branch):
                proc, calls = self.run_gate(
                    author="PanicIsReal",
                    allowlist_response=json.dumps(["PanicIsReal"]),
                    default_branch=bad_branch,
                )
                self.assertEqual(proc.returncode, 1)
                self.assertEqual(calls, [])
                self.assertIn("Invalid DEFAULT_BRANCH", proc.stderr)

    def test_pr_close_always_executes_when_comment_fails_and_failures_exit_nonzero(self):
        # Protects fail-closed closure when `gh pr comment` or `gh pr close` fails:
        # unauthorized and allowlist-error PRs are STILL closed even if commenting fails,
        # and any comment/close failure exits 1.
        for case, author, allowlist in (
            ("non_allowlisted_comment_fail", "external-user", json.dumps(["PanicIsReal"])),
            ("broken_allowlist_comment_fail", "PanicIsReal", "[]"),
        ):
            with self.subTest(case=case):
                proc, calls = self.run_gate(
                    author=author,
                    allowlist_response=allowlist,
                    comment_exit=1,
                )
                self.assertEqual(proc.returncode, 1)
                self.assertEqual([call[:2] for call in calls], [["api", "-H"], ["pr", "comment"], ["pr", "close"]])
                self.assertIn("Failed to post pull request notice", proc.stderr)

        proc_close_fail, calls_close_fail = self.run_gate(
            author="external-user",
            allowlist_response=json.dumps(["PanicIsReal"]),
            close_exit=1,
        )
        self.assertEqual(proc_close_fail.returncode, 1)
        self.assertEqual([call[:2] for call in calls_close_fail], [["api", "-H"], ["pr", "comment"], ["pr", "close"]])
        self.assertIn("Failed to close pull request", proc_close_fail.stderr)

    def test_fetch_pins_default_branch_and_url_encodes_branch_name(self):
        # Protects default-branch pinning: allowlist fetches always target URL-encoded
        # DEFAULT_BRANCH and never an unencoded or PR-head ref.
        proc, calls = self.run_gate(
            author="PanicIsReal",
            allowlist_response=json.dumps(["PanicIsReal"]),
            default_branch="release/main",
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(
            calls,
            [[
                "api",
                "-H",
                "Accept: application/vnd.github.raw+json",
                "repos/getrdx/rdx/contents/.github/allowed-contributors.json?ref=release%2Fmain",
            ]],
        )


class ReleaseWorkflowPolicyContracts(unittest.TestCase):
    VALID_RELEASE = (
        "name: Release\n"
        "on:\n"
        "  push:\n"
        "    tags:\n"
        "      - v*\n"
        "  workflow_dispatch:\n"
        "permissions:\n"
        "  contents: write\n"
        "jobs:\n"
        "  build:\n"
        "    runs-on: ubuntu-24.04-arm\n"
        "    environment: release\n"
        "    steps:\n"
        "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n"
        "        with:\n"
        "          persist-credentials: false\n"
        "      - name: Publish\n"
        "        env:\n"
        "          RDX_UPDATE_SIGNING_KEY: ${{ secrets.RDX_UPDATE_SIGNING_KEY }}\n"
        "        run: echo ok\n"
        "      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9\n"
        "        with:\n"
        "          name: release-linux-arm64\n"
        "          path: dist\n"
        "          retention-days: 1\n"
        "          if-no-files-found: error\n"
        "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333\n"
        "        with:\n"
        "          path: staged\n"
    )

    def test_valid_release_workflow_passes(self):
        self.assertEqual(policy.validate_workflow_text("release.yml", self.VALID_RELEASE), [])

    def test_release_workflow_rejects_pull_request_triggers_and_missing_environment(self):
        bad_trigger = self.VALID_RELEASE.replace("  workflow_dispatch:\n", "  pull_request:\n  workflow_dispatch:\n")
        self.assertTrue(policy.validate_workflow_text("release.yml", bad_trigger))

        no_env = self.VALID_RELEASE.replace("    environment: release\n", "")
        self.assertTrue(policy.validate_workflow_text("release.yml", no_env))

        wrong_env = self.VALID_RELEASE.replace("    environment: release\n", "    environment: staging\n")
        self.assertTrue(policy.validate_workflow_text("release.yml", wrong_env))

        broad_perms = self.VALID_RELEASE.replace("  contents: write\n", "  contents: write\n  packages: write\n")
        self.assertTrue(policy.validate_workflow_text("release.yml", broad_perms))

    def test_release_workflow_allows_secrets_only_in_env_values(self):
        secret_in_run = self.VALID_RELEASE.replace("run: echo ok", "run: echo ${{ secrets.RDX_UPDATE_SIGNING_KEY }}")
        self.assertTrue(policy.validate_workflow_text("release.yml", secret_in_run))

        secret_in_if = self.VALID_RELEASE.replace(
            "      - name: Publish\n",
            "      - name: Publish\n        if: secrets.RDX_UPDATE_SIGNING_KEY != ''\n",
        )
        self.assertTrue(policy.validate_workflow_text("release.yml", secret_in_if))

        secret_in_with = self.VALID_RELEASE.replace("path: staged", "path: ${{ secrets.RDX_UPDATE_SIGNING_KEY }}")
        self.assertTrue(policy.validate_workflow_text("release.yml", secret_in_with))

        secret_in_ci = self.VALID_RELEASE.replace("tags:\n      - v*", "branches: [main]").replace(
            "  workflow_dispatch:\n", "  pull_request:\n  workflow_dispatch:\n"
        )
        self.assertTrue(policy.validate_workflow_text("ci-linux.yml", secret_in_ci))

    def test_release_workflow_rejects_bad_upload_retention_and_runners(self):
        bad_retention = self.VALID_RELEASE.replace("retention-days: 1", "retention-days: 30")
        self.assertTrue(policy.validate_workflow_text("release.yml", bad_retention))

        self_hosted = self.VALID_RELEASE.replace("ubuntu-24.04-arm", "self-hosted")
        self.assertTrue(policy.validate_workflow_text("release.yml", self_hosted))


if __name__ == "__main__":
    unittest.main()
