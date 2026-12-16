"""Rebuild the comparison table and chart from the checked-in batch timings."""
import json
import math
import statistics
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = json.loads((HERE / "results.json").read_text())
LABELS = {"rust": "rtp-engine, owned", "rust-reuse": "rtp-engine, borrowed",
          "pjmedia": "PJMEDIA", "pjmedia-owned": "PJMEDIA, fresh allocation"}


def summary():
    """Pool paired batches, retaining every sample, including outliers."""
    results = {}
    for run in DATA["runs"]:
        for row in run:
            for program, values in row["ns_per_op"].items():
                key = (row["mode"], row["size"], program)
                results.setdefault(key, []).extend(values)
    for key, samples in results.items():
        if len(samples) != 93 or min(samples) <= 0:
            raise ValueError(f"expected 93 positive batches for {key}")
        results[key] = (statistics.median(samples),
                        sorted(samples)[math.ceil(.95 * len(samples)) - 1])
    return results


def table(results):
    print("| Work | Implementation | Median ns | p95 ns | Million ops/s |")
    print("| --- | --- | ---: | ---: | ---: |")
    for (mode, size, program), (median, p95) in results.items():
        name = {"send": f"Build {size:,} B", "parse": f"Parse {size:,} B",
                "voice": "PCMU round trip"}[mode]
        label = LABELS[program]
        if mode == "send" and program == "rust-reuse":
            label = "rtp-engine, reused buffer"
        print(f"| {name} | {label} | {median:.2f} | {p95:.2f} | {1000 / median:.2f} |")


def chart(results):
    """One linear scale per workload, starting at zero."""
    rows = [("Build RTP", "send"), ("Parse RTP", "parse"), ("PCMU round trip", "voice")]
    svg = ['''<svg xmlns="http://www.w3.org/2000/svg" width="1120" height="324" viewBox="0 0 1120 324" role="img" aria-labelledby="title desc">
  <title id="title">RTP processing time per 160-byte audio packet</title>
  <desc id="desc">Median of 93 batches per test on Linux ARM64. Each pair of bars shares a scale starting at zero. Shorter is faster.</desc>
  <rect width="1120" height="324" rx="22" fill="#0E1422"/>
  <g font-family="system-ui, sans-serif" fill="#F4F5F2">
    <text x="46" y="53" font-size="28" font-weight="650">160-byte audio packets</text>
    <text x="1074" y="53" text-anchor="end" font-size="22" fill="#BDD1E6">Time per operation · lower is faster</text>
    <circle cx="54" cy="92" r="8" fill="#0EA5E9"/>
    <text x="74" y="99" font-size="21">rtp-engine 0.2.1 · reused buffer</text>
    <circle cx="459" cy="92" r="8" fill="#8BDCCF"/>
    <text x="479" y="99" font-size="21">PJMEDIA 2.18 · reused buffer</text>
    <path d="M46 127H1074" stroke="#36516a"/>''']
    for index, (name, mode) in enumerate(rows):
        x = 46 + index * 354
        svg.append(f'    <text x="{x}" y="172" font-size="25" font-weight="600">{name}</text>')
        values = [results[mode, 160, key][0] for key in ("rust-reuse", "pjmedia")]
        for r, (value, color) in enumerate(zip(values, ("#0EA5E9", "#8BDCCF"))):
            y = 205 + r * 48
            w = 188 * value / max(values)
            svg.append(f'    <rect x="{x}" y="{y}" width="{w:.3f}" height="19" rx="5" fill="{color}"/>')
            svg.append(f'    <text x="{x+203}" y="{y+17}" font-family="monospace" font-size="21" fill="{color}">{value:.2f} ns</text>')
    svg.append("  </g>\n</svg>\n")
    (HERE.parents[1] / "assets" / "performance.svg").write_text("\n".join(svg))


if __name__ == "__main__":
    metrics = summary()
    table(metrics)
    chart(metrics)
