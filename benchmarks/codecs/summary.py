"""Render the two Markdown tables and a chart from the 93-batch run."""
import argparse
import json
import math
from pathlib import Path
from statistics import median

from run import BUILDS, CASES

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
NAMES = {
    "pcmu": "G.711 μ-law", "pcma": "G.711 A-law", "g722": "G.722",
    "g729": "G.729", "g729-dtx": "G.729 with DTX", "opus": "Opus",
    "h264": "H.264", "vp8": "VP8", "opus-5": "Opus level 5", "opus-0": "Opus level 0",
}


def label(case):
    return NAMES[case.removesuffix("-srtp")] + (" + SRTP" if case.endswith("-srtp") else "")


def stats():
    rows = json.loads((HERE / "results.json").read_text())["results"]
    if rows.keys() != CASES.keys():
        raise ValueError("missing benchmark cases")
    times = {}
    for case, row in rows.items():
        builds = BUILDS[1:] if case in ("opus-0", "opus-5") else BUILDS
        if row["frames"] != CASES[case] or len(bytes.fromhex(row["sha256"])) != 32:
            raise ValueError(f"check fixture and batch size for {case}")
        if case.endswith("-srtp") and row["sha256"] != rows[case[:-5]]["sha256"]:
            raise ValueError(f"clear and protected round trips disagree for {case}")
        times[case] = {}
        for build in builds:
            ns = sorted(t / row["frames"] for t in row["elapsed_ns"][build])
            if len(ns) != 93 or min(ns) <= 0:
                raise ValueError(f"expected 93 batches for {case} {build}")
            alloc = row["rust_allocs_per_1024"][build] / 1024
            times[case][build] = median(ns), ns[math.ceil(.95 * len(ns)) - 1], alloc
    return times


def timing(ns):
    if ns >= 1000:
        return f"{ns/1000:.2f} µs"
    return f"{ns:.2f} ns"


def tables(times):
    compact = ["| Work | 0.2.1 | 0.2.2 with reuse | Rust allocations per frame¹ |",
               "| --- | ---: | ---: | ---: |"]
    full = ["| Work | 0.2.1 | 0.2.2 owned | 0.2.2 reuse | Allocations per frame |",
            "| --- | ---: | ---: | ---: | ---: |"]
    for key, builds in times.items():
        cells, allocations = [], []
        for build in BUILDS:
            if build in builds:
                mid, p95, calls = builds[build]
                cells.append(f"{timing(mid)} / {timing(p95)}")
                allocations.append(f"{calls:.3f}".rstrip("0").rstrip("."))
            else:
                cells.append("—")
                allocations.append("—")
        full.append(f"| {label(key)} | " + " | ".join(cells + [" / ".join(allocations)]) + " |")
        if "baseline" in builds and not key.endswith("-srtp"):
            compact.append(f"| {label(key)} | {timing(builds['baseline'][0])} | "
                           f"{timing(builds['reuse'][0])} | {allocations[0]} → {allocations[-1]} |")
    return "\n".join(compact), "\n".join(full)


def svg(times):
    keys = ("pcmu", "g722", "g729", "opus", "h264", "vp8")
    output = ['''<svg xmlns="http://www.w3.org/2000/svg" width="1120" height="550" viewBox="0 0 1120 550" role="img" aria-labelledby="title desc">
  <title id="title">Time per audio frame or encoded picture</title>
  <desc id="desc">Median time before and after packet buffer reuse. Each pair has an independent scale starting at zero. Values are also listed in the table below.</desc>
  <rect width="1120" height="550" rx="22" fill="#0E1422"/>
  <g font-family="system-ui,sans-serif" fill="#F4F5F2">
    <text x="44" y="55" font-size="30" font-weight="650">One frame at a time</text>
    <text x="1075" y="55" text-anchor="end" font-size="21" fill="#BDD1E6">Linux ARM64 · median of 93 batches</text>
    <circle cx="52" cy="98" r="8" fill="#0EA5E9"/>
    <text x="72" y="105" font-size="22">0.2.2 · reuse</text>
    <circle cx="280" cy="98" r="8" fill="#8BDCCF"/>
    <text x="300" y="105" font-size="22">0.2.1 · owned</text>
    <text x="1075" y="105" text-anchor="end" font-size="20" fill="#BDD1E6">Separate scale per pair · shorter is faster</text>
    <path d="M44 133H1076 M44 315H1076" stroke="#36516a"/>''']
    for i, key in enumerate(keys):
        x, y = 44 + i % 3 * 354, 178 + i // 3 * 180
        output.append(f'    <text x="{x}" y="{y}" font-size="24" font-weight="600">{label(key)}</text>')
        longest = max(times[key][b][0] for b in ("reuse", "baseline"))
        for index, (build, color) in enumerate((("reuse", "#0EA5E9"), ("baseline", "#8BDCCF"))):
            ns = times[key][build][0]
            top = y + 28 + index * 42
            output.append(f'    <rect x="{x}" y="{top}" width="{172*ns/longest:.3f}" height="18" rx="5" fill="{color}"/>')
            output.append(f'    <text x="{x+188}" y="{top+16}" font-family="monospace" font-size="20" fill="{color}">{timing(ns)}</text>')
    output.append('''    <text x="44" y="515" font-size="20" fill="#BDD1E6">Audio includes encoding and decoding. Video starts with a compressed picture.</text>
  </g>
</svg>
''')
    return "\n".join(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write", action="store_true", help="update the Markdown and SVG in place")
    args = parser.parse_args()
    times = stats()
    compact, full = tables(times)
    if not args.write:
        print(full)
        return
    for path, body in ((ROOT / "README.md", compact), (HERE / "README.md", full)):
        start, end = "<!-- codec-results -->", "<!-- /codec-results -->"
        before, tail = path.read_text().split(start)
        _, after = tail.split(end)
        path.write_text(f"{before}{start}\n{body}\n{end}{after}")
    (ROOT / "assets" / "codecs.svg").write_text(svg(times))


if __name__ == "__main__":
    main()
