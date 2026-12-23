"""Offline first-import benchmark for a release launcher-cli. Requires Python 3.9+."""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time
import zipfile


def content(index):
    return f"index={index}\n".encode()


def run(cli, count, rounds):
    times, extraction = [], []
    with tempfile.TemporaryDirectory(prefix="moss-pack-bench-") as tmp:
        folder = Path(tmp)
        pack = folder / "fixture.mrpack"
        manifest = {
            "formatVersion": 1, "game": "minecraft", "versionId": "1.0.0",
            "name": "Fixture", "files": [],
            "dependencies": {"minecraft": "1.20.1", "forge": "47.4.22"},
        }
        with zipfile.ZipFile(pack, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr("modrinth.index.json", json.dumps(manifest))
            for i in range(count):
                archive.writestr(f"overrides/config/fixture/{i}.toml", content(i))

        for attempt in range(rounds):
            root = folder / f"instance-{attempt}"
            start = time.perf_counter()
            process = subprocess.run(
                [cli, "pack", "install", pack, "--root", root, "--json"],
                capture_output=True, timeout=600,
            )
            elapsed = time.perf_counter() - start
            response = json.loads(process.stdout)
            if process.returncode or not response["ok"]:
                raise RuntimeError(response.get("error", "import failed"))
            stages = response["task"]["runtimeSteps"]
            if len(stages) != 7 or any(s["status"] != "completed" for s in stages):
                raise RuntimeError("incomplete installation steps")
            if response["result"]["overrideFiles"] != count:
                raise RuntimeError("wrong file count")
            for i in range(count):
                if (root / f"config/fixture/{i}.toml").read_bytes() != content(i):
                    raise RuntimeError(f"content mismatch at index {i}")
            times.append(elapsed)
            extraction.append(next(s["elapsedMs"] for s in stages if s["id"] == "pack-extract") / 1000)
            print(f"run {attempt + 1}: total {elapsed:.3f}s, extraction {extraction[-1]:.3f}s", flush=True)
    print(f"{count} files verified each run, medians: total {statistics.median(times):.3f}s, "
          f"extraction {statistics.median(extraction):.3f}s")


if __name__ == "__main__":
    default = Path(__file__).resolve().parents[2] / "target" / "release"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=Path, default=default / ("launcher-cli.exe" if os.name == "nt" else "launcher-cli"))
    parser.add_argument("--files", type=int, default=1200)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if not 1 <= args.files <= 49999 or not 1 <= args.rounds <= 10:
        parser.error("expected 1..49999 files and 1..10 rounds")
    run(args.cli.resolve(strict=True), args.files, args.rounds)
