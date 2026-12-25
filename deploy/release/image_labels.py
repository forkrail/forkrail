"""Check an OCI image layout's labels: deploy/aws/bundle.sh, that a release's builder image holds
the builder and runtime the release compiled.

    python3 -I deploy/release/image_labels.py LAYOUT_DIR KEY=VALUE...

Follows index.json to the linux/arm64 image (an index inside it too) and reads its config's
Labels. Exits 1, naming each label that differs or is missing.
"""

import json
import sys
from pathlib import Path


def blob(layout: Path, digest: str) -> dict:
    algorithm, _, hexdigest = digest.partition(":")
    return json.loads((layout / "blobs" / algorithm / hexdigest).read_text())


def image_manifest(layout: Path, node: dict) -> dict:
    """The arm64 image manifest an index (or a manifest) leads to."""
    if "config" in node:
        return node
    manifests = node.get("manifests", [])
    arm = [m for m in manifests if m.get("platform", {}).get("architecture") in (None, "arm64")]
    if not arm:
        raise SystemExit("no arm64 image in the layout")
    return image_manifest(layout, blob(layout, arm[0]["digest"]))


def labels(layout: Path) -> dict:
    index = json.loads((layout / "index.json").read_text())
    manifest = image_manifest(layout, index)
    config = blob(layout, manifest["config"]["digest"])
    return config.get("config", {}).get("Labels") or {}


def main(argv: list) -> int:
    if len(argv) < 3:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    have = labels(Path(argv[1]))
    wrong = 0
    for pair in argv[2:]:
        key, _, want = pair.partition("=")
        if have.get(key) != want:
            print(f"{key}: the image has {have.get(key) or 'none'}, this release {want}", file=sys.stderr)
            wrong += 1
    return 1 if wrong else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
