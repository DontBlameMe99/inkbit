#!/usr/bin/env python3
"""Fail when catalog.toml disagrees with inkbit/plugin.toml."""

import sys
import tomllib
from pathlib import Path

FIELDS = (
    "id",
    "name",
    "version",
    "plugin_api",
    "author",
    "license",
    "dependencies",
    "tags",
    "icon",
    "description",
    "deprecated",
)

MISSING = object()
DEFAULTS = {
    "deprecated": False,
    "dependencies": [],
    "license": "MIT",
    "tags": [],
}


def load(path):
    with path.open("rb") as handle:
        return tomllib.load(handle)


def main(root):
    catalog_path = root / "catalog.toml"
    manifest_path = root / "inkbit" / "plugin.toml"
    for path in (catalog_path, manifest_path):
        if not path.is_file():
            print(f"error: {path} is missing", file=sys.stderr)
            return 1

    entries = load(catalog_path).get("plugin", [])
    if len(entries) != 1:
        print(
            f"error: catalog.toml has {len(entries)} entries, expected 1",
            file=sys.stderr,
        )
        return 1
    entry = entries[0]
    manifest = load(manifest_path)

    errors = []
    for field in FIELDS:
        value = manifest.get(field, DEFAULTS.get(field, MISSING))
        if field not in entry:
            errors.append(f"catalog.toml entry: missing {field!r}")
        elif value is MISSING:
            errors.append(f"{manifest_path}: missing {field!r}")
        elif entry[field] != value:
            errors.append(
                f"catalog.toml entry {field!r} is {entry[field]!r} "
                f"but {manifest_path} has {value!r}"
            )

    if errors:
        for error in errors:
            print(f"error: {error}", file=sys.stderr)
        return 1

    print("Catalog matches inkbit/plugin.toml.")
    return 0


if __name__ == "__main__":
    sys.exit(main(Path(sys.argv[1] if len(sys.argv) > 1 else ".")))
