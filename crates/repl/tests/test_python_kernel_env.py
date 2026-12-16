import json
import os
import runpy
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


probe = Path(__file__).resolve().parents[1] / "src/kernels/python_kernel_env.py"
kernel_env = runpy.run_path(str(probe))["kernel_env"]


class PythonKernelEnvironmentTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.prefix = Path(temporary.name)
        self.spec = self.prefix / "share/jupyter/kernels/python3/kernel.json"
        self.spec.parent.mkdir(parents=True)

    def test_selected_environment_and_parent_substitutions(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"MARKER": "configured", "COPY": "${MARKER}", "EMPTY": ""},
        }), encoding="utf-8")
        with patch.dict(os.environ, MARKER="inherited"):
            self.assertEqual(kernel_env(self.prefix), {
                "MARKER": "configured", "COPY": "inherited", "EMPTY": "",
            })
            self.assertEqual(kernel_env(self.prefix / "other"), {})

    def test_removes_pythonexecutable_after_substitution(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {
                "PYTHONEXECUTABLE": "configured-python",
                "COPY": "${PYTHONEXECUTABLE}",
            },
        }), encoding="utf-8")

        with patch.dict(os.environ, PYTHONEXECUTABLE="inherited-python"):
            self.assertEqual(kernel_env(self.prefix), {
                "COPY": "inherited-python",
            })

    def test_rejects_nul_bytes(self):
        for invalid_env in (
            {"INVALID\x00": "value"},
            {"INVALID": "value\x00"},
        ):
            with self.subTest(env=invalid_env):
                self.spec.write_text(json.dumps({
                    "language": "python",
                    "env": {"MARKER": "configured", **invalid_env},
                }), encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix), {})

    def test_optional_kernelspec(self):
        self.assertEqual(kernel_env(self.prefix), {})
        for content in (
            "{",
            '{"language":"python"}',
            '{"language":"python","env":{"INVALID":123}}',
            '{"language":"r","env":{"MARKER":"other kernel"}}',
        ):
            with self.subTest(content=content):
                self.spec.write_text(content, encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix), {})
