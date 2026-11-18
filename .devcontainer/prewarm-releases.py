#!/usr/bin/env python3
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Cache verified, published rumpel binaries for cross-version integration tests."""

import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile


def prewarm(tag, digest):
    directory = Path("target/compatibility/releases") / tag
    directory.mkdir(parents=True, exist_ok=True)
    destination = directory / digest
    names = ["rumpel-linux-amd64", "rumpel-linux-arm64", "rumpel-darwin-arm64"]
    with (directory / ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if destination.exists():
            if all((destination / name).is_file() for name in names):
                return
            raise RuntimeError(f"Incomplete fixture {destination}. Remove it and retry.")
        with tempfile.TemporaryDirectory(dir=directory) as tmp:
            archive = Path(tmp) / "release.tar.gz"
            url = f"https://github.com/NVIDIA/rumpelpod/releases/download/{tag}/rumpel-{tag}.tar.gz"
            subprocess.run(["curl", "--fail", "--location", "--retry", "2",
                            "--output", archive, url], check=True)
            if hashlib.sha256(archive.read_bytes()).hexdigest() != digest:
                raise ValueError(f"SHA-256 mismatch for {tag} from {url}")
            staged = Path(tmp) / "bin"
            staged.mkdir()
            with tarfile.open(archive, "r:gz") as bundle:
                for name in names:
                    member = bundle.getmember(name)
                    if not member.isfile():
                        raise ValueError(f"Expected a regular executable for {tag}/{name}")
                    with bundle.extractfile(member) as source, (staged / name).open("xb") as out:
                        shutil.copyfileobj(source, out)
                    os.chmod(staged / name, 0o755)
            staged.rename(destination)


for line in Path(__file__).with_name("compatibility-releases").read_text().splitlines():
    fields = line.partition("#")[0].split()
    if fields:
        api, tag, digest = fields
        prewarm(tag, digest)
