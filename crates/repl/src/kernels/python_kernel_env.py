import sys
from pathlib import Path

# Match ipykernel_launcher so project modules cannot shadow probe dependencies.
if __name__ == "__main__" and sys.path and (
    sys.path[0] == "" or Path(sys.path[0]) == Path.cwd()
):
    del sys.path[0]

import json
import os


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
