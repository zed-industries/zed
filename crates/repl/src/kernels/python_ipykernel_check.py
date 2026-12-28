import sys
from pathlib import Path


# Match ipykernel_launcher before importing the kernel package.
if sys.path and (sys.path[0] == "" or Path(sys.path[0]) == Path.cwd()):
    del sys.path[0]

try:
    import ipykernel_launcher
    from ipykernel import kernelapp
except ModuleNotFoundError as error:
    if error.name in ("ipykernel", "ipykernel_launcher"):
        sys.exit(10)
    raise
