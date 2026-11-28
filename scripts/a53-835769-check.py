#!/usr/bin/env python3
"""Cortex-A53 erratum 835769: a 64-bit multiply-accumulate directly after a
load or store can give a wrong result (the Pi Zero 2 W's A53 is r0p4).

usage: a53-835769-check.py OBJDUMP ELF...

Lists every load, store or prefetch immediately followed by madd, msub,
smaddl, smsubl, umaddl or umsubl with a 64-bit destination (the plain
multiplies mul/smull/umull have XZR as accumulator and are not affected)
and exits 1 if there is any. The build's fix-cortex-a53-835769 target
feature separates them; this catches precompiled code (core, alloc) it
does not reach.
"""
import re
import subprocess
import sys

MAC = re.compile(r"^(madd|msub|smaddl|smsubl|umaddl|umsubl)$")
MEM = re.compile(r"^(ld|st|prfm)")


def pairs(objdump, elf):
    out = subprocess.run([objdump, "-d", "--no-show-raw-insn", elf], capture_output=True, text=True, check=True).stdout
    prev, func = None, "?"
    for line in out.splitlines():
        m = re.match(r"^[0-9a-f]+ <(.*)>:$", line)
        if m:
            func, prev = m.group(1), None
            continue
        m = re.match(r"^\s*([0-9a-f]+):\s+(\S+)\s*(.*)$", line)
        if not m:
            prev = None
            continue
        addr, mn, ops = m.groups()
        if prev and MAC.match(mn) and ops.startswith("x") and MEM.match(prev[1]):
            yield f"{elf}: {func}: {prev[0]}: {prev[1]} {prev[2]}; {addr}: {mn} {ops}"
        prev = (addr, mn, ops)


def main():
    objdump, elves = sys.argv[1], sys.argv[2:]
    bad = [p for elf in elves for p in pairs(objdump, elf)]
    for p in bad:
        print(p)
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
