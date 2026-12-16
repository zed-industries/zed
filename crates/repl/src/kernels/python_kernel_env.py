import json
import os
import sys
from pathlib import Path
from string import Template


def kernel_env(prefix, substitution_env):
    kernel_dir = prefix / "share" / "jupyter" / "kernels" / "python3"

    try:
        if not (kernel_dir / "kernel.json").is_file():
            return {}
    except OSError:
        return {}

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
    substitution_env = json.load(sys.__stdin__.buffer)
    overrides = kernel_env(Path(sys.prefix), substitution_env)
    sys.__stdout__.buffer.write(
        ("\nZED_KERNEL_ENV:" + json.dumps(overrides) + "\n").encode("utf-8")
    )
    sys.__stdout__.buffer.flush()
