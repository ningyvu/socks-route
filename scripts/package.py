#!/usr/bin/env python3
"""Package one release target without shell/toolchain-specific archive commands."""
import argparse
import os
from pathlib import Path
import tarfile
import zipfile

parser = argparse.ArgumentParser()
parser.add_argument("target")
parser.add_argument("version")
args = parser.parse_args()
root = Path(__file__).resolve().parent.parent
dist = root / "dist"
dist.mkdir(exist_ok=True)
is_windows = "windows" in args.target
exe = "socks-route.exe" if is_windows else "socks-route"
prefix = f"socks-route-{args.version}-{args.target}"
files = [
    (root / "target" / args.target / "release" / exe, exe),
    (root / "README.md", "README.md"),
    (root / "config.example.toml", "config.example.toml"),
]
if is_windows:
    with zipfile.ZipFile(dist / (prefix + ".zip"), "w", zipfile.ZIP_DEFLATED) as archive:
        for source, name in files:
            archive.write(source, f"{prefix}/{name}")
else:
    os.chmod(files[0][0], 0o755)
    with tarfile.open(dist / (prefix + ".tar.gz"), "w:gz") as archive:
        for source, name in files:
            archive.add(source, arcname=f"{prefix}/{name}")
