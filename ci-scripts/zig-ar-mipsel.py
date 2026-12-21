#!/usr/bin/env python3
"""Zig-based `ar` wrapper for mipsel-unknown-linux-musl (MT7621).

Cargo invokes this as the `ar` for the mipsel target (e.g. `ar rcs lib.a objs`).
We just forward to `zig ar`.
"""
import os
import sys
import subprocess

ZIG = os.environ.get("ZIG_EXE", "zig")
sys.exit(subprocess.call([ZIG, "ar"] + sys.argv[1:]))
