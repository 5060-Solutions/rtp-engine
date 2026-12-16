"""Verify that a stable GitHub release identifies this exact Cargo package."""

import re
import sys
import tomllib
from pathlib import Path


def check_release(tag, manifest, lockfile):
    package = manifest["package"]
    version = package["version"]
    if package["name"] != "rtp-engine":
        raise ValueError("Expected the rtp-engine package")
    if tag != f"v{version}" or not re.fullmatch(r"v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", tag):
        raise ValueError(f"Expected a stable vX.Y.Z tag matching Cargo.toml ({version})")
    versions = [p["version"] for p in lockfile["package"]
                if p["name"] == package["name"] and "source" not in p]
    if versions != [version]:
        raise ValueError("The root package version in Cargo.lock is out of date")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("Usage: python3 scripts/check-release.py vX.Y.Z")
    with Path("Cargo.toml").open("rb") as manifest_file, Path("Cargo.lock").open("rb") as lock_file:
        check_release(sys.argv[1], tomllib.load(manifest_file), tomllib.load(lock_file))
