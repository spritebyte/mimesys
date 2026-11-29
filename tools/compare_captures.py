#!/usr/bin/env python3
"""Compare two mimesys captures (MIMESYS_CAPTURE=name writes name.hashes.txt).

usage: compare_captures.py A B     (A / B: the capture names, or their .hashes.txt files)

Prints the first frame whose picture differs, the first whose sound differs, and how many
frames differ in all. Frame numbers count from the capture's first frame; at 60 fps,
frame / 60 is the time into the video (seconds) to look at.
"""
import sys


def load(name):
    path = name if name.endswith('.hashes.txt') else name + '.hashes.txt'
    rows = []
    with open(path) as f:
        for line in f:
            p = line.split()
            if len(p) >= 3:
                rows.append((int(p[0]), p[1], p[2], p[3] if len(p) > 3 else '', p[4] if len(p) > 4 else ''))
    return path, rows


def main():
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    pa, a = load(sys.argv[1])
    pb, b = load(sys.argv[2])
    n = min(len(a), len(b))
    print(f'{pa}: {len(a)} frames, {pb}: {len(b)} frames; comparing {n}')
    first_v = first_a = None
    nv = na = 0
    for i in range(n):
        if a[i][1] != b[i][1]:
            nv += 1
            if first_v is None:
                first_v = i
        if a[i][2] != b[i][2]:
            na += 1
            if first_a is None:
                first_a = i
    def at(i):
        return f'frame {i} (~{i / 60:.2f} s; sizes {a[i][3]} / {b[i][3]}, samples {a[i][4]} / {b[i][4]})'
    print('picture: ' + ('identical' if first_v is None else f'first differs at {at(first_v)}; {nv} frames differ'))
    print('sound:   ' + ('identical' if first_a is None else f'first differs at {at(first_a)}; {na} frames differ'))
    sys.exit(0 if first_v is None and first_a is None else 1)


if __name__ == '__main__':
    main()
