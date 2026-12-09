#!/usr/bin/env python3
import re
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]
DIAGNOSTICS = ROOT / ".github/workflows/snp-boot-diagnostics.yml"
TEST_WORKFLOW = ROOT / ".github/workflows/test.yml"
GATE_SCRIPT = ".github/scripts/diagnostic-source-gate"
STATUS_FUNCTIONS = ("always()", "cancelled()", "failure()", "success()")
PUBLISH_PERMISSIONS = ("packages: write", "id-token: write", "attestations: write")


def jobs(text):
    """Split a workflow into {job id: job lines} by its two-space job keys."""
    body = text.split("\njobs:\n", 1)[1]
    found, current = {}, None
    for line in body.splitlines():
        match = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if match:
            current = found.setdefault(match.group(1), [])
        elif current is not None:
            current.append(line)
    return found


def key(lines, name):
    for line in lines:
        match = re.match(rf"^    {name}:\s*(.*)$", line)
        if match:
            return match.group(1)
    return None


def permissions(lines):
    granted, inside = set(), False
    for line in lines:
        if re.match(r"^    permissions:", line):
            inside = True
        elif inside and re.match(r"^      \S", line):
            granted.add(line.strip())
        elif inside:
            break
    return granted


def steps(lines):
    found = []
    for line in lines:
        if line.startswith("      - "):
            found.append([line])
        elif found and line.startswith("        "):
            found[-1].append(line)
    return ["\n".join(step) for step in found]


def runs_selected_source(step):
    return (
        "ref: ${{ inputs.source_revision }}" in step
        or "uses: ./.github/actions/" in step
        or re.search(r"(^|[\s;&|(])bin/", step) is not None
    )


class DiagnosticWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.jobs = jobs(DIAGNOSTICS.read_text())

    def test_gate_job_runs_unconditionally_with_read_only_token(self):
        gate = self.jobs.get("gate")
        self.assertIsNotNone(gate, "jobs.gate is missing")
        self.assertIsNone(key(gate, "if"))
        self.assertLessEqual(permissions(gate), {"contents: read", "actions: read"})
        gate_steps = steps(gate)
        self.assertTrue(any(GATE_SCRIPT in step for step in gate_steps))
        self.assertTrue(any("fetch-depth: 0" in step for step in gate_steps))
        self.assertFalse(any(runs_selected_source(step) for step in gate_steps))

    def test_selected_source_runs_only_after_a_successful_gate(self):
        for name, lines in self.jobs.items():
            if not any(runs_selected_source(step) for step in steps(lines)):
                continue
            with self.subTest(job=name):
                self.assertIn("gate", key(lines, "needs") or "")
                condition = key(lines, "if") or ""
                for function in STATUS_FUNCTIONS:
                    self.assertNotIn(function, condition)

    def test_jobs_that_run_selected_source_cannot_publish(self):
        for name, lines in self.jobs.items():
            granted = permissions(lines)
            if not granted & set(PUBLISH_PERMISSIONS):
                continue
            with self.subTest(job=name):
                for step in steps(lines):
                    self.assertFalse(runs_selected_source(step), step)

    def test_publish_requires_gate_and_reuses_the_build_artifact_name(self):
        publish = self.jobs.get("publish")
        self.assertIsNotNone(publish, "jobs.publish is missing")
        self.assertIn("gate", key(publish, "needs") or "")
        self.assertIn("needs.gate.result == 'success'", key(publish, "if") or "")
        text = "\n".join(publish)
        self.assertIn("needs.build.outputs.artifact", text)
        self.assertNotIn("github.run_attempt", text)

    def test_no_hard_coded_source_revision_default(self):
        for workflow in (DIAGNOSTICS, TEST_WORKFLOW):
            with self.subTest(workflow=workflow.name):
                match = re.search(r"default:\s*'?[0-9a-f]{40}\b", workflow.read_text())
                self.assertIsNone(match, match and match.group(0))


if __name__ == "__main__":
    unittest.main()
