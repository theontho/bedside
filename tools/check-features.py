#!/usr/bin/env python3
"""Check that every Cargo feature the installers, tools, workflows and
documents ask for (`--features a,b`, in whatever quoting) is one Cargo.toml
declares.

    python3 tools/check-features.py     # exit 1 and a list when one is unknown
"""
import glob
import os
import re
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FILES = ["install.sh", "install.ps1", "README.md", "INSTALL.md", "docs/FEATURES.md", "tools/*.sh", "packaging/*.sh", ".github/workflows/*.yml"]
# --features storage,net · "--features", "storage,net" · --features=tui
USE = re.compile(r"""--features\b["'`]?[ =,]*["'`]?([a-z][a-z0-9_,-]*)""")


def main():
    with open(os.path.join(ROOT, "Cargo.toml"), "rb") as f:
        known = set(tomllib.load(f)["features"])
    n = 0
    errors = []
    for pattern in FILES:
        for path in sorted(glob.glob(os.path.join(ROOT, pattern))):
            with open(path, encoding="utf-8") as f:
                for no, line in enumerate(f, 1):
                    for m in USE.finditer(line):
                        n += 1
                        for name in filter(None, m.group(1).split(",")):
                            if name not in known:
                                errors.append(f"{os.path.relpath(path, ROOT)}:{no}: no feature '{name}' in Cargo.toml")
    for e in errors:
        print(e)
    print(f"{n} uses of --features checked, {len(errors)} unknown", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
