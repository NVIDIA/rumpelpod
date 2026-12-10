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

const LEGACY_HEAD: &[u8] = b"refs/rumpelpod/host-head";

struct Packet<'a> {
    raw: &'a [u8],
    payload: Option<&'a [u8]>,
}

fn packets(mut bytes: &[u8]) -> Result<Vec<Packet<'_>>> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let header = bytes.get(..4).context("Truncated Git packet header")?;
        let length = usize::from_str_radix(std::str::from_utf8(header)?, 16)?;
        let size = if length == 0 { 4 } else { length };
        if size < 4 {
            return Err(anyhow::anyhow!("Unexpected delimiter in Git protocol v0"));
        }
        let raw = bytes.get(..size).context("Truncated Git packet")?;
        result.push(Packet {
            raw,
            payload: if length == 0 { None } else { Some(&raw[4..]) },
        });
        bytes = &bytes[size..];
    }
    Ok(result)
}

fn advertised_ref(payload: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = payload
        .iter()
        .position(|byte| *byte == 0 || *byte == b'\n')
        .unwrap_or(payload.len());
    let line = &payload[..end];
    let separator = line.iter().position(|byte| *byte == b' ')?;
    let oid = &line[..separator];
    if !matches!(oid.len(), 40 | 64) || !oid.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    Some((oid, &line[separator + 1..]))
}

fn append_packet(output: &mut Vec<u8>, payload: &[u8]) {
    output.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
    output.extend_from_slice(payload);
}

/// Legacy fetches expect a reserved ref name. Present it as a view of native
/// HEAD instead of writing a ref that can collide with another pod's shortcut.
/// Protocol v0 fetches the advertised OID, so receive-pack remains untouched.
pub(crate) fn legacy_advertisement(bytes: &[u8]) -> Result<Vec<u8>> {
    let packets = packets(bytes)?;
    let head = packets
        .iter()
        .filter_map(|packet| packet.payload.and_then(advertised_ref))
        .find_map(|(oid, name)| (name == b"HEAD").then_some(oid))
        .context("The legacy checkout has no advertised HEAD")?;
    if !bytes.ends_with(b"0000") {
        return Err(anyhow::anyhow!("Git advertisement has no final flush"));
    }
    let mut alias = head.to_vec();
    alias.push(b' ');
    alias.extend_from_slice(LEGACY_HEAD);
    alias.push(b'\n');
    let mut output = Vec::with_capacity(bytes.len() + alias.len() + 4);
    let mut refs_started = false;
    let mut inserted = false;
    for packet in packets {
        match packet.payload.and_then(advertised_ref) {
            Some((_, name)) => {
                refs_started = true;
                if name == LEGACY_HEAD || name.strip_suffix(b"^{}") == Some(LEGACY_HEAD) {
                    continue;
                }
                // A peeled tag stays next to its preceding ref. Insert among
                // real ref names, before shallow metadata and the final flush.
                if !inserted && !name.ends_with(b"^{}") && name > LEGACY_HEAD {
                    append_packet(&mut output, &alias);
                    inserted = true;
                }
            }
            None if refs_started && !inserted => {
                append_packet(&mut output, &alias);
                inserted = true;
            }
            None => {}
        }
        output.extend_from_slice(packet.raw);
    }
    Ok(output)
}

/// Shallow exclusions name refs rather than OIDs, unlike ordinary v0 wants.
pub(crate) fn legacy_fetch_request(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut output = Vec::with_capacity(bytes.len());
    for packet in packets(bytes)? {
        let exclusion = packet
            .payload
            .and_then(|payload| payload.strip_prefix(b"deepen-not "))
            .map(|value| value.strip_suffix(b"\n").unwrap_or(value));
        if matches!(exclusion, Some(value) if value == LEGACY_HEAD || value == b"rumpelpod/host-head")
        {
            append_packet(&mut output, b"deepen-not HEAD\n");
        } else {
            output.extend_from_slice(packet.raw);
        }
    }
    Ok(output)
}
