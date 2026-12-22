"""Compare libtest process sizes on a trusted, precompiled Corgi shard. Never cache these runs."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import time


def main(archive, harness, expected):
    assert os.process_cpu_count() == 4
    with tarfile.open(archive, "r|zst") as shard:
        manifest = json.load(shard.extractfile(shard.next()))
        entry, = [h for h in manifest["harnesses"] if h["name"] == harness]
        cwd = Path(entry["cwd"]).resolve()
        env = {**dict(manifest["defaults"]), **os.environ, "CARGO_MANIFEST_DIR": str(cwd)}
        exe = Path(os.environ["RUNNER_TEMP"]) / "bench.exe"
        files = {entry["executable"]: exe}
        for name, relative in entry["helpers"].items():
            path = (cwd / relative).resolve()
            assert path.parent.parent == cwd and path.parent.name.startswith(".corgi-bin-")
            path.parent.mkdir(exist_ok=True)
            files[relative] = path
            env[f"CARGO_BIN_EXE_{name}"] = str(path)
        for member in shard:
            if member.name in files:
                binary = shard.extractfile(member).read()
                assert hashlib.sha256(binary).hexdigest() == manifest["files"][member.name]
                with files.pop(member.name).open("xb") as output:
                    output.write(binary)
                if not files:
                    break
        assert not files, files

    def invoke(args, timeout=300):
        return subprocess.run([exe, *args], cwd=cwd, env=env, timeout=timeout,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    def discover(*extra):
        result = invoke(["--list", "--format", "terse", *extra])
        result.check_returncode()
        return {line.rsplit(": ", 1)[0] for line in result.stdout.decode().splitlines()
                if line.endswith((": test", ": benchmark"))}

    cases = sorted(discover() - discover("--ignored"))
    assert len(cases) == int(expected), len(cases)
    measurements = {}
    # Put the isolated baseline between the two batched modes to avoid
    # attributing the first cold start only to isolated execution.
    for size in [16, 1, len(cases)]:
        whole = size == len(cases)
        batches = [cases[i:i + size] for i in range(0, len(cases), size)]

        def run(batch):
            args = ["--test-threads=4"] if whole else ["--exact", *batch]
            if not whole and size > 1:
                args.append("--test-threads=1")
            start = time.monotonic()
            try:
                result = invoke(args, 900 if whole else 300)
            except subprocess.TimeoutExpired:
                return {"timeout": batch}
            elapsed = time.monotonic() - start
            output = result.stdout.decode(errors="replace")
            summary = re.search(r"test result: ok\. (\d+) passed; 0 failed;", output)
            if result.returncode or not summary or int(summary[1]) != len(batch):
                return {"failed": batch, "output": output[-3000:]}
            return {"cases": batch, "seconds": elapsed}

        start = time.monotonic()
        with ThreadPoolExecutor(max_workers=1 if whole else 4) as pool:
            results = list(pool.map(run, batches))
        elapsed = time.monotonic() - start
        passed = sum(len(r.get("cases", [])) for r in results)
        print(f"{harness} size={size} processes={len(batches)} passed={passed}/{len(cases)} "
              f"wall={elapsed:.2f}s", flush=True)
        measurements[size] = dict(seconds=elapsed, passed=passed, results=results)
        Path("measurements.json").write_text(json.dumps(measurements))
    if any(m["passed"] != len(cases) for m in measurements.values()):
        raise SystemExit("Not all modes passed; inspect measurements.json")


if __name__ == "__main__":
    main(*sys.argv[1:])
