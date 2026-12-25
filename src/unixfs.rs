//! The UnixFS CID of a file as `ipfs add --cid-version 1 --raw-leaves` (kubo)
//! and ipfs-unixfs-importer compute it: 262144-byte raw leaves under a
//! balanced dag-pb tree of up to 174 links per node. Only the archive writer keeps the blocks.

use crate::car::leb;
use crate::cids;
use crate::Fail;
use cid::Cid;
use std::borrow::Cow;
use std::io::Read;

pub(crate) const CHUNK: usize = 262_144;
const WIDTH: usize = 174;
pub const DAG_PB: u64 = 0x70;

/// A node of the tree: its CID, the bytes of the DAG below it, the file bytes it covers.
struct Node {
    cid: Cid,
    total: u64,
    covers: u64,
}

/// The dag-pb file node linking `children` in order.
fn parent(children: &[Node]) -> (Node, Vec<u8>) {
    let covers = children.iter().map(|child| child.covers).sum();
    // UnixFS: type File, the file size, then the size each child covers
    let mut data = vec![0x08, 0x02, 0x18];
    leb(covers, &mut data);
    for child in children {
        data.push(0x20);
        leb(child.covers, &mut data);
    }
    let mut block = Vec::new();
    for child in children {
        let hash = child.cid.to_bytes();
        // a link: the hash, an empty name, the size of the DAG below it
        let mut link = vec![0x0a];
        leb(hash.len() as u64, &mut link);
        link.extend(hash);
        link.extend([0x12, 0x00, 0x18]);
        leb(child.total, &mut link);
        block.push(0x12);
        leb(link.len() as u64, &mut block);
        block.extend(link);
    }
    block.push(0x0a);
    leb(data.len() as u64, &mut block);
    block.extend(data);
    let below: u64 = children.iter().map(|child| child.total).sum();
    (Node { cid: cids::of(DAG_PB, &block), total: block.len() as u64 + below, covers }, block)
}

pub fn cid(source: impl Read) -> Result<Cid, Fail> {
    blocks(source, |_, _| Ok(()))
}

/// Emit each block of the file as it is hashed, ending with the root.
pub fn blocks(mut source: impl Read, mut put: impl FnMut(&Cid, &[u8]) -> Result<(), Fail>) -> Result<Cid, Fail> {
    let mut level = Vec::new();
    let mut chunk = vec![0u8; CHUNK];
    loop {
        let mut filled = 0;
        while filled < CHUNK {
            match source.read(&mut chunk[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        if filled > 0 || level.is_empty() {
            let leaf = &chunk[..filled];
            let cid = cids::of(cids::RAW, leaf);
            put(&cid, leaf)?;
            level.push(Node { cid, total: filled as u64, covers: filled as u64 });
        }
        if filled < CHUNK {
            break;
        }
    }
    // A file of one chunk is that chunk; anything longer gets parents until one node is left.
    while level.len() > 1 {
        level = level
            .chunks(WIDTH)
            .map(|children| {
                let (node, bytes) = parent(children);
                put(&node.cid, &bytes)?;
                Ok(node)
            })
            .collect::<Result<_, Fail>>()?;
    }
    Ok(level.remove(0).cid)
}

/// Read the links written by parent: both the link size and CID size fit in
/// one byte, and each hash is a 36-byte CIDv1 (raw or dag-pb, SHA-256).
/// The file reader checks all sizes and UnixFS metadata by rebuilding the root.
pub fn links(mut block: &[u8]) -> Result<Vec<Cid>, String> {
    let invalid = "invalid UnixFS dag-pb file";
    let mut children = Vec::new();
    while let [0x12, len, rest @ ..] = block {
        if children.len() == WIDTH {
            return Err(invalid.into());
        }
        let (link, next) = rest.split_at_checked(usize::from(*len)).ok_or(invalid)?;
        let [0x0a, 36, body @ ..] = link else { return Err(invalid.into()) };
        let (bytes, tail) = body.split_at_checked(36).ok_or(invalid)?;
        let child = Cid::try_from(bytes).map_err(|_| invalid)?;
        if !matches!(child.codec(), cids::RAW | DAG_PB) || !tail.starts_with(&[0x12, 0, 0x18]) {
            return Err(invalid.into());
        }
        children.push(child);
        block = next;
    }
    if children.is_empty() || block.first() != Some(&0x0a) {
        return Err(invalid.into());
    }
    Ok(children)
}

/// Reassemble a bounded source archive in link order, including repeated
/// chunks. Check the canonical tree, not just the concatenated file bytes.
pub fn read<'a>(root: &Cid, mut get: impl FnMut(&Cid) -> Result<Option<Cow<'a, [u8]>>, Fail>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pending = vec![(*root, 0)];
    while let Some((key, depth)) = pending.pop() {
        let bytes = get(&key).map_err(|err| err.to_string())?.ok_or_else(|| format!("missing UnixFS block {key}"))?;
        match key.codec() {
            cids::RAW => {
                if bytes.len() > CHUNK || out.len() + bytes.len() > crate::archive::MAX_ARCHIVE_BYTES {
                    return Err(format!("UnixFS source {root} exceeds the size limit"));
                }
                out.extend_from_slice(&bytes);
            }
            // Two parent levels already cover over 7 GiB. Bound the walk even
            // if a corrupt block links back to itself.
            DAG_PB if depth < 2 => {
                let children = links(&bytes).map_err(|err| format!("{key}: {err}"))?;
                pending.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
            }
            _ => return Err(format!("invalid UnixFS source block {key}")),
        }
    }
    if cid(out.as_slice()).map_err(|err| err.to_string())? != *root {
        return Err(format!("source {root} does not match its UnixFS CID"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    /// CIDs ipfs-unixfs-importer 15.4.0 gives the same generated bytes with
    /// `{cidVersion: 1, rawLeaves: true}`, as elephant-cli 1.58.1 called it.
    #[test]
    fn matches_the_importer_elephant_cli_1_used() {
        for (size, expected) in [
            (0usize, "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku"),
            (1, "bafkreigkgwdvr5wspzwpiutssn4xpj2i7wedshnwphhnu7ohx4pqaxxipe"),
            (262_144, "bafkreieiuj5mzeuqor24l4lmo2yumm6665yv4gq7ozzp2nrfmqrjyboosy"),
            (262_145, "bafybeich6cqd6yabw3cku6edwmz4rvwe275nx2l6ootvc2bpbt5bdvarua"),
            (1_000_000, "bafybeiclwhwdl4p5zj7tkk4w4xwcnphz76aibkikjcfmx7cecdfjdtlstq"),
            (174 * 262_144, "bafybeiafkae3md3zfgdgpk2ztpkul5dzotu4bgbnvuinadceqrqa2rz7bi"),
            (174 * 262_144 + 1, "bafybeibo5yjphmmdq6aigqtgrijost25l5lmv5l37von7hrjv7sagnx4sy"),
        ] {
            let bytes: Vec<u8> = (0..size).map(|at| ((at * 31 + 7) % 251) as u8).collect();
            assert_eq!(super::cid(bytes.as_slice()).unwrap().to_string(), expected, "{size} bytes");
        }
    }
}
