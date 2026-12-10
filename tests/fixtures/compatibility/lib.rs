// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

pub struct Release {
    pub contract: &'static str,
    pub tag: &'static str,
    pub sha256: &'static str,
}

impl Release {
    pub fn directory(&self) -> PathBuf {
        // A single cache serves both the image's debug build and release-mode CI.
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .expect("fixture package under tests/fixtures")
            .join("target/compatibility/releases")
            .join(self.tag)
            .join(self.sha256)
    }
}

pub fn releases() -> impl Iterator<Item = Release> {
    include_str!("releases")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            let [contract, tag, sha256] = fields.as_slice() else {
                panic!("invalid compatibility fixture: {line}");
            };
            Release {
                contract,
                tag,
                sha256,
            }
        })
}
