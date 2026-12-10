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

fallback = Path(__file__).resolve().parent / "update.py"
os.execv(sys.executable, [sys.executable, str(fallback), *sys.argv[1:]])
