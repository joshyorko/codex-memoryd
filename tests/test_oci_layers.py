"""OCI diagnostics read owned candidate archives and detect content changes."""

import gzip
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "inspect_oci_layers.py"


def blob(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def write_candidate(path, content, *, prefix=None):
    layers = []
    for value in ([content] if prefix is None else [prefix, content]):
        inner = io.BytesIO()
        with gzip.GzipFile(fileobj=inner, mode="wb", mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as layer:
                member = tarfile.TarInfo("usr/bin/sample")
                member.size = len(value)
                layer.addfile(member, io.BytesIO(value))
        layers.append(inner.getvalue())
    config = json.dumps({"Env": ["SYNTHETIC=do-not-output"],
                         "rootfs": {"diff_ids": [blob(gzip.decompress(layer)) for layer in layers]}}).encode()
    manifest = json.dumps({"schemaVersion": 2, "config": {"digest": blob(config)},
                           "layers": [{"digest": blob(layer)} for layer in layers]}).encode()
    index = json.dumps({"schemaVersion": 2, "manifests": [{"digest": blob(manifest)}]}).encode()
    with tarfile.open(path, "w") as archive:
        for name, data in [("index.json", index)] + [
                ("blobs/sha256/" + blob(data)[7:], data) for data in [manifest, config, *layers]]:
            member = tarfile.TarInfo(name)
            member.size = len(data)
            archive.addfile(member, io.BytesIO(data))
    return blob(manifest)


class OciLayerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.addCleanup(self.temp.cleanup)

    def run_tool(self, *args):
        return subprocess.run([sys.executable, str(SCRIPT), *map(str, args)],
                              capture_output=True, text=True, check=False)

    def diagnostic_fixture(self):
        original = self.root / "original"
        original.mkdir()
        old_path = self.root / "old.tar"
        new_path = self.root / "new.tar"
        old_digest = write_candidate(old_path, b"old payload", prefix=b"same")
        new_digest = write_candidate(new_path, b"new payload", prefix=b"same")
        for archive, digest, metadata in (
            (old_path, old_digest, original / "build.json"),
            (new_path, new_digest, self.root / "actual-build.json"),
        ):
            data = json.loads(self.run_tool("summarize", "--archive", archive, "--manifest", digest).stdout)
            metadata.write_text(json.dumps({"containerimage.digest": digest,
                                            "containerimage.config.digest": data["config"],
                                            "provenance": {"secret": "do-not-output"}}))
            if archive == old_path:
                (original / "layers.json").write_text(json.dumps(data))
        (original / "source.json").write_text(json.dumps({
            "run": "46264621523", "attempt": "2", "slot": "first",
            "commit": "2a0d21a48224e2a36e9941564379c949da7935a0", "platform": "linux/amd64",
        }))
        return ("diagnose", "--archive", new_path, "--actual-build", self.root / "actual-build.json",
                "--expected", original, "--expected-manifest", old_digest, "--platform", "linux/amd64")

    def test_diagnostic_identifies_first_changed_layer_without_exporting_values(self):
        result = self.run_tool(*self.diagnostic_fixture())
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(result.stdout)
        self.assertEqual(data["first_diverging_layer"], 1)
        self.assertEqual(data["first_diverging_layer_file_counts"]["content_changed"], 1)
        self.assertEqual(data["expected"]["layers"][0], data["actual"]["layers"][0])
        self.assertNotEqual(data["expected"]["config"], data["actual"]["config"])
        self.assertNotIn("do-not-output", result.stdout)
        self.assertNotIn("usr/bin/sample", result.stdout)
        self.assertLess(len(result.stdout), 2000)

    def test_diagnostic_rejects_a_different_original_attempt(self):
        args = self.diagnostic_fixture()
        source = self.root / "original/source.json"
        data = json.loads(source.read_text())
        source.write_text(json.dumps({**data, "attempt": "1"}))
        result = self.run_tool(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_summary_checks_manifest_and_records_file_digest(self):
        archive = self.root / "candidate.tar"
        digest = write_candidate(archive, b"first")
        result = self.run_tool("summarize", "--archive", archive, "--manifest", digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        summary = json.loads(result.stdout)
        self.assertEqual(summary["layers"][0]["files"]["usr/bin/sample"]["sha256"],
                         hashlib.sha256(b"first").hexdigest())

    def test_summary_rejects_wrong_manifest(self):
        archive = self.root / "candidate.tar"
        write_candidate(archive, b"first")
        result = self.run_tool("summarize", "--archive", archive,
                               "--manifest", "sha256:" + "f" * 64)
        self.assertNotEqual(result.returncode, 0)

    def test_diff_identifies_changed_file(self):
        summaries = []
        for index, content in enumerate((b"first", b"second")):
            archive = self.root / f"candidate-{index}.tar"
            digest = write_candidate(archive, content)
            summary = self.root / f"summary-{index}.json"
            result = self.run_tool("summarize", "--archive", archive, "--manifest", digest)
            self.assertEqual(result.returncode, 0, result.stderr)
            summary.write_text(result.stdout)
            summaries.append(summary)
        result = self.run_tool("diff", *summaries)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("usr/bin/sample", result.stdout)


if __name__ == "__main__":
    unittest.main()
