#!/usr/bin/env python3
"""Apply the macOS patch layer to an upstream monitor-agent checkout.

Usage: python3 patch_source.py <upstream-dir>

This repo is a PATCH LAYER, not a source fork: upstream is Linux-only and has
no macOS collector. This script:
  1. copies collect_darwin.rs into src/
  2. gates main.rs so macOS builds use the macOS collector
  3. adds a macOS-scoped libc dependency to Cargo.toml (v1.3+ denies unused
     global deps, so libc must NOT be a global dependency)

The patch is idempotent and anchored on stable upstream markers (`mod collect;`
and `[dev-dependencies]`), so it survives if-addrs / tungstenite version bumps.
If upstream changes its public contract (Facts / Metrics / capacities / ...),
collect_darwin.rs must be updated by hand and CI will fail until it is.
"""
import os
import shutil
import sys

root = sys.argv[1]
here = os.path.dirname(os.path.abspath(__file__))


def write_if_changed(path, text):
    old = open(path, encoding="utf-8").read() if os.path.exists(path) else None
    if old != text:
        open(path, "w", encoding="utf-8").write(text)


# 1. macOS collector
shutil.copy(os.path.join(here, "..", "collect_darwin.rs"),
            os.path.join(root, "src", "collect_darwin.rs"))

# 2. main.rs gate
main = os.path.join(root, "src", "main.rs")
s = open(main, encoding="utf-8").read()
if "mod collect_darwin;" not in s:
    gate = ('#[cfg(not(target_os = "macos"))]\nmod collect;\n'
            '#[cfg(target_os = "macos")]\nmod collect_darwin;\n'
            '#[cfg(target_os = "macos")]\nuse collect_darwin as collect;\n')
    s = s.replace("mod collect;\n", gate, 1)
write_if_changed(main, s)

# 3. Cargo.toml macOS-scoped libc
ct = os.path.join(root, "Cargo.toml")
s = open(ct, encoding="utf-8").read()
if 'cfg(target_os = "macos")' not in s:
    block = ('# macOS collector (collect_darwin.rs) uses libc directly.\n'
             '[target.\'cfg(target_os = "macos")\'.dependencies]\n'
             'libc = "0.2"\n\n')
    s = s.replace("[dev-dependencies]", block + "[dev-dependencies]", 1)
write_if_changed(ct, s)

print("patch applied to", root)
