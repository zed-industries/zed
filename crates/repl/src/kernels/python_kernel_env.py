import sys

# With `python -c`, the implicit empty entry searches the project directory.
# Do not let project modules shadow the probe's standard library imports.
if __name__ == "__main__" and sys.path and sys.path[0] == "":
    del sys.path[0]

import json
import os
from pathlib import Path


def kernel_env(prefix):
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
        overrides = spec.env
        if any(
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
    except (OSError, ValueError, TypeError, TraitError):
        return {}


if __name__ == "__main__":
    overrides = kernel_env(Path(sys.prefix))
    sys.__stdout__.buffer.write(
        ("\nZED_KERNEL_ENV:" + json.dumps(overrides) + "\n").encode("utf-8")
    )
    sys.__stdout__.buffer.flush()
