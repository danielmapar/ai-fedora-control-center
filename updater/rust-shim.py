#!/usr/bin/env python3
"""Compatibility launcher for ~/Desktop/update.py -> compiled Rust ai-control-updater."""
from __future__ import annotations

import os
import sys
from pathlib import Path

RUST_CANDIDATES = (
    Path.home() / ".local" / "bin" / "ai-control-updater",
    Path(__file__).resolve().parent.parent / "target" / "release" / "ai-control-updater",
)
for cand in RUST_CANDIDATES:
    if cand.is_file() and os.access(cand, os.X_OK):
        os.execv(str(cand), [str(cand), *sys.argv[1:]])

sys.stderr.write(
    "[ERROR] Compiled Rust updater binary 'ai-control-updater' was not found.\n"
    "Searched:\n"
    + "".join(f"  - {c}\n" for c in RUST_CANDIDATES)
    + "Build and install it with:\n"
    "  cargo build --release -p ai-control-updater\n"
    "  install -m 0755 target/release/ai-control-updater ~/.local/bin/ai-control-updater\n"
)
sys.exit(1)
