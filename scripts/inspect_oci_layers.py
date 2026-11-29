#!/usr/bin/env python3
"""Summarize non-release OCI images without extracting or publishing them."""

import argparse
import hashlib
import io
import json
from pathlib import Path
import re
import sys
import tarfile


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def read_member(archive, name, limit):
    member = archive.getmember(name)
    if not member.isfile() or member.size > limit:
        raise ValueError(f"invalid OCI member: {name}")
    return archive.extractfile(member).read()


def read_blob(archive, blob_digest, limit):
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", blob_digest):
        raise ValueError("invalid OCI digest")
    data = read_member(archive, "blobs/sha256/" + blob_digest[7:], limit)
    if digest(data) != blob_digest:
        raise ValueError("OCI blob digest mismatch")
    return data


def read_layout(archive, manifest_digest):
    index = json.loads(read_member(archive, "index.json", 1024 * 1024))
    manifests = index.get("manifests", [])
    if len(manifests) != 1 or manifests[0].get("digest") != manifest_digest:
        raise ValueError("OCI index does not identify the expected manifest")
    manifest = json.loads(read_blob(archive, manifest_digest, 1024 * 1024))
    config_digest = manifest["config"]["digest"]
    config = json.loads(read_blob(archive, config_digest, 1024 * 1024))
    return config_digest, config["rootfs"]["diff_ids"], manifest["layers"]


def layer_files(archive, layer_digest):
    compressed = read_blob(archive, layer_digest, 512 * 1024 * 1024)
    files = {}
    with tarfile.open(fileobj=io.BytesIO(compressed), mode="r:*") as layer:
        for entry in layer:
            if entry.name in files:
                raise ValueError("duplicate OCI layer entry")
            record = {"type": entry.type.decode("latin-1"), "size": entry.size,
                      "mode": entry.mode, "uid": entry.uid, "gid": entry.gid,
                      "mtime": entry.mtime, "link": entry.linkname,
                      "pax": entry.pax_headers}
            if entry.isfile():
                hasher = hashlib.sha256()
                with layer.extractfile(entry) as file:
                    for chunk in iter(lambda: file.read(1024 * 1024), b""):
                        hasher.update(chunk)
                record["sha256"] = hasher.hexdigest()
            files[entry.name] = record
    return files


def summarize(args):
    with tarfile.open(args.archive, "r:") as archive:
        config, diff_ids, descriptors = read_layout(archive, args.manifest)
        layers = [{"digest": item["digest"], "files": layer_files(archive, item["digest"])}
                  for item in descriptors]
    print(json.dumps({"manifest": args.manifest, "config": config,
                      "diff_ids": diff_ids, "layers": layers}, sort_keys=True))


def diagnostic_json(path):
    with path.open("rb") as file:
        data = file.read(8 * 1024 * 1024 + 1)
    if len(data) > 8 * 1024 * 1024:
        raise ValueError("OCI diagnostic input exceeds its size limit")
    return json.loads(data)


def layer_digests(layers, diff_ids):
    if len(layers) != len(diff_ids) or len(layers) > 32:
        raise ValueError("OCI diagnostic layer count is invalid")
    return [{"digest": checked_digest(layer["digest"]), "diff_id": checked_digest(diff_id)}
            for layer, diff_id in zip(layers, diff_ids)]


def checked_digest(value):
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", value):
        raise ValueError("invalid OCI diagnostic digest")
    return value


def changed_file_counts(expected, actual):
    shared = expected.keys() & actual.keys()
    return {"added": len(actual.keys() - expected.keys()),
            "removed": len(expected.keys() - actual.keys()),
            "content_changed": sum(expected[name].get("sha256") != actual[name].get("sha256")
                                   for name in shared),
            "metadata_changed": sum(
                any(expected[name].get(key) != actual[name].get(key)
                    for key in ("type", "size", "mode", "uid", "gid", "mtime", "link", "pax"))
                for name in shared)}


def diagnose(args):
    source = diagnostic_json(args.expected / "source.json")
    if any(source.get(key) != value for key, value in {
        "run": "46264621523", "attempt": "2", "slot": "first",
        "commit": "2a0d21a48224e2a36e9941564379c949da7935a0",
        "platform": args.platform,
    }.items()):
        raise ValueError("original OCI diagnostic receipt identity mismatch")
    original = diagnostic_json(args.expected / "layers.json")
    original_build = diagnostic_json(args.expected / "build.json")
    expected_manifest = checked_digest(args.expected_manifest)
    expected_config = checked_digest(original["config"])
    if (original["manifest"] != expected_manifest
            or original_build["containerimage.digest"] != expected_manifest
            or original_build["containerimage.config.digest"] != expected_config):
        raise ValueError("original OCI manifest or config receipt mismatch")

    build = diagnostic_json(args.actual_build)
    actual_manifest = checked_digest(build["containerimage.digest"])
    expected_layers = layer_digests(original["layers"], original["diff_ids"])
    with tarfile.open(args.archive, "r:") as archive:
        actual_config, diff_ids, descriptors = read_layout(archive, actual_manifest)
        if checked_digest(actual_config) != build["containerimage.config.digest"]:
            raise ValueError("rebuilt OCI config differs from the build receipt")
        actual_layers = layer_digests(descriptors, diff_ids)
        first = next((i for i in range(max(len(expected_layers), len(actual_layers)))
                      if expected_layers[i:i+1] != actual_layers[i:i+1]), None)
        changes = None
        if first is not None:
            previous = original["layers"][first]["files"] if first < len(expected_layers) else {}
            current = (layer_files(archive, actual_layers[first]["digest"])
                       if first < len(actual_layers) else {})
            changes = changed_file_counts(previous, current)
    # Report only validated digests and counts. Build metadata and image
    # configs can contain environment values, and layer paths are arbitrary.
    print(json.dumps({
        "platform": args.platform,
        "expected": {"manifest": expected_manifest, "config": expected_config,
                     "layers": expected_layers},
        "actual": {"manifest": actual_manifest, "config": actual_config,
                   "layers": actual_layers},
        "first_diverging_layer": first,
        "first_diverging_layer_file_counts": changes,
    }, indent=2, sort_keys=True))


def compare(args):
    first = json.loads(args.first.read_text())
    second = json.loads(args.second.read_text())
    if first["manifest"] == second["manifest"]:
        print("OCI candidate manifests match")
        return 0
    print("OCI candidate manifests differ")
    for index in range(max(len(first["layers"]), len(second["layers"]))):
        a = first["layers"][index] if index < len(first["layers"]) else {"files": {}}
        b = second["layers"][index] if index < len(second["layers"]) else {"files": {}}
        if a.get("digest") == b.get("digest"):
            continue
        changed = [name for name in sorted(set(a["files"]) | set(b["files"]))
                   if a["files"].get(name) != b["files"].get(name)]
        print(f"layer {index}: {len(changed)} changed entries")
        for name in changed[:100]:
            print(f"  {name}")
    return 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    scan = commands.add_parser("summarize")
    scan.add_argument("--archive", type=Path, required=True)
    scan.add_argument("--manifest", required=True)
    diag = commands.add_parser("diagnose")
    diag.add_argument("--archive", type=Path, required=True)
    diag.add_argument("--actual-build", type=Path, required=True)
    diag.add_argument("--expected", type=Path, required=True)
    diag.add_argument("--expected-manifest", required=True)
    diag.add_argument("--platform", choices=["linux/amd64", "linux/arm64"], required=True)
    diff = commands.add_parser("diff")
    diff.add_argument("first", type=Path)
    diff.add_argument("second", type=Path)
    args = parser.parse_args()
    try:
        if args.command == "summarize":
            summarize(args)
            return 0
        if args.command == "diagnose":
            diagnose(args)
            return 0
        return compare(args)
    except (KeyError, OSError, ValueError, TypeError, tarfile.TarError) as error:
        print(f"OCI candidate evidence: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
