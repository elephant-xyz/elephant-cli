//! One county CAR as several packages, one per year of a date in its records, such as the `recording_date` of a loan.
//!
//! A package is what `hash` would write for its records alone: a `DataGroupIndex` v2 that lists them in the order of the
//! county CAR, with their source archives. It is never written to the disk: its root follows from the CIDs of its
//! records, and `upload` streams its blocks out of the county CAR. A year without new records keeps its root.

use crate::car::{self, Car, Index, Place};
use crate::cids::{self, DAG_JSON};
use crate::hash::{index, linked, shard, SHARD};
use crate::unixfs::{self, DAG_PB};
use crate::{fetched, Fail};
use cid::Cid;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;

/// The package of the records without a date.
pub const UNDATED: &str = "undated";

/// The packages whose records may be in a CAR without their source archives, because those are published.
pub struct Gone {
    /// The date field that names the package of a record.
    field: String,
    names: BTreeSet<String>,
}

impl Gone {
    /// `flag` is the option that gave the names.
    pub fn new(field: &str, names: &[String], flag: &str) -> Result<Self, String> {
        let valid = |name: &&String| *name != UNDATED && !(name.len() == 4 && name.bytes().all(|byte| byte.is_ascii_digit()));
        match names.iter().find(valid) {
            Some(name) => Err(format!("{flag} takes years such as 2025, or {UNDATED}, got '{name}'")),
            None => Ok(Self { field: field.to_string(), names: names.iter().cloned().collect() }),
        }
    }

    /// The package of a record, when it is one of these.
    pub fn of(&self, record: &Value) -> Result<Option<String>, String> {
        Ok(Some(year(record, &self.field)?).filter(|name| self.names.contains(name)))
    }
}

pub struct Packages<'a> {
    car: &'a Car,
    places: HashMap<Cid, Place>,
    /// Source archives that the county CAR lacks.
    fetched: Option<(&'a Car, HashMap<Cid, Place>)>,
    schema: String,
    /// The records of each package, in the order of the county CAR.
    pub records: BTreeMap<String, Vec<Cid>>,
}

/// The year of the earliest date that the entities of a packed record have in `field`.
pub fn year(record: &Value, field: &str) -> Result<String, String> {
    let dates = record["entities"].as_object().into_iter().flat_map(|entities| entities.values());
    let mut first: Option<&str> = None;
    for date in dates.map(|entity| &entity[field]).filter(|date| !date.is_null()) {
        let text = date.as_str().filter(|text| {
            let bytes = text.as_bytes();
            bytes.len() >= 10 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-' && bytes[7] == b'-'
        });
        let text = text.ok_or_else(|| format!("{field} is {date}, not a date such as 2026-01-31"))?;
        first = Some(first.map_or(text, |known| known.min(text)));
    }
    Ok(first.map_or(UNDATED, |date| &date[..4]).to_string())
}

impl<'a> Packages<'a> {
    pub fn new(car: &'a Car, field: &str) -> Result<Self, Fail> {
        let [root] = car.roots[..] else {
            return Err(format!("expected one root, found {}", car.roots.len()).into());
        };
        // ponytail: some 100 bytes for each block of the CAR; a walk by shard would need less for very large counties
        let mut packages = Self { car, places: places(car)?, fetched: None, schema: String::new(), records: BTreeMap::new() };
        let head = packages.json(&root)?;
        if head["label"] != "DataGroupIndex" {
            return Err(format!("only a DataGroupIndex v2 archive can be split by year ({root})").into());
        }
        let listed = Index::read(&head).map_err(|error| format!("{error} ({root})"))?;
        let mut count = 0;
        for shard in &listed.shards {
            for record in Index::groups(&packages.json(shard)?).map_err(|error| format!("{error} ({shard})"))? {
                let year = year(&packages.json(&record)?, field).map_err(|error| format!("record {record}: {error}"))?;
                packages.records.entry(year).or_default().push(record);
                count += 1;
            }
        }
        if count != listed.count {
            return Err(format!("the index declares {} records but its shards hold {count} ({root})", listed.count).into());
        }
        packages.schema = listed.schema;
        Ok(packages)
    }

    fn place(&self, cid: &Cid) -> Result<Place, Fail> {
        Ok(*self.places.get(cid).ok_or_else(|| format!("block {cid} is not in the car"))?)
    }

    fn json(&self, cid: &Cid) -> Result<Value, Fail> {
        let bytes = self.car.bytes(self.place(cid)?)?;
        if cid.codec() != DAG_JSON || !cids::intact(cid, &bytes) {
            return Err(format!("block {cid} is damaged or not dag-json").into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Take what the county CAR lacks from this one.
    pub fn fetched(&mut self, car: &'a Car) -> Result<(), Fail> {
        self.fetched = Some((car, places(car)?));
        Ok(())
    }

    /// A block of a source archive, and the CAR it is in.
    fn source(&self, cid: &Cid) -> Result<(&'a Car, Place), Fail> {
        let fetched = || self.fetched.as_ref().and_then(|(car, places)| Some((*car, *places.get(cid)?)));
        let place = self.places.get(cid).map(|place| (self.car, *place)).or_else(fetched);
        Ok(place.ok_or_else(|| format!("block {cid} is not in the car"))?)
    }

    /// The records of a package that the county CAR has without all their source archives, with the missing ones.
    pub fn lacking(&self, name: &str) -> Result<Vec<(Cid, Vec<Cid>)>, Fail> {
        let mut found = Vec::new();
        for record in self.listed(name)? {
            let mut roots = fetched::sources(&self.json(record)?).map_err(|error| format!("{record}: {error}"))?;
            roots.retain(|root| !self.places.contains_key(root));
            if !roots.is_empty() {
                found.push((*record, roots));
            }
        }
        Ok(found)
    }

    pub fn listed(&self, name: &str) -> Result<&[Cid], Fail> {
        let known = || self.records.keys().cloned().collect::<Vec<_>>().join(", ");
        Ok(self.records.get(name).ok_or_else(|| format!("no package {name} in this CAR; it has {}", known()))?)
    }

    /// The shards and the index of a package, as blocks.
    pub fn head(&self, name: &str) -> Result<(Vec<Block>, Block), Fail> {
        let records = self.listed(name)?;
        let block = |text: String| (cids::of(DAG_JSON, text.as_bytes()), text.into_bytes());
        let links = |cids: &mut dyn Iterator<Item = &Cid>| cids.map(|cid| linked(&cid.to_string())).collect::<Vec<_>>();
        let shards: Vec<Block> = records.chunks(SHARD).map(|part| block(shard(&links(&mut part.iter())))).collect();
        let root = block(index(records.len() as u64, &self.schema, &links(&mut shards.iter().map(|(cid, _)| cid))));
        Ok((shards, root))
    }

    pub fn root(&self, name: &str) -> Result<Cid, Fail> {
        Ok(self.head(name)?.1 .0)
    }

    /// The CAR of a package.
    pub fn stream(&self, name: &str) -> Result<Package<'a>, Fail> {
        let (shards, root) = self.head(name)?;
        let mut package = Package { root: root.0, size: 0, blocks: 0, pieces: Vec::new(), starts: Vec::new(), next: 0, at: 0 };
        package.push(Piece::Bytes(car::header(&[root.0])));
        for (records, shard) in self.listed(name)?.chunks(SHARD).zip(shards) {
            let mut written = HashSet::new();
            for record in records {
                package.copy(record, (self.car, self.place(record)?));
                for source in fetched::sources(&self.json(record)?).map_err(|error| format!("{record}: {error}"))? {
                    // The leaves first and the root last, as `hash` writes them.
                    let mut levels = vec![vec![source]];
                    while let Some(level) = levels.last().filter(|level| level.iter().any(|cid| cid.codec() == DAG_PB)) {
                        let mut next = Vec::new();
                        for cid in level.iter().filter(|cid| cid.codec() == DAG_PB) {
                            let (car, place) = self.source(cid)?;
                            next.extend(unixfs::links(&car.bytes(place)?).map_err(|error| format!("{cid}: {error}"))?);
                        }
                        levels.push(next);
                    }
                    for cid in levels.into_iter().rev().flatten() {
                        if written.insert(cid) {
                            package.copy(&cid, self.source(&cid)?);
                        }
                    }
                }
            }
            package.add(&shard)?;
        }
        package.add(&root)?;
        Ok(package)
    }
}

/// Where each block of a CAR is.
fn places(car: &Car) -> Result<HashMap<Cid, Place>, Fail> {
    let mut places = HashMap::new();
    for block in car.blocks() {
        let (cid, place) = block?;
        places.entry(cid).or_insert(place);
    }
    Ok(places)
}

type Block = (Cid, Vec<u8>);

enum Piece<'a> {
    Bytes(Vec<u8>),
    /// A part of the county CAR, or of the one with fetched sources.
    Copy(&'a Car, Place),
}

/// The bytes of one package's CAR, read from the county CAR as they are needed.
pub struct Package<'a> {
    pub root: Cid,
    pub size: u64,
    pub blocks: u64,
    pieces: Vec<Piece<'a>>,
    /// Where each piece begins in the package.
    starts: Vec<u64>,
    next: usize,
    at: usize,
}

impl<'a> Package<'a> {
    fn push(&mut self, piece: Piece<'a>) {
        self.starts.push(self.size);
        self.size += match &piece {
            Piece::Bytes(bytes) => bytes.len(),
            Piece::Copy(_, place) => place.1 - place.0,
        } as u64;
        self.pieces.push(piece);
    }

    fn add(&mut self, (cid, bytes): &Block) -> Result<(), Fail> {
        let mut section = Vec::new();
        car::put(&mut section, cid, bytes)?;
        self.push(Piece::Bytes(section));
        self.blocks += 1;
        Ok(())
    }

    fn copy(&mut self, cid: &Cid, (car, place): (&'a Car, Place)) {
        let (id, mut section) = (cid.to_bytes(), Vec::new());
        car::leb((id.len() + place.1 - place.0) as u64, &mut section);
        section.extend(id);
        self.push(Piece::Bytes(section));
        self.push(Piece::Copy(car, place));
        self.blocks += 1;
    }

    /// The bytes from `from` to `to`, wherever `read` is.
    pub fn part(&self, from: u64, to: u64) -> Result<Vec<u8>, Fail> {
        let mut bytes = Vec::with_capacity((to - from) as usize);
        let first = self.starts.partition_point(|start| *start <= from).saturating_sub(1);
        for (piece, start) in self.pieces[first..].iter().zip(&self.starts[first..]).take_while(|(_, start)| **start < to) {
            let (skip, end) = (from.saturating_sub(*start) as usize, (to - start) as usize);
            match piece {
                Piece::Bytes(piece) => bytes.extend_from_slice(&piece[skip..end.min(piece.len())]),
                Piece::Copy(car, place) => bytes.extend_from_slice(&car.bytes((place.0 + skip, place.1.min(place.0 + end)))?),
            }
        }
        Ok(bytes)
    }

    /// The CID and the length of every block, in their order. With them the bytes of the package are given.
    pub fn layout(&self) -> Sha256 {
        self.pieces.iter().fold(Sha256::new(), |layout, piece| match piece {
            Piece::Bytes(bytes) => layout.chain_update(bytes),
            Piece::Copy(_, place) => layout.chain_update(((place.1 - place.0) as u64).to_le_bytes()),
        })
    }
}

impl Read for Package<'_> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let mut filled = 0;
        while let Some(piece) = self.pieces.get(self.next).filter(|_| filled < into.len()) {
            let room = into.len() - filled;
            let (copied, whole) = match piece {
                Piece::Bytes(bytes) => {
                    let end = bytes.len().min(self.at + room);
                    into[filled..filled + end - self.at].copy_from_slice(&bytes[self.at..end]);
                    (end - self.at, bytes.len())
                }
                Piece::Copy(car, (from, to)) => {
                    let end = (*to).min(from + self.at + room);
                    let bytes = car.bytes((from + self.at, end)).map_err(std::io::Error::other)?;
                    into[filled..filled + bytes.len()].copy_from_slice(&bytes);
                    (bytes.len(), to - from)
                }
            };
            filled += copied;
            self.at += copied;
            if self.at == whole {
                (self.next, self.at) = (self.next + 1, 0);
            }
        }
        Ok(filled)
    }
}
