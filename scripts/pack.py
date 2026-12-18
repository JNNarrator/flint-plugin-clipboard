#!/usr/bin/env python3
"""Pack a plugin directory into a .flintplugin archive.

A .flintplugin is a zip with plugin.toml at the root plus the entry binary.
The manifest names the entry without the platform executable suffix; on
Windows the host adds `.exe` before spawning, so the archive carries the file
under its real name (`flint-plugin-clipboard.exe`).
"""

import sys
import zipfile
from pathlib import Path


def main() -> int:
    if len(sys.argv) != 4:
        print(
            f"usage: {sys.argv[0]} <plugin-dir> <entry-file> <out.flintplugin>",
            file=sys.stderr,
        )
        return 2
    plugin_dir = Path(sys.argv[1])
    entry = sys.argv[2]
    out = Path(sys.argv[3])
    manifest = plugin_dir / "plugin.toml"
    binary = plugin_dir / entry
    if not manifest.is_file():
        print(f"missing {manifest}", file=sys.stderr)
        return 1
    if not binary.is_file():
        print(f"missing {binary}", file=sys.stderr)
        return 1
    out.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.write(manifest, arcname="plugin.toml")
        archive.write(binary, arcname=entry)
    print(f"packed {out} ({out.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
