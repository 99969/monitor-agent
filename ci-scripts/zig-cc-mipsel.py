#!/usr/bin/env python3
"""Zig-based C compiler/linker wrapper for mipsel-unknown-linux-musl (MT7621).

Used by cargo as the `linker` for the mipsel target. Key tricks (verified):
  * Drop bare crt objects (crt1.o / crti.o / ...) — Zig provides its own.
  * Map -lgcc_s / -lgcc_eh / -lgcc to -lunwind. The upstream toolchain's
    libgcc is double-float and conflicts with -msoft-float; Zig ships a
    soft-float, PIC libunwind that provides the _Unwind_* symbols anyhow/backtrace need.
  * Force -msoft-float -mabi=32 (o32 ABI, no FPU on MT7621).

ZIG_EXE selects the zig binary (CI puts it on PATH, so default "zig" works).
"""
import os
import sys
import subprocess

ZIG = os.environ.get("ZIG_EXE", "zig")
TARGET = "mipsel-linux-musl"
CRT_FILES = {
    "crt1.o", "crti.o", "crtn.o", "crtbegin.o", "crtend.o",
    "Scrt1.o", "rcrt1.o", "Mcrt1.o",
}

args = sys.argv[1:]
filtered = []
skip = False
for a in args:
    if skip:
        skip = False
        continue
    if a == "-target":
        skip = True
        continue
    if a.startswith("--target=") or a.startswith("-target="):
        continue
    if a in CRT_FILES:
        continue
    if a in ("-lgcc_s", "-lgcc_eh", "-lgcc"):
        filtered.append("-lunwind")
        continue
    filtered.append(a)

cmd = [ZIG, "cc", "-target", TARGET, "-msoft-float", "-mabi=32"] + filtered
sys.exit(subprocess.call(cmd))
