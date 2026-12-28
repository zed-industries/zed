import sys

# The inherited-PYTHONHOME probe uses -S rather than -I so Python can validate
# that home. Drop the -c working-directory entry before importing anything.
if sys.flags.no_site and sys.path[:1] == [""]:
    del sys.path[0]

import json
import os
from pathlib import Path


def kernel_env(prefix):
    kernel_file = prefix / "share" / "jupyter" / "kernels" / "python3" / "kernel.json"

    try:
        if not kernel_file.is_file():
            return {}
        spec = json.loads(kernel_file.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}

    if not isinstance(spec, dict):
        return {}
    # Jupyter supplies resource_dir and binds self when constructing the spec.
    if "resource_dir" in spec or "self" in spec:
        return {}
    # Match the field checks in KernelSpec without importing Jupyter in the probe.
    if any(
        not isinstance(spec.get(field, ""), str)
        for field in ("display_name", "name", "mimetype", "kernel_protocol_version")
    ):
        return {}
    interrupt_mode = spec.get("interrupt_mode", "signal")
    if not isinstance(interrupt_mode, str) or interrupt_mode.lower() not in (
        "signal",
        "message",
    ):
        return {}
    # Jupyter accepts a bare string as a one-element argv list.
    if not isinstance(spec.get("argv", []), (list, str)) or not isinstance(
        spec.get("metadata", {}), dict
    ):
        return {}
    language = spec.get("language", "")
    if not isinstance(language, str) or not language.lower().startswith("python"):
        return {}
    overrides = spec.get("env", {})
    if not isinstance(overrides, dict) or any(
        not isinstance(key, str)
        or not isinstance(value, str)
        or not key
        or "=" in key
        or "\x00" in key
        or "\x00" in value
        for key, value in overrides.items()
    ):
        return {}
    return {
        (key.upper() if os.name == "nt" else key): value
        for key, value in overrides.items()
    }


def probe_prefix():
    if sys.flags.no_site and sys.version_info < (3, 14):
        # Before 3.14, site sets the venv prefix. Locate it without running site hooks.
        executable_dir = Path(os.path.abspath(sys.executable)).parent
        venv_dir = executable_dir.parent
        if any((directory / "pyvenv.cfg").is_file() for directory in (executable_dir, venv_dir)):
            return venv_dir
    return Path(sys.prefix)


if __name__ == "__main__":
    overrides = kernel_env(probe_prefix())
    sys.__stdout__.buffer.write(
        ("\nZED_KERNEL_ENV:" + json.dumps(overrides) + "\n").encode("utf-8")
    )
    sys.__stdout__.buffer.flush()
