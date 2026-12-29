#!/usr/bin/env python3
"""Stage the pinned engine beside a development build; never runs during Cargo builds."""
import argparse
import hashlib
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import zipfile

VERSION = "1.76.0"
# From https://downloads.rclone.org/v1.76.0/SHA256SUMS, pinned in source.
RELEASES = {
    "x86_64": ("amd64", "b00f00b3266c3764413afe599d3ec316f6f43b3e0ea8a0bc1d186d2133e46df7"),
    "aarch64": ("arm64", "ee169016675e23a69d77240565133ff7dbc9b33d16fa8f7053d4af39f1eaeb78"),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive", type=Path, help="Verify and use an already downloaded archive")
    parser.add_argument("--destination", type=Path,
                        default=Path(__file__).resolve().parent.parent / "target/debug")
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() not in RELEASES:
        parser.error("This pre-alpha stages Linux x86_64 or aarch64 builds only.")
    architecture, expected = RELEASES[platform.machine()]
    root = f"rclone-v{VERSION}-linux-{architecture}"
    with tempfile.TemporaryDirectory(prefix="drive-engine-download-") as scratch:
        archive = args.archive
        if archive is None:
            archive = Path(scratch) / f"{root}.zip"
            subprocess.run(["curl", "-L", "--fail", "--show-error", "--proto", "=https",
                            "--tlsv1.2", f"https://downloads.rclone.org/v{VERSION}/{root}.zip",
                            "-o", str(archive)], check=True)
        with archive.open("rb") as source:
            actual = hashlib.file_digest(source, "sha256").hexdigest()
        if actual != expected:
            parser.error("The archive checksum does not match the pinned release. Nothing installed.")
        args.destination.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(archive) as release:
            # Read only the named entries; do not extract arbitrary archive paths.
            for name, member, mode in [("rclone", "rclone", 0o755),
                                       ("rclone.COPYING", "README.txt", 0o644)]:
                data = release.read(f"{root}/{member}")
                with tempfile.NamedTemporaryFile(dir=args.destination, delete=False) as staged:
                    staged.write(data)
                    staged.flush()
                    os.fchmod(staged.fileno(), mode)
                    staged_path = Path(staged.name)
                try:
                    staged_path.replace(args.destination / name)
                finally:
                    staged_path.unlink(missing_ok=True)
    print(f"Verified and staged rclone v{VERSION} in {args.destination}")


if __name__ == "__main__":
    main()
