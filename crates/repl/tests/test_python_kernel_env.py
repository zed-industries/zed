import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
import venv
from pathlib import Path
from unittest.mock import patch


probe = Path(__file__).resolve().parents[1] / "src/kernels/python_kernel_env.py"
availability_probe = probe.with_name("python_ipykernel_check.py")
kernel_env = runpy.run_path(str(probe))["kernel_env"]


class PythonKernelEnvironmentTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.prefix = Path(temporary.name)
        self.spec = self.prefix / "share/jupyter/kernels/python3/kernel.json"
        self.spec.parent.mkdir(parents=True)

    def test_selected_environment_returns_raw_values(self):
        overrides = {
            "MARKER": "configured",
            "COPY": "${MARKER}",
            "EMPTY": "",
            "PYTHONEXECUTABLE": "configured-python",
            "ORIGINAL": "${PYTHONEXECUTABLE}",
            "DOLLARS": "$$/$MISSING",
            "UNICODE": "héllo 世界",
        }
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": overrides,
        }), encoding="utf-8")
        self.assertEqual(kernel_env(self.prefix), overrides)
        self.assertEqual(kernel_env(self.prefix / "other"), {})

    def test_reads_kernelspec_without_jupyter_packages(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"MARKER": "configured"},
        }), encoding="utf-8")
        import_module = __import__

        def without_jupyter_packages(name, *args, **kwargs):
            if name.split(".", 1)[0] in {"jupyter_client", "traitlets"}:
                raise ModuleNotFoundError(name)
            return import_module(name, *args, **kwargs)

        with patch("builtins.__import__", side_effect=without_jupyter_packages):
            read_kernel_env = runpy.run_path(str(probe))["kernel_env"]
            self.assertEqual(read_kernel_env(self.prefix), {"MARKER": "configured"})

    def test_environment_key_case(self):
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"marker": "first", "MARKER": "second"},
        }), encoding="utf-8")
        expected = {"MARKER": "second"}
        if os.name != "nt":
            expected["marker"] = "first"
        self.assertEqual(kernel_env(self.prefix), expected)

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
                self.assertEqual(kernel_env(self.prefix), {})

    def test_python_language_variants(self):
        for language in ("python", "python3", "Python3", "python2"):
            with self.subTest(language=language):
                self.spec.write_text(json.dumps({
                    "language": language,
                    "env": {"MARKER": "configured"},
                }), encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix), {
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
            stdin=subprocess.DEVNULL,
            env=env,
            capture_output=True,
            check=True,
            timeout=15,
        )
        self.assertIn(
            b'\nZED_KERNEL_ENV:{"MARKER": "configured"}\n',
            result.stdout,
        )

    def test_isolated_probe_ignores_project_startup_settings(self):
        project = self.prefix / "project"
        project.mkdir()
        (project / "json.py").write_text("", encoding="utf-8")
        source = project / "src"
        source.mkdir()
        (source / "json.py").write_text("", encoding="utf-8")
        self.spec.write_text(json.dumps({
            "language": "python",
            "env": {"PYTHONHOME": "", "PYTHONPATH": "", "COPY": "${PYTHONPATH}"},
        }), encoding="utf-8")
        env = os.environ.copy()
        env.pop("PYTHONEXECUTABLE", None)
        env.pop("__PYVENV_LAUNCHER__", None)
        env.pop("PYTHONHOME", None)
        env.pop("PYTHONSAFEPATH", None)
        env.pop("PYTHONPATH", None)
        script = (
            f"import sys; sys.prefix = {str(self.prefix)!r}\n"
            + probe.read_text(encoding="utf-8")
            + f"\nassert os.path.samefile(os.getcwd(), {str(project)!r})\n"
        )
        for startup_settings in (
            {},
            {"PYTHONSAFEPATH": "1", "PYTHONPATH": "."},
            {"PYTHONPATH": "src"},
            {"PYTHONHOME": str(project / "missing-python")},
        ):
            with self.subTest(startup_settings=startup_settings):
                result = subprocess.run(
                    [sys.executable, "-I", "-c", script],
                    cwd=project,
                    env={**env, **startup_settings},
                    capture_output=True,
                    check=True,
                    timeout=15,
                )
                record = next(
                    line[len(b"ZED_KERNEL_ENV:"):]
                    for line in result.stdout.splitlines()
                    if line.startswith(b"ZED_KERNEL_ENV:")
                )
                self.assertEqual(json.loads(record), {
                    "PYTHONHOME": "",
                    "PYTHONPATH": "",
                    "COPY": "${PYTHONPATH}",
                })

    def test_optional_kernelspec(self):
        self.assertEqual(kernel_env(self.prefix), {})
        for content in (
            "{",
            "null",
            "[]",
            '{"language":"python"}',
            '{"language":null,"env":{"MARKER":"configured"}}',
            '{"language":"python","env":null}',
            '{"language":"python","env":[["MARKER","configured"]]}',
            '{"language":"python","env":{"INVALID":123}}',
            '{"language":"python","argv":null,"env":{"PYTHONPATH":""}}',
            '{"language":"python","metadata":null,"env":{"PYTHONPATH":""}}',
            '{"language":"r","env":{"MARKER":"other kernel"}}',
        ):
            with self.subTest(content=content):
                self.spec.write_text(content, encoding="utf-8")
                self.assertEqual(kernel_env(self.prefix), {})

    def test_availability_ignores_the_launchers_leading_cwd_entry(self):
        project = self.prefix / "project"
        project.mkdir()
        (project / "logging.py").touch()
        package_path = self.prefix / "packages"
        kernel = package_path / "ipykernel"
        kernel.mkdir(parents=True)
        (package_path / "ipykernel_launcher.py").touch()
        (kernel / "__init__.py").touch()
        (kernel / "kernelapp.py").write_text("import logging\nlogging.getLogger()", encoding="utf-8")
        env = {key: value for key, value in os.environ.items() if not key.startswith("PYTHON")}
        env.pop("__PYVENV_LAUNCHER__", None)
        env["PYTHONPATH"] = str(package_path)
        script = availability_probe.read_text(encoding="utf-8")
        for first_entry in ("", str(project)):
            with self.subTest(first_entry=first_entry):
                setup = f"import sys; sys.path[0] = {first_entry!r}\n"
                result = subprocess.run(
                    [sys.executable, "-S", "-c", setup + script],
                    cwd=project,
                    env=env,
                    capture_output=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Uses the Linux Python prefix layout")
    def test_inherited_pythonhome_probe_keeps_startup_isolated(self):
        stdlib = Path(os.__file__).resolve().parent
        prefix_lib = self.prefix / sys.platlibdir
        prefix_lib.mkdir()
        (prefix_lib / stdlib.name).symlink_to(stdlib, target_is_directory=True)
        project = self.prefix / "project"
        project.mkdir()
        (project / "json.py").write_text("raise AssertionError('project json imported')", encoding="utf-8")
        env = {key: value for key, value in os.environ.items() if not key.startswith("PYTHON")}
        env.pop("__PYVENV_LAUNCHER__", None)
        env["PYTHONHOME"] = str(self.prefix)
        virtualenv = self.prefix / "venv"
        venv.EnvBuilder().create(virtualenv)
        for interpreter in (sys._base_executable, virtualenv / "bin/python"):
            with self.subTest(interpreter=interpreter):
                launch = subprocess.run(
                    [interpreter, "-c", "import sys; print(sys.prefix)"],
                    cwd=project, env=env, capture_output=True, check=True, timeout=15,
                )
                prefix = Path(os.fsdecode(launch.stdout.strip())).resolve()
                self.assertIn(prefix, (self.prefix.resolve(), virtualenv.resolve()))
                spec = prefix / "share/jupyter/kernels/python3/kernel.json"
                spec.parent.mkdir(parents=True, exist_ok=True)
                # The probe has to follow the actual launch prefix on both sides of Python 3.14.
                overrides = {"CASE_MARKER": prefix.name}
                spec.write_text(json.dumps({"language": "python", "env": overrides}), encoding="utf-8")
                result = subprocess.run(
                    [interpreter, "-s", "-S", "-c", probe.read_text(encoding="utf-8")],
                    cwd=project, env=env, capture_output=True, check=True, timeout=15,
                )
                record = next(line for line in result.stdout.splitlines() if line.startswith(b"ZED_KERNEL_ENV:"))
                self.assertEqual(json.loads(record.removeprefix(b"ZED_KERNEL_ENV:")), overrides)

    def test_kernelspec_directory(self):
        self.spec.mkdir()
        self.assertEqual(kernel_env(self.prefix), {})

    def test_kernelspec_validation_matches_jupyter(self):
        try:
            from jupyter_client.kernelspec import KernelSpec
            from traitlets import TraitError
        except ModuleNotFoundError as error:
            if error.name != "jupyter_client":
                raise
            self.skipTest("Requires jupyter_client for the reader comparison")

        overrides = {"PYTHONPATH": "", "COPY": "${PYTHONPATH}"}
        cases = [
            ({}, True),
            ({"argv": ["python", "-m", "ipykernel_launcher"]}, True),
            ({"argv": "python"}, True),
            ({"argv": None}, False),
            ({"argv": 1}, False),
            ({"metadata": {"debugger": True}}, True),
            ({"metadata": None}, False),
            ({"metadata": []}, False),
            ({"interrupt_mode": "SiGnAl"}, True),
            ({"interrupt_mode": "MESSAGE"}, True),
            ({"interrupt_mode": "invalid"}, False),
            ({"interrupt_mode": None}, False),
            ({"interrupt_mode": 1}, False),
            ({"resource_dir": str(self.spec.parent)}, False),
            ({"resource_dir": None}, False),
            ({"self": None}, False),
        ]
        for field, valid_value in (
            ("display_name", "Python 3"),
            ("name", "python3"),
            ("mimetype", "text/x-python"),
            ("kernel_protocol_version", "5.6"),
        ):
            cases.extend((
                ({field: valid_value}, True),
                ({field: None}, False),
                ({field: 1}, False),
            ))

        has_protocol_version = "kernel_protocol_version" in KernelSpec.class_traits()
        for fields, accepted in cases:
            with self.subTest(fields=fields):
                spec = {"language": "python", "env": overrides, **fields}
                self.spec.write_text(json.dumps(spec), encoding="utf-8")
                expected = overrides if accepted else {}
                self.assertEqual(kernel_env(self.prefix), expected)
                # Older Jupyter versions do not validate this field.
                if "kernel_protocol_version" in fields and not has_protocol_version:
                    continue
                try:
                    jupyter_env = KernelSpec.from_resource_dir(str(self.spec.parent)).env
                except (TraitError, TypeError):
                    jupyter_env = {}
                self.assertEqual(jupyter_env, expected)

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
                "assert kernel_env(Path(sys.argv[2])) == {}",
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
            "env": {"COPY": "${MARKER}", "LITERAL": "bar"},
        }), encoding="utf-8")
        startup_dir = self.prefix / "startup"
        startup_dir.mkdir()
        (startup_dir / "sitecustomize.py").write_text(
            "import io, os, sys\n"
            "os.environ['ZED_TEST_STARTUP_RAN'] = '1'\n"
            "if os.environ.get('ZED_TEST_REDIRECT') == '1':\n"
            "    sys.stdout = io.StringIO()\n"
            "if os.environ.get('ZED_TEST_MUTATE') == '1':\n"
            "    os.environ['MARKER'] = 'startup'\n"
            "if os.environ.get('ZED_TEST_CONSUME') == '1':\n"
            "    os.environ['ZED_TEST_STDIN_READ'] = sys.stdin.readline()\n",
            encoding="utf-8",
        )
        for redirect, mutate, consume in (
            ("1", "0", "0"),
            ("0", "1", "0"),
            ("0", "0", "1"),
            ("1", "1", "1"),
        ):
            with self.subTest(redirect=redirect, mutate=mutate, consume=consume):
                env = os.environ.copy()
                env.pop("PYTHONEXECUTABLE", None)
                env.pop("__PYVENV_LAUNCHER__", None)
                env.pop("ZED_TEST_STARTUP_RAN", None)
                env.pop("ZED_TEST_STDIN_READ", None)
                env.pop("PYTHONOPTIMIZE", None)
                env["MARKER"] = "parent"
                env["ZED_TEST_REDIRECT"] = redirect
                env["ZED_TEST_MUTATE"] = mutate
                env["ZED_TEST_CONSUME"] = consume
                env["PYTHONPATH"] = str(startup_dir)
                result = subprocess.run(
                    [
                        sys.executable,
                        "-c",
                        "import os, runpy, sys; "
                        "assert os.environ.get('ZED_TEST_STARTUP_RAN') == '1'; "
                        "assert (sys.stdout is not sys.__stdout__) == "
                        "(os.environ['ZED_TEST_REDIRECT'] == '1'); "
                        "assert os.environ['MARKER'] == "
                        "('startup' if os.environ['ZED_TEST_MUTATE'] == '1' else 'parent'); "
                        "assert os.environ.get('ZED_TEST_STDIN_READ') == "
                        "('' if os.environ['ZED_TEST_CONSUME'] == '1' else None); "
                        "prefix, script = sys.argv[1:]; "
                        "sys.prefix = prefix; "
                        "sys.argv = [script]; "
                        "runpy.run_path(script, run_name='__main__')",
                        str(self.prefix),
                        str(probe),
                    ],
                    stdin=subprocess.DEVNULL,
                    env=env,
                    capture_output=True,
                    timeout=15,
                )
                self.assertEqual(result.returncode, 0, repr(result.stderr))
                self.assertIn(
                    b'\nZED_KERNEL_ENV:{"COPY": "${MARKER}", "LITERAL": "bar"}\n',
                    result.stdout,
                )
