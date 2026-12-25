"""Tests for image_labels.py: python3 -I deploy/release/test_image_labels.py"""

import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import image_labels  # noqa: E402


def put(layout: Path, obj: dict) -> str:
    data = json.dumps(obj).encode()
    digest = hashlib.sha256(data).hexdigest()
    (layout / "blobs" / "sha256").mkdir(parents=True, exist_ok=True)
    (layout / "blobs" / "sha256" / digest).write_bytes(data)
    return f"sha256:{digest}"


def layout_with(labels: dict, nested: bool) -> Path:
    layout = Path(tempfile.mkdtemp())
    config = put(layout, {"architecture": "arm64", "config": {"Labels": labels}})
    manifest = {"digest": put(layout, {"schemaVersion": 2, "config": {"digest": config}, "layers": []})}
    if nested:
        amd = put(layout, {"schemaVersion": 2, "config": {"digest": put(layout, {"config": {"Labels": {}}})}, "layers": []})
        inner = put(layout, {"manifests": [{"digest": amd, "platform": {"architecture": "amd64"}}, {**manifest, "platform": {"architecture": "arm64"}}]})
        manifest = {"digest": inner}
    (layout / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [manifest]}))
    return layout


class Labels(unittest.TestCase):
    def test_the_same_binaries_pass(self):
        for nested in (False, True):
            layout = layout_with({"dev.forkrail.builder-sha256": "aa", "dev.forkrail.runtime-sha256": "bb"}, nested)
            self.assertEqual(image_labels.main(["x", str(layout), "dev.forkrail.builder-sha256=aa", "dev.forkrail.runtime-sha256=bb"]), 0)

    def test_another_builder_or_none_fails(self):
        layout = layout_with({"dev.forkrail.builder-sha256": "old"}, nested=False)
        self.assertEqual(image_labels.main(["x", str(layout), "dev.forkrail.builder-sha256=new"]), 1)
        self.assertEqual(image_labels.main(["x", str(layout), "dev.forkrail.runtime-sha256=bb"]), 1)


if __name__ == "__main__":
    unittest.main()
