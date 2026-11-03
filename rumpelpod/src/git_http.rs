// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;

use anyhow::{Context, Result};

/// Repository names are data, including names that resemble protocol paths.
/// Build their URL segments before appending the fixed endpoint boundary.
pub(crate) fn repository_url(
    base_url: &str,
    submodule: Option<&str>,
    delivery_store: Option<&str>,
) -> Result<String> {
    let mut url = url::Url::parse(base_url)?;
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(anyhow::anyhow!(
            "Git gateway address must be a server origin."
        ));
    }
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Git gateway URL has no path segments."))?;
        path.clear();
        if let Some(store) = delivery_store {
            path.push("delivery");
            path.push(store);
        }
        if let Some(submodule) = submodule {
            path.push("submodules");
            path.extend(submodule.split('/'));
        }
        path.push("rumpelpod.git");
    }
    Ok(url.into())
}

pub(crate) enum RepositoryTarget<'a> {
    Root,
    Submodule(Cow<'a, str>),
}

#[derive(Clone, Copy)]
pub(crate) enum RepositoryOperation<'a> {
    Git(&'a str),
    LfsBatch,
    LfsObject(&'a str),
}

pub(crate) struct RepositoryEndpoint<'a> {
    pub repository: RepositoryTarget<'a>,
    pub operation: RepositoryOperation<'a>,
    pub delivery: bool,
    pub store: Option<&'a str>,
    pub base_path: &'a str,
}

impl<'a> RepositoryEndpoint<'a> {
    pub fn parse(path: &'a str) -> Result<Self> {
        // The final boundary is unambiguous even when a submodule contains
        // delivery, rumpelpod.git, or operation names in its own path.
        let (address, service) = path
            .rsplit_once("/rumpelpod.git")
            .context("Missing Git repository endpoint.")?;
        let base_path = &path[..path.len() - service.len()];
        let (store, address) = if let Some(delivery) = address.strip_prefix("/delivery/") {
            let (store, repository) = delivery.split_once('/').unwrap_or((delivery, ""));
            if store.is_empty() || !store.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
                return Err(anyhow::anyhow!("Invalid delivery store identity."));
            }
            (Some(store), repository)
        } else {
            (None, address.strip_prefix('/').unwrap_or(address))
        };
        let repository = if address.is_empty() {
            RepositoryTarget::Root
        } else {
            let encoded = address
                .strip_prefix("submodules/")
                .context("Unknown Git repository endpoint.")?;
            if encoded.is_empty() {
                return Err(anyhow::anyhow!("Missing submodule path."));
            }
            let submodule = percent_encoding::percent_decode_str(encoded)
                .decode_utf8()
                .context("Submodule path is not UTF-8.")?;
            RepositoryTarget::Submodule(submodule)
        };
        let operation = match service {
            "/info/lfs/objects/batch" => RepositoryOperation::LfsBatch,
            ""
            | "/"
            | "/HEAD"
            | "/info/refs"
            | "/git-upload-pack"
            | "/git-receive-pack"
            | "/git-upload-archive" => RepositoryOperation::Git(service),
            service if service.starts_with("/lfs/objects/") => {
                RepositoryOperation::LfsObject(&service["/lfs/objects/".len()..])
            }
            service if service.starts_with("/objects/") => RepositoryOperation::Git(service),
            _ => return Err(anyhow::anyhow!("Unknown Git repository operation.")),
        };
        Ok(Self {
            repository,
            operation,
            delivery: store.is_some(),
            store,
            base_path,
        })
    }
}
