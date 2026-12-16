#!/usr/bin/python3
import sys
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
CARGO_TOML = REPO_ROOT / "Cargo.toml"
METAINFO = REPO_ROOT / "data" / "io.github.dionorgua.waykvmviewer.metainfo.xml"


def main() -> int:
    with CARGO_TOML.open("rb") as file:
        cargo_version = tomllib.load(file)["package"]["version"]

    root = ET.parse(METAINFO).getroot()
    releases = root.findall("releases/release")
    if not releases or "version" not in releases[0].attrib:
        print(f"error: no release version found in {METAINFO}", file=sys.stderr)
        return 1

    metainfo_version = releases[0].attrib["version"]
    if cargo_version != metainfo_version:
        print(
            "error: version mismatch: "
            f"Cargo.toml={cargo_version}, "
            f"metainfo latest release={metainfo_version}",
            file=sys.stderr,
        )
        return 1

    print(f"Versions match: {cargo_version}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
