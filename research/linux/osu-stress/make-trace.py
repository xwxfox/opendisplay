#!/usr/bin/env python3
"""Generate a deterministic aim and alternating-key workload from osu!standard."""
import argparse
import bisect
import json
from pathlib import Path


def hit_objects(path):
    sections = {}
    section = None
    for line in path.read_text(encoding="utf-8-sig").splitlines():
        if line.startswith("[") and line.endswith("]"):
            section = sections.setdefault(line[1:-1], [])
        elif section is not None and line.strip() and not line.startswith("//"):
            section.append(line)
    general = dict(line.split(":", 1) for line in sections.get("General", []))
    if int(general.get("Mode", 0)) != 0:
        raise ValueError("expected an osu!standard map")
    objects = [tuple(map(int, line.split(",")[:4])) for line in sections["HitObjects"]]
    if not objects or any(t < 0 for _, _, t, _ in objects):
        raise ValueError("expected nonempty hit objects with nonnegative timestamps")
    return sorted(objects, key=lambda obj: obj[2])


def write_trace(objects, dest, step):
    points = {}
    edges = []
    release_at = {}
    next_key = 0
    for x, y, timestamp, kind in objects:
        if not kind & (1 | 2 | 8):
            continue
        points[timestamp] = (max(0, min(x, 512)), max(0, min(y, 384)))
        key = (29, 27)[next_key]
        next_key ^= 1
        if timestamp < release_at.get(key, 0):
            continue
        release_at[key] = timestamp + 18
        edges.extend(((timestamp, 1, key, 1), (timestamp + 18, 1, key, 0)))
    if not points:
        raise ValueError("no supported hit objects")
    times = list(points)
    events = sorted(edges + [
        (t, 0, 0, 0) for t in sorted(set(range(0, times[-1], step)) | points.keys())
    ])
    with dest.open("w", encoding="utf-8") as out:
        for t, kind, a, b in events:
            if kind == 0:
                right = min(bisect.bisect_left(times, t), len(times) - 1)
                left = max(0, right - 1)
                x, y = points[times[left]]
                if left != right:
                    nx, ny = points[times[right]]
                    f = (t - times[left]) / (times[right] - times[left])
                    x, y = x + (nx - x) * f, y + (ny - y) * f
                a, b = round(x), round(y)
            out.write(f"{t},{kind},{a},{b}\n")
    return {"events": len(events), "key_edges": len(edges), "duration_ms": events[-1][0]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("beatmap", type=Path)
    parser.add_argument("trace", type=Path)
    parser.add_argument("--aim-interval-ms", type=int, default=4, choices=range(1, 21),
                        metavar="1..20")
    args = parser.parse_args()
    print(json.dumps(write_trace(hit_objects(args.beatmap), args.trace, args.aim_interval_ms)))


if __name__ == "__main__":
    main()
