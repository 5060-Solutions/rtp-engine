"""Check wire output and report executable and incremental library bytes."""

from pathlib import Path
import os
import platform
import struct
import subprocess

os.environ.update(GST_PLUGIN_SYSTEM_PATH_1_0="", GST_PLUGIN_PATH_1_0="", GST_REGISTRY_DISABLE="yes")


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def linked(binary):
    paths = set()
    for line in output("ldd", binary).splitlines():
        if "not found" in line:
            raise RuntimeError(line)
        for field in line.split():
            if field.startswith("/"):
                paths.add(Path(field).resolve())
    return paths


# glibc (including the loader) is the platform baseline for every binary.
libc = {Path(p).resolve() for p in output("dpkg-query", "-L", "libc6").splitlines()}
print(platform.machine(), output("rustc", "-V"), output("cc", "-dumpfullversion"))
for module in ("libpjproject", "gstreamer-rtp-1.0"):
    print(module, output("pkg-config", "--modversion", module))

payload = bytes(range(160))
expected = struct.pack("!BBHII", 0x80, 0, 42, 8000, 7) + payload
for name in ("rtp-engine", "pjmedia", "gstreamer", "rust-io", "c-io",
             "rust-host", "rust-host-static", "pjmedia-static"):
    exe = Path(f"{name}-probe").resolve()
    packet = subprocess.check_output([exe], input=payload)
    if packet != expected:
        raise RuntimeError(f"{name} emitted {len(packet)} bytes, header {packet[:12].hex()}")
print(f"All probes and both controls match all {len(expected)} reference bytes.")
for example in ("h264", "vp8", "secure-g722", "secure-opus"):
    subprocess.run([Path(f"{example}-probe").resolve()], check=True, stdout=subprocess.DEVNULL, timeout=10)
print(f"{'Probe':<22} {'Executable':>12} {'Shared':>12} {'Total':>12}  (bytes)")
sizes = {}
for exe in sorted(Path.cwd().glob("*-probe")):
    libs = linked(exe) - libc
    binary = exe.stat().st_size
    shared = sum(p.stat().st_size for p in libs)
    # GNU size excludes alignment padding and uninitialized BSS from this sum.
    code, data = map(int, output("size", exe).splitlines()[-1].split()[:2])
    sizes[exe.stem[:-6]] = (binary, shared, code + data)
    print(f"{exe.stem[:-6]:<22} {binary:12} {shared:12} {binary+shared:12}")
    if libs:
        print("   ", ", ".join(sorted(p.name for p in libs)))

print("Difference from matching I/O control (bytes)")
for probe, control in (("rtp-engine", "rust-io"), ("pjmedia", "c-io"),
                       ("rust-host", "c-io"), ("rust-host-static", "c-io"),
                       ("pjmedia-static", "c-io"), ("gstreamer", "c-io")):
    exe, shared, sections = sizes[probe]
    base, libs, baseline = sizes[control]
    print(f"{probe:<16} executable {exe-base:+8}, linked {shared-libs:+8}, "
          f"text + data {sections-baseline:+8} ({sections} vs {baseline})")
