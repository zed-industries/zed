import json
import os
import sys
from pathlib import Path
from string import Template


def kernel_env(prefix):
    from jupyter_client.kernelspec import KernelSpec
    from traitlets import TraitError

    kernel_dir = prefix / "share" / "jupyter" / "kernels" / "python3"
    try:
        spec = KernelSpec.from_resource_dir(str(kernel_dir))
        if spec.language.lower() != "python":
            return {}
        overrides = {
            (key.upper() if os.name == "nt" else key): Template(value).safe_substitute(os.environ)
            for key, value in spec.env.items()
        }
        if any("\x00" in key or "\x00" in value for key, value in overrides.items()):
            return {}
        overrides.pop("PYTHONEXECUTABLE", None)
        return overrides
    except (OSError, ValueError, TypeError, TraitError):
        return {}


if __name__ == "__main__":
    print("\nZED_KERNEL_ENV:" + json.dumps(kernel_env(Path(sys.prefix))))
