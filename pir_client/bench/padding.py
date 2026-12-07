#!/usr/bin/env python3
"""What the number of PIR queries reveals about real packages, and what padding costs.

usage: padding.py [primary.xml.zst]

The argument is the package list of an RPM repository. By default it is the one that zypper has
cached for the main openSUSE repository. Nothing is sent anywhere: this only does arithmetic on
the package sizes, with the same rounding rules as `padded` in ../src/lib.rs.
"""

import glob
import math
import random
import re
import subprocess
import sys
from collections import Counter

BULKS = 20000  # how many random bulk downloads to sample for each bulk size


def padded(count, policy):
    if policy == "none":
        return count
    if policy == "pow2":
        return 1 << (count - 1).bit_length()
    if policy == "padme":
        if count < 2:
            return count
        length = count.bit_length() - 1
        kept = length.bit_length()
        policy = 1 << (length - kept)
    return -(-count // policy) * policy


def crowd(observed):
    """Describes how well a list of observed query counts hides who is who."""
    sizes = Counter(observed)
    crowds = sorted(sizes[count] for count in observed)
    return (
        len(sizes),
        100 * crowds.count(1) / len(observed),
        crowds[len(crowds) // 2],
        -sum(n / len(observed) * math.log2(n / len(observed)) for n in sizes.values()),
    )


paths = sys.argv[1:] or glob.glob("/var/cache/zypp/raw/openSUSE:repo-oss/repodata/*-primary.xml.zst")
xml = subprocess.run(["zstd", "-dc", paths[0]], capture_output=True, check=True).stdout
sizes = [int(size) for size in re.findall(rb'<size package="(\d+)"', xml)]
print(f"{len(sizes)} packages, {sum(sizes) / 2**30:.1f} GiB, median {sorted(sizes)[len(sizes) // 2]} bytes")

random.seed(1)
for block_size in [4096, 65536]:
    blocks = [-(-size // block_size) for size in sizes]
    print(f"\n== {block_size} byte blocks ==")

    print("\none package at a time")
    print(f"{'padding':>8} {'distinct':>9} {'alone %':>8} {'median crowd':>13} {'bits':>6} {'extra %':>8}")
    for policy in ["none", 16, "padme", "pow2"]:
        observed = [padded(count, policy) for count in blocks]
        distinct, alone, median, bits = crowd(observed)
        extra = 100 * (sum(observed) / sum(blocks) - 1)
        print(f"{policy:>8} {distinct:>9} {alone:>8.1f} {median:>13} {bits:>6.1f} {extra:>8.1f}")

    for bulk in [10, 50]:
        samples = [random.sample(blocks, bulk) for _ in range(BULKS)]
        real = sum(map(sum, samples))
        print(f"\n{bulk} random packages at once, {BULKS} samples (so at most {math.log2(BULKS):.1f} bits)")
        print(f"{'padding':>8} {'applied to':>11} {'distinct':>9} {'alone %':>8} {'median crowd':>13} {'bits':>6} {'extra %':>8}")
        for policy in ["none", 16, "padme", "pow2"]:
            each = [sum(padded(count, policy) for count in sample) for sample in samples]
            total = [padded(sum(sample), policy) for sample in samples]
            for name, observed in [("each file", each), ("the total", total)]:
                distinct, alone, median, bits = crowd(observed)
                extra = 100 * (sum(observed) / real - 1)
                print(f"{policy:>8} {name:>11} {distinct:>9} {alone:>8.1f} {median:>13} {bits:>6.1f} {extra:>8.1f}")
                if policy == "none":
                    break
