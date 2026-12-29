//! Records with their source archives, read from an IPFS gateway: to prove that a published package can be read, and to
//! get back the source archives that `hash --drop-sources` left behind.

use crate::car::{self, Car, Place};
use crate::cids::{self, DAG_JSON};
use crate::packages::Packages;
use crate::space::Space;
use crate::unixfs::{self, DAG_PB};
use crate::upload::Target;
use crate::{archive, diag, Fail};
use cid::Cid;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// Records asked for at a time. A gateway refuses more than a few requests per second.
const TOGETHER: usize = 4;
/// The most bytes of one record with its sources, each of which can have 256 MiB.
const LIMIT: u64 = 2 << 30;
/// Records between two lines on stderr.
const LINE: usize = 1000;

type Block = (Cid, Vec<u8>);

/// What a package that was read back held.
#[derive(Default)]
pub struct Read {
    pub records: u64,
    pub blocks: u64,
    pub bytes: u64,
}

/// GET until there is an answer that `check` accepts or `--timeout` is up.
fn ask<T>(target: &Target, url: &str, check: impl Fn(Vec<u8>) -> Result<T, Fail>) -> Result<T, Fail> {
    let deadline = Instant::now() + target.timeout;
    let mut pause = Duration::from_secs(1);
    loop {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(left))
            .timeout_recv_response(Some(left))
            .timeout_per_read(Some(target.timeout));
        let agent: ureq::Agent = config.build().into();
        let mut wait = pause;
        let reason = match agent.get(url).call() {
            Ok(response) if response.status().is_success() => {
                let read = response.into_body().with_config().limit(LIMIT).read_to_vec();
                match read.map_err(Fail::from).and_then(&check) {
                    Ok(value) => return Ok(value),
                    Err(error) => error.to_string(),
                }
            }
            Ok(response) => {
                let asked = response.headers().get("retry-after").and_then(|value| value.to_str().ok()?.parse().ok());
                wait = asked.map_or(wait, |seconds| Duration::from_secs(seconds).max(wait));
                format!("HTTP {}", response.status())
            }
            Err(error) => error.to_string(),
        };
        if Instant::now() + wait >= deadline {
            return Err(format!("cannot read {url}: {reason}").into());
        }
        std::thread::sleep(wait);
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}

/// The source archives that a packed record links to.
pub fn sources(record: &Value) -> Result<Vec<Cid>, String> {
    let links = archive::documents(record).map(archive::require_link);
    let mut roots: Vec<Cid> = links.filter_map(Result::transpose).collect::<Result<_, _>>()?;
    roots.sort_by_cached_key(Cid::to_string);
    roots.dedup();
    Ok(roots)
}

/// The record and all blocks of its sources, each with the bytes of its CID: the leaves of a source first, its root last.
fn record(target: &Target, cid: &Cid) -> Result<Vec<Block>, Fail> {
    ask(target, &format!("{}/ipfs/{cid}?format=car", target.gateway), |bytes| {
        let places: HashMap<Cid, Place> = car::sections(&bytes)?.into_iter().collect();
        let block = |cid: &Cid| -> Result<Block, Fail> {
            let place = places.get(cid).ok_or_else(|| format!("the answer lacks block {cid}"))?;
            let held = &bytes[place.0..place.1];
            match cids::intact(cid, held) {
                true => Ok((*cid, held.to_vec())),
                false => Err(format!("the bytes of block {cid} do not hash to it").into()),
            }
        };
        let mut blocks = vec![block(cid)?];
        let mut seen = HashSet::new();
        for root in sources(&serde_json::from_slice(&blocks[0].1)?)? {
            let mut levels = vec![vec![block(&root)?]];
            while let Some(level) = levels.last().filter(|level| level.iter().any(|(cid, _)| cid.codec() == DAG_PB)) {
                if levels.len() > 3 {
                    return Err(format!("source {root} is not a UnixFS file of this CLI").into());
                }
                let mut next = Vec::new();
                for (cid, bytes) in level.iter().filter(|(cid, _)| cid.codec() == DAG_PB) {
                    for child in unixfs::links(bytes).map_err(|error| format!("{cid}: {error}"))? {
                        next.push(block(&child)?);
                    }
                }
                levels.push(next);
            }
            blocks.extend(levels.into_iter().rev().flatten().filter(|(cid, _)| seen.insert(*cid)));
        }
        Ok(blocks)
    })
}

/// Each record from the gateway, in order. When one cannot be read, it ends after those asked for together with it.
fn each(target: &Target, records: &[Cid], mut take: impl FnMut(Vec<Block>) -> Result<(), Fail>) -> Result<(), Fail> {
    let mut done = 0;
    for part in records.chunks(TOGETHER) {
        let mut failed = None;
        for blocks in crate::spread(part, TOGETHER, |cid| record(target, cid).map_err(|error| error.to_string())) {
            match blocks {
                Ok(blocks) => take(blocks)?,
                Err(error) => failed = failed.or(Some(error)),
            }
        }
        if let Some(error) = failed {
            return Err(error.into());
        }
        if (done + part.len()) / LINE > done / LINE {
            diag::writeln(&format!("Read {} of {} records from {}", done + part.len(), records.len(), target.gateway));
        }
        done += part.len();
    }
    Ok(())
}

/// Read a package back: its index, and every record with all its source archives.
pub fn package(target: &Target, packages: &Packages, name: &str) -> Result<(Cid, Read), Fail> {
    let (shards, root) = packages.head(name)?;
    let mut read = Read::default();
    let index = shards.iter().chain([&root]);
    for (cid, _) in index {
        ask(target, &format!("{}/ipfs/{cid}?format=raw", target.gateway), |bytes| match cids::intact(cid, &bytes) {
            true => Ok(()),
            false => Err(format!("the bytes do not hash to {cid}").into()),
        })?;
        read.blocks += 1;
    }
    each(target, packages.listed(name)?, |blocks| {
        read.records += 1;
        read.blocks += blocks.len() as u64;
        read.bytes += blocks.iter().map(|(_, bytes)| bytes.len() as u64).sum::<u64>();
        Ok(())
    })?;
    Ok((root.0, read))
}

/// Bring the source archives of `records` into the CAR at `path`. What an earlier run brought there stays.
pub fn restore(target: &Target, records: &[(Cid, Vec<Cid>)], path: &Path, space: &Space) -> Result<Car, Fail> {
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", path.display());
    let mut file = File::options().read(true).write(true).create(true).truncate(false).open(path).map_err(failed)?;
    let mut held = HashSet::new();
    let mut end = 0;
    if let Ok(earlier) = Car::open(path) {
        end = earlier.start();
        // Up to where that run stopped.
        for (cid, place) in earlier.blocks().map_while(Result::ok) {
            if !cids::intact(&cid, &earlier.bytes(place)?) {
                break;
            }
            held.insert(cid);
            end = place.1;
        }
    }
    file.set_len(end as u64).map_err(failed)?;
    file.seek(SeekFrom::End(0)).map_err(failed)?;
    if end == 0 {
        // Every CAR names a root. Nothing reads the one of this file.
        file.write_all(&car::header(&[cids::of(DAG_JSON, b"null")])).map_err(failed)?;
    }
    // The root of a source is written after its other blocks.
    let lacking = records.iter().filter(|(_, roots)| roots.iter().any(|root| !held.contains(root)));
    let lacking: Vec<Cid> = lacking.map(|(cid, _)| *cid).collect();
    each(target, &lacking, |blocks| {
        for (cid, bytes) in blocks.iter().skip(1) {
            if held.insert(*cid) {
                let mut section = Vec::with_capacity(bytes.len() + 64);
                car::put(&mut section, cid, bytes)?;
                file.write_all(&section).map_err(failed)?;
                space.wrote(section.len() as u64)?;
            }
        }
        Ok(())
    })?;
    Car::open(path)
}
