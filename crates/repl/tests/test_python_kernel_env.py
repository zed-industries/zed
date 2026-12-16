import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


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
        substitution_env = {"MARKER": "inherited"}
        self.assertEqual(kernel_env(self.prefix, substitution_env), {
            "MARKER": "configured", "COPY": "inherited", "EMPTY": "",
        })
        self.assertEqual(kernel_env(self.prefix / "other", substitution_env), {})

    def test_removes_pythonexecutable_after_substitution(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {
                "PYTHONEXECUTABLE": "configured-python",
                "COPY": "${PYTHONEXECUTABLE}",
            },
        }), encoding="utf-8")
        self.assertEqual(kernel_env(self.prefix, {
            "PYTHONEXECUTABLE": "inherited-python",
        }), {"COPY": "inherited-python"})

    def test_preserves_original_pythonexecutable(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"COPY": "${PYTHONEXECUTABLE}"},
        }), encoding="utf-8")
        for substitution_env, expected in (
            ({"PYTHONEXECUTABLE": "original-python"}, "original-python"),
            ({"PYTHONEXECUTABLE": ""}, ""),
            ({}, "${PYTHONEXECUTABLE}"),
        ):
            with self.subTest(env=substitution_env):
                self.assertEqual(kernel_env(self.prefix, substitution_env), {
                    "COPY": expected,
                })

    def test_rejects_invalid_environment(self):
        for invalid_env in (
            {"INVALID\x00": "value"},
            {"INVALID": "value\x00"},
            {"PYTHONHOME=DIR": "value"},
            {"": "value"},
        ):
            with self.subTest(env=invalid_env):
                self.spec.write_text(json.dumps({
                    "language": "python",
                    "env": {"MARKER": "configured", **invalid_env},
                }), encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix, {}), {})

    def test_python_language_variants(self):
        for language in ("python", "python3", "Python3", "python2"):
            with self.subTest(language=language):
                self.spec.write_text(json.dumps({
                    "language": language,
                    "env": {"MARKER": "configured"},
                }), encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix, {}), {
                    "MARKER": "configured",
                })

    def test_probe_output_is_utf8(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"MARKER": "configured"},
        }), encoding="utf-8")
        env = os.environ.copy()
        env.pop("PYTHONEXECUTABLE", None)
        env.pop("__PYVENV_LAUNCHER__", None)
        env["PYTHONIOENCODING"] = "utf-16"
        result = subprocess.run(
            [
                sys.executable,
                "-c",
                "import runpy, sys; "
                "prefix, script = sys.argv[1:]; "
                "sys.prefix = prefix; "
                "sys.argv = [script]; "
                "runpy.run_path(script, run_name='__main__')",
                str(self.prefix),
                str(probe),
            ],
            input=b"{}",
            env=env,
            capture_output=True,
            check=True,
            timeout=15,
        )
        self.assertIn(
            b'\nZED_KERNEL_ENV:{"MARKER": "configured"}\n',
            result.stdout,
        )

    def test_optional_kernelspec(self):
        self.assertEqual(kernel_env(self.prefix, {}), {})
        for content in (
            "{",
            '{"language":"python"}',
            '{"language":"python","env":{"INVALID":123}}',
            '{"language":"r","env":{"MARKER":"other kernel"}}',
        ):
            with self.subTest(content=content):
                self.spec.write_text(content, encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix, {}), {})

    def test_kernelspec_directory(self):
        self.spec.mkdir()
        self.assertEqual(kernel_env(self.prefix, {}), {})

    @unittest.skipUnless(hasattr(os, "mkfifo"), "Requires POSIX named pipes")
    def test_kernelspec_named_pipe(self):
        os.mkfifo(self.spec)
        env = os.environ.copy()
        env.pop("PYTHONEXECUTABLE", None)
        env.pop("__PYVENV_LAUNCHER__", None)
        subprocess.run(
            [
                sys.executable,
                "-c",
                "import runpy, sys; "
                "from pathlib import Path; "
                "kernel_env = runpy.run_path(sys.argv[1])['kernel_env']; "
                "assert kernel_env(Path(sys.argv[2]), {}) == {}",
                str(probe),
                str(self.prefix),
            ],
            env=env,
            capture_output=True,
            check=True,
            timeout=15,
        )

    def test_probe_with_startup_hooks(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"COPY": "${MARKER}"},
        }), encoding="utf-8")
        startup_dir = self.prefix / "startup"
        startup_dir.mkdir()
        (startup_dir / "sitecustomize.py").write_text(
            "import io, os, sys\n"
            "os.environ['ZED_TEST_STARTUP_RAN'] = '1'\n"
            "if os.environ.get('ZED_TEST_REDIRECT') == '1':\n"
            "    sys.stdout = io.StringIO()\n"
            "if os.environ.get('ZED_TEST_MUTATE') == '1':\n"
            "    os.environ['MARKER'] = 'startup'\n",
            encoding="utf-8",
        )
        for redirect, mutate in (("1", "0"), ("0", "1"), ("1", "1")):
            with self.subTest(redirect=redirect, mutate=mutate):
                env = os.environ.copy()
                env.pop("PYTHONEXECUTABLE", None)
                env.pop("__PYVENV_LAUNCHER__", None)
                env.pop("ZED_TEST_STARTUP_RAN", None)
                env.pop("PYTHONOPTIMIZE", None)
                env["MARKER"] = "parent"
                env["ZED_TEST_REDIRECT"] = redirect
                env["ZED_TEST_MUTATE"] = mutate
                # Execute the controlled hook before the probe, independently
                # of any sitecustomize already installed in the test interpreter.
                result = subprocess.run(
                    [
                        sys.executable,
                        "-c",
                        "import os, runpy, sys; "
                        "runpy.run_path(sys.argv.pop(1)); "
                        "assert os.environ.get('ZED_TEST_STARTUP_RAN') == '1'; "
                        "assert (sys.stdout is not sys.__stdout__) == "
                        "(os.environ['ZED_TEST_REDIRECT'] == '1'); "
                        "assert os.environ['MARKER'] == "
                        "('startup' if os.environ['ZED_TEST_MUTATE'] == '1' else 'parent'); "
                        "prefix, script = sys.argv[1:]; "
                        "sys.prefix = prefix; "
                        "sys.argv = [script]; "
                        "runpy.run_path(script, run_name='__main__')",
                        str(startup_dir / "sitecustomize.py"),
                        str(self.prefix),
                        str(probe),
                    ],
                    input=json.dumps({"MARKER": "parent"}).encode("utf-8"),
                    env=env,
                    capture_output=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, repr(result.stderr))
                self.assertIn(
                    b'\nZED_KERNEL_ENV:{"COPY": "parent"}\n',
                    result.stdout,
                )
