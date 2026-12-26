"""Build a standalone registry candidate from the engine's exact Opus Git pin."""
import argparse
import json
from pathlib import Path
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path, help="new directory outside the checkout")
    dest = parser.parse_args().destination.resolve()
    if dest.is_relative_to(ROOT):
        parser.error("choose a directory outside the engine")
    pin = tomllib.loads((ROOT / "Cargo.toml").read_text())["dependencies"]["kodecs-opus"]
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1",
         "--no-default-features", "--features", "opus"], cwd=ROOT
    ))
    source = f"git+{pin['git']}?rev={pin['rev']}#{pin['rev']}"
    codec, = [p for p in metadata["packages"]
              if p["name"] == "kodecs-opus" and p["source"] == source]
    if any(d["kind"] != "dev" for d in codec["dependencies"]) or codec["license"] != "BSD-3-Clause":
        raise SystemExit("Review changed dependencies or licensing before staging")
    checkout = Path(codec["manifest_path"]).parent
    dest.mkdir()
    # Export committed blobs, ignoring edits and build products in Cargo's cache.
    rev = pin["rev"]
    for name in subprocess.check_output(
        ["git", "ls-tree", "-r", "--name-only", rev, "--", "src", "README.md", "LICENSE"],
        cwd=checkout, text=True
    ).splitlines():
        path = dest / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(subprocess.check_output(["git", "show", f"{rev}:./{name}"], cwd=checkout))
    repo = pin["git"].removesuffix(".git")
    readme = dest / "README.md"
    readme.write_text(
        f"# rtp-engine-opus\n\n5060 Solutions' FEC fork of [kodecs-opus]({repo}/tree/{rev}/kodecs-opus). "
        "Use the library name `kodecs_opus` in Rust.\n\n" + readme.read_text()
    )
    (dest / "Cargo.toml").write_text(f"""[package]
name = "rtp-engine-opus"
version = "{codec['version']}"
edition = "{codec['edition']}"
rust-version = "{codec['rust_version']}"
license = "{codec['license']}"
description = "5060 Solutions fork of kodecs-opus with in-band FEC for RTP"
repository = "{repo}"
readme = "README.md"

[package.metadata.upstream]
revision = "{rev}"

[lib]
name = "kodecs_opus"

[features]
internals = []
""")
    for args in (["test", "--doc"], ["package"]):
        subprocess.run(["cargo", *args, "--offline"], cwd=dest, check=True)


if __name__ == "__main__":
    main()
