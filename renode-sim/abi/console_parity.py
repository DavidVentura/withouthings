#!/usr/bin/env python3
"""Refuse a relinked console transcript that differs from stock's in anything but placement.

    python3 abi/console_parity.py --elf out/relink/relinked.elf --image out/flash-relinked.bin \
        STOCK_LOG RELINKED_LOG

The fault handler's stack dump prints the kernel's code and data addresses as
words, and those are exactly what the relink moves. Every word in the stock
transcript that falls inside a library function or a library static is rewritten
to where the relink put the same byte, using the pairing abi/lib_parity.py
proves, and the two transcripts must then be identical. A word that only looks
like an address and was rewritten by accident shows up as a difference, never as
a pass.
"""

import argparse
import bisect
import re
import subprocess
import sys

import lib_parity

WORD = re.compile(rb"\b[0-9a-f]{8}\b")
COLOUR = re.compile(rb"\x1b\[[0-9;]*m")


def data_objects(elf):
    """Start and size of every sized static the relinked ELF defines in RAM."""
    found = {}
    for line in subprocess.check_output([lib_parity.NM, "-S", "--defined-only", elf], text=True).splitlines():
        fields = line.split()
        if len(fields) == 4 and fields[2] in "bBdD":
            found[int(fields[0], 16)] = int(fields[1], 16)
    return found


def placements(parity, functions, objects):
    """(stock start, size, relinked start) for every library function and static."""
    moved = []
    for stock_start, name in parity.pairs.items():
        linked_start, size = functions[name]
        moved.append((stock_start, size, linked_start))
    for stock_word, linked_word in parity.words.items():
        if stock_word >> 24 == 0x20 and linked_word in objects:
            moved.append((stock_word, objects[linked_word], linked_word))
    moved.sort()
    for (start, size, _), (following, _, _) in zip(moved, moved[1:]):
        if start + size > following:
            sys.exit("%#x and %#x overlap in the image, so a word between them has no one place" % (start, following))
    return moved


def translator(moved):
    starts = [start for start, _, _ in moved]

    def translate(match):
        word = int(match.group(0), 16)
        at = bisect.bisect_right(starts, word & ~1) - 1
        if at < 0:
            return match.group(0)
        start, size, linked = moved[at]
        if not start <= word & ~1 < start + size:
            return match.group(0)
        return b"%08x" % (linked + word - start)

    return translate


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--elf", required=True)
    ap.add_argument("--image", required=True)
    ap.add_argument("--stock", default=lib_parity.os.path.join(lib_parity.SIM, "flash.bin"))
    ap.add_argument("stock_log")
    ap.add_argument("relinked_log")
    args = ap.parse_args()

    functions, aliases, names = lib_parity.read_symbols(args.elf)
    _, pairs = lib_parity.known_pairs(functions)
    with open(args.stock, "rb") as fh:
        stock = fh.read()
    with open(args.image, "rb") as fh:
        linked = fh.read()
    parity = lib_parity.Parity(stock, linked, functions, aliases, names, pairs)
    parity.run()
    translate = translator(placements(parity, functions, data_objects(args.elf)))

    with open(args.stock_log, "rb") as fh:
        expected = [WORD.sub(translate, COLOUR.sub(b"", line)) for line in fh.read().splitlines()]
    with open(args.relinked_log, "rb") as fh:
        got = [COLOUR.sub(b"", line) for line in fh.read().splitlines()]
    differing = [n for n in range(max(len(expected), len(got)))
                 if n >= len(expected) or n >= len(got) or expected[n] != got[n]]
    for n in differing[:20]:
        print("line %d\n  stock    %r\n  relinked %r" % (
            n + 1, expected[n] if n < len(expected) else b"", got[n] if n < len(got) else b""))
    print("console parity: %d lines, %d differ" % (len(expected), len(differing)))
    sys.exit(1 if differing else 0)


if __name__ == "__main__":
    main()
