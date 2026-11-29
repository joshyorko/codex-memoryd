"""The release remaps must survive different checkout and Cargo paths."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release-native-build-env.sh"


class NativeBuildEnvironmentTests(unittest.TestCase):
    def test_paths_with_spaces_are_preserved_as_two_cargo_flags(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "source checkout"
            cargo = Path(tmp) / "cargo home"
            root.mkdir()
            cargo.mkdir()
            env = {**os.environ, "CARGO_HOME": str(cargo), "RUSTFLAGS": "--cfg=unwanted"}
            result = subprocess.run(
                ["bash", "-c", 'source "$1" && printf "%s" "$CARGO_ENCODED_RUSTFLAGS"', "bash", str(SCRIPT)],
                cwd=root, env=env, capture_output=True, check=True,
            )
            self.assertEqual(result.stdout.decode().split("\x1f"), [
                f"--remap-path-prefix={root.resolve()}=/usr/src/codex-memoryd",
                f"--remap-path-prefix={cargo}=/usr/src/cargo",
            ])

    def test_classic_linker_is_only_selected_for_apple_arm64(self):
        with tempfile.TemporaryDirectory() as tmp:
            for target in ("aarch64-apple-darwin", "x86_64-apple-darwin",
                           "aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"):
                with self.subTest(target=target):
                    result = subprocess.run(
                        ["bash", "-c", 'source "$1" "$2" && printf "%s" "$CARGO_ENCODED_RUSTFLAGS"',
                         "bash", str(SCRIPT), target],
                        cwd=tmp, env={**os.environ, "CARGO_HOME": tmp},
                        capture_output=True, check=True,
                    )
                    linker_flags = [flag for flag in result.stdout.decode().split("\x1f")
                                    if flag.startswith("-Clink-arg=")]
                    expected = (["-Clink-arg=-Wl,-ld_classic"]
                                if target == "aarch64-apple-darwin" else [])
                    self.assertEqual(linker_flags, expected)

    def test_ambiguous_cargo_home_fails_before_build(self):
        with tempfile.TemporaryDirectory() as tmp:
            for cargo in ("relative/path", "/tmp/a=b", "/tmp/a\x1fb"):
                result = subprocess.run(
                    ["bash", "-c", 'source "$1"', "bash", str(SCRIPT)],
                    cwd=tmp, env={**os.environ, "CARGO_HOME": cargo}, capture_output=True,
                )
                with self.subTest(cargo=cargo):
                    self.assertNotEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
