import json
import os
import sys
from pathlib import Path
from string import Template


def kernel_env(prefix, pythonexecutable=None):
    kernel_dir = prefix / "share" / "jupyter" / "kernels" / "python3"

    try:
        if not (kernel_dir / "kernel.json").is_file():
            return {}
    except OSError:
        return {}

    substitution_env = os.environ.copy()
    if pythonexecutable is not None:
        substitution_env["PYTHONEXECUTABLE"] = pythonexecutable

    from jupyter_client.kernelspec import KernelSpec
    from traitlets import TraitError

    try:
        spec = KernelSpec.from_resource_dir(str(kernel_dir))
        if not spec.language.lower().startswith("python"):
            return {}
        overrides = {
            (key.upper() if os.name == "nt" else key): Template(value).safe_substitute(substitution_env)
            for key, value in spec.env.items()
        }
        if any(
            not key or "=" in key or "\x00" in key or "\x00" in value
            for key, value in overrides.items()
        ):
            return {}
        overrides.pop("PYTHONEXECUTABLE", None)
        return overrides
    except (OSError, ValueError, TypeError, TraitError):
        return {}


if __name__ == "__main__":
    pythonexecutable = sys.argv[1] if len(sys.argv) > 1 else None
    overrides = kernel_env(Path(sys.prefix), pythonexecutable)
    sys.stdout.buffer.write(
        ("\nZED_KERNEL_ENV:" + json.dumps(overrides) + "\n").encode("utf-8")
    )
