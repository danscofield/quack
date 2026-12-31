//! ACPI IORT parsing: PCI `RequesterID` to ITS `DeviceID` translation.
//!
//! Layout follows the Arm IORT specification (DEN0049):
//!
//! - Table: SDT header (36 bytes), node count (u32 at 36), offset of the first
//!   node (u32 at 40). Revision 0 tables add a reserved u32 at 44; revision 1
//!   tables (Graviton firmware, for example) do not and put the first node at 44,
//!   so the parser follows the node offset field and accepts nodes from 44.
//! - Node header (16 bytes): type (u8 at 0), length (u16 at 1), revision (u8 at 3),
//!   identifier (u32 at 4), number of ID mappings (u32 at 8), offset of the ID
//!   mapping array from the node start (u32 at 12).
//! - Node types used: 0 ITS group (ITS count u32 at 16, identifiers from 20),
//!   2 root complex (PCI segment u32 at 28), 3 `SMMUv1`/v2, 4 `SMMUv3`.
//! - ID mapping (20 bytes): input base (0), number of IDs minus one (4), output
//!   base (8), output reference as an offset from the table start (12), flags (16,
//!   bit 0 = single mapping, which covers exactly the input base).
//!
//! The parser resolves each root complex mapping through at most
//! [`MAX_HOPS`] nodes to an ITS group and keeps the result as flat [`RcMap`]
//! ranges. Every offset is bounds-checked, so a malformed table yields an
//! error instead of an out-of-bounds read or a hang.

/// Maximum resolved ID ranges kept.
pub const MAX_ID_MAPS: usize = 16;
/// Maximum nodes followed from a root complex to an ITS group.
pub const MAX_HOPS: usize = 4;

/// SDT header, node count, and node offset. The reserved u32 at 44 is not present in every revision.
const TABLE_HEADER_LEN: usize = 44;
const NODE_HEADER_LEN: usize = 16;
const MAPPING_LEN: usize = 20;
const MAPPING_SINGLE: u32 = 1;
/// Upper bound on ID mappings examined per table, so crafted fan-out cannot stall the parser.
const WORK_BUDGET: usize = 4096;

const NODE_ITS_GROUP: u8 = 0;
const NODE_ROOT_COMPLEX: u8 = 2;
const NODE_SMMU_V1V2: u8 = 3;
const NODE_SMMU_V3: u8 = 4;

/// Reasons an IORT is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IortError {
    /// Shorter than its header, its declared length, or a node it declares.
    Truncated,
    /// Signature is not `IORT`.
    BadSignature,
    /// Bytes do not sum to zero.
    BadChecksum,
    /// A node has an invalid length, array placement, or reference.
    BadNode,
    /// A mapping chain exceeds [`MAX_HOPS`] nodes (a loop or an overlong chain).
    Loop,
}

/// One PCI root complex ID range, already resolved to an ITS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RcMap {
    /// PCI segment of the root complex.
    pub segment: u32,
    /// First `RequesterID` of the range.
    pub input_base: u32,
    /// Number of IDs in the range minus one (the range is `input_base ..= input_base + count`).
    pub count: u32,
    /// `DeviceID` that `input_base` maps to.
    pub output_base: u32,
    /// Identifier of the ITS (matches the MADT GIC ITS id).
    pub its_id: u32,
}

/// Resolved IORT: PCI root complex ranges to ITS `DeviceID`s.
#[derive(Clone, Debug)]
pub struct Iort {
    maps: [RcMap; MAX_ID_MAPS],
    len: usize,
}

fn rd16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o.checked_add(2)?)?.try_into().ok()?))
}

fn rd32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o.checked_add(4)?)?.try_into().ok()?))
}

/// A node header validated against the table bounds.
#[derive(Clone, Copy)]
struct Node<'a> {
    ty: u8,
    /// The node's bytes, `length` long.
    bytes: &'a [u8],
}

impl<'a> Node<'a> {
    /// Reads the node at `off` in `t`.
    fn at(t: &'a [u8], off: usize) -> Result<Self, IortError> {
        let end_hdr = off.checked_add(NODE_HEADER_LEN).ok_or(IortError::BadNode)?;
        if off < TABLE_HEADER_LEN {
            return Err(IortError::BadNode);
        }
        if end_hdr > t.len() {
            return Err(IortError::Truncated);
        }
        let len = usize::from(rd16(t, off + 1).ok_or(IortError::Truncated)?);
        if len < NODE_HEADER_LEN {
            return Err(IortError::BadNode);
        }
        let bytes = t.get(off..off + len).ok_or(IortError::Truncated)?;
        Ok(Self { ty: bytes[0], bytes })
    }

    /// The node's ID mappings as `(array offset, count)`, bounds-checked.
    fn mappings(&self) -> Result<(usize, usize), IortError> {
        let n = rd32(self.bytes, 8).ok_or(IortError::BadNode)? as usize;
        let off = rd32(self.bytes, 12).ok_or(IortError::BadNode)? as usize;
        if n == 0 {
            return Ok((off, 0));
        }
        let end = n.checked_mul(MAPPING_LEN).and_then(|s| s.checked_add(off)).ok_or(IortError::BadNode)?;
        if off < NODE_HEADER_LEN || end > self.bytes.len() {
            return Err(IortError::BadNode);
        }
        Ok((off, n))
    }
}

/// One decoded ID mapping.
struct Mapping {
    input_base: u32,
    /// Number of IDs minus one (0 for a single mapping).
    count: u32,
    output_base: u32,
    target: usize,
    single: bool,
}

fn mapping(node: &Node<'_>, off: usize, i: usize) -> Result<Mapping, IortError> {
    let o = off + i * MAPPING_LEN;
    let rd = |d: usize| rd32(node.bytes, o + d).ok_or(IortError::BadNode);
    let flags = rd(16)?;
    let single = flags & MAPPING_SINGLE != 0;
    Ok(Mapping { input_base: rd(0)?, count: if single { 0 } else { rd(4)? }, output_base: rd(8)?, target: rd(12)? as usize, single })
}

/// State shared by the recursive walk.
struct Walk<'a> {
    table: &'a [u8],
    segment: u32,
    budget: usize,
    out: &'a mut Iort,
}

impl Walk<'_> {
    /// Resolves IDs `in_lo..=in_hi` arriving at the node at `node_off`.
    /// `rid_lo` is the root complex `RequesterID` that corresponds to `in_lo`.
    fn follow(&mut self, node_off: usize, in_lo: u64, in_hi: u64, rid_lo: u64, hops: usize) -> Result<(), IortError> {
        if hops > MAX_HOPS {
            return Err(IortError::Loop);
        }
        let node = Node::at(self.table, node_off)?;
        match node.ty {
            NODE_ITS_GROUP => {
                let n = rd32(node.bytes, 16).ok_or(IortError::BadNode)?;
                if n == 0 {
                    return Ok(());
                }
                let its_id = rd32(node.bytes, 20).ok_or(IortError::BadNode)?;
                if self.out.len < MAX_ID_MAPS {
                    self.out.maps[self.out.len] = RcMap {
                        segment: self.segment,
                        input_base: rid_lo as u32,
                        count: (in_hi - in_lo) as u32,
                        output_base: in_lo as u32,
                        its_id,
                    };
                    self.out.len += 1;
                }
                Ok(())
            }
            NODE_SMMU_V1V2 | NODE_SMMU_V3 => {
                let (off, n) = node.mappings()?;
                // SMMUv3 DeviceID mapping index (offset 64) names the mapping used for the
                // SMMU's own MSIs. It does not translate downstream devices.
                let own = if node.ty == NODE_SMMU_V3 { rd32(node.bytes, 64).map(|v| v as usize) } else { None };
                for i in 0..n {
                    if self.budget == 0 {
                        return Err(IortError::Loop);
                    }
                    self.budget -= 1;
                    let m = mapping(&node, off, i)?;
                    if own == Some(i) && m.single {
                        continue;
                    }
                    let lo = in_lo.max(u64::from(m.input_base));
                    let hi = in_hi.min(u64::from(m.input_base) + u64::from(m.count));
                    if lo > hi {
                        continue;
                    }
                    let next_lo = u64::from(m.output_base) + (lo - u64::from(m.input_base));
                    self.follow(m.target, next_lo, next_lo + (hi - lo), rid_lo + (lo - in_lo), hops + 1)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

impl Iort {
    /// Parses and resolves an IORT.
    ///
    /// # Errors
    /// See [`IortError`].
    pub fn parse(table: &[u8]) -> Result<Self, IortError> {
        if table.len() < TABLE_HEADER_LEN {
            return Err(IortError::Truncated);
        }
        if &table[0..4] != b"IORT" {
            return Err(IortError::BadSignature);
        }
        let declared = rd32(table, 4).ok_or(IortError::Truncated)? as usize;
        if declared < TABLE_HEADER_LEN || declared > table.len() {
            return Err(IortError::Truncated);
        }
        let t = &table[..declared];
        if t.iter().fold(0u8, |a, b| a.wrapping_add(*b)) != 0 {
            return Err(IortError::BadChecksum);
        }
        let count = rd32(t, 36).ok_or(IortError::Truncated)?;
        let mut off = rd32(t, 40).ok_or(IortError::Truncated)? as usize;
        let mut me = Self { maps: [RcMap::default(); MAX_ID_MAPS], len: 0 };
        let mut budget = WORK_BUDGET;
        for _ in 0..count {
            let node = Node::at(t, off)?;
            if node.ty == NODE_ROOT_COMPLEX {
                let segment = rd32(node.bytes, 28).ok_or(IortError::BadNode)?;
                let (moff, n) = node.mappings()?;
                let mut w = Walk { table: t, segment, budget, out: &mut me };
                for i in 0..n {
                    if w.budget == 0 {
                        return Err(IortError::Loop);
                    }
                    w.budget -= 1;
                    let m = mapping(&node, moff, i)?;
                    let lo = u64::from(m.input_base);
                    let out_lo = u64::from(m.output_base);
                    w.follow(m.target, out_lo, out_lo + u64::from(m.count), lo, 1)?;
                }
                budget = w.budget;
            }
            off += node.bytes.len();
        }
        Ok(me)
    }

    /// Resolved ranges.
    #[must_use]
    pub fn maps(&self) -> &[RcMap] {
        &self.maps[..self.len]
    }

    /// ITS id and `DeviceID` for a PCI function. `rid = bus << 8 | dev << 3 | func`.
    ///
    /// Returns the first range containing `rid`, or `None`.
    #[must_use]
    pub fn device_id(&self, segment: u32, rid: u32) -> Option<(u32, u32)> {
        self.maps().iter().find_map(|m| {
            let in_range = m.segment == segment && rid >= m.input_base && u64::from(rid) <= u64::from(m.input_base) + u64::from(m.count);
            in_range.then(|| (m.its_id, m.output_base.wrapping_add(rid - m.input_base)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(ty: u8, body: &[u8], maps: &[(u32, u32, u32, u32, u32)]) -> Vec<u8> {
        let mut b = vec![0u8; NODE_HEADER_LEN];
        b.extend_from_slice(body);
        let arr = b.len() as u32;
        for m in maps {
            for v in [m.0, m.1, m.2, m.3, m.4] {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        b[0] = ty;
        let len = (b.len() as u16).to_le_bytes();
        b[1..3].copy_from_slice(&len);
        b[8..12].copy_from_slice(&(maps.len() as u32).to_le_bytes());
        b[12..16].copy_from_slice(&arr.to_le_bytes());
        b
    }

    fn table(nodes: &[Vec<u8>]) -> Vec<u8> {
        // Revision 0 layout: the reserved u32 at 44 is present and the first node is at 48.
        let mut t = vec![0u8; 48];
        t[0..4].copy_from_slice(b"IORT");
        t[36..40].copy_from_slice(&(nodes.len() as u32).to_le_bytes());
        t[40..44].copy_from_slice(&48u32.to_le_bytes());
        for n in nodes {
            t.extend_from_slice(n);
        }
        let n = t.len() as u32;
        t[4..8].copy_from_slice(&n.to_le_bytes());
        let sum = t.iter().fold(0u8, |a, b| a.wrapping_add(*b));
        t[9] = 0u8.wrapping_sub(sum);
        t
    }

    fn its(id: u32) -> Vec<u8> {
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(&id.to_le_bytes());
        node(NODE_ITS_GROUP, &body, &[])
    }

    fn rc(segment: u32, maps: &[(u32, u32, u32, u32, u32)]) -> Vec<u8> {
        let mut body = vec![0u8; 12];
        body.extend_from_slice(&segment.to_le_bytes());
        node(NODE_ROOT_COMPLEX, &body, maps)
    }

    #[test]
    fn rc_direct_to_its() {
        // ITS group at 48 (length 24). RC maps RIDs 0..=0xFF to DeviceID 0x100...
        let t = table(&[its(7), rc(0, &[(0, 0xFF, 0x100, 48, 0)])]);
        let i = Iort::parse(&t).unwrap();
        assert_eq!(i.device_id(0, 0x18), Some((7, 0x118)));
        assert_eq!(i.device_id(0, 0x100), None);
        assert_eq!(i.device_id(1, 0x18), None);
    }

    #[test]
    fn rc_through_smmu() {
        let smmu_off = 48 + 24;
        let smmu = node(NODE_SMMU_V3, &[0u8; 48], &[(0x40, 0x3F, 0x1000, 48, 0)]);
        let t = table(&[its(2), smmu, rc(0, &[(0, 0xFF, 0, smmu_off, 0)])]);
        let i = Iort::parse(&t).unwrap();
        assert_eq!(i.device_id(0, 0x41), Some((2, 0x1001)));
        assert_eq!(i.device_id(0, 0x10), None);
    }

    /// The IORT read from a Graviton (t4g) instance: revision 1, first node at 44, one ITS group
    /// (id 0) at 44, and a root complex on segment 0 mapping RIDs 0..=0xFFFF one-to-one to it.
    const GRAVITON_IORT: [u8; 120] = [
        0x49, 0x4f, 0x52, 0x54, 0x78, 0x00, 0x00, 0x00, 0x01, 0x0b, 0x41, 0x4d, 0x41, 0x5a, 0x4f, 0x4e, 0x41, 0x4d, 0x5a, 0x4e,
        0x49, 0x4f, 0x52, 0x54, 0x01, 0x00, 0x00, 0x00, 0x41, 0x4d, 0x5a, 0x4e, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
        0x2c, 0x00, 0x00, 0x00, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x34, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x20, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn graviton_iort_first_node_at_44() {
        let i = Iort::parse(&GRAVITON_IORT).unwrap();
        assert_eq!(i.maps().len(), 1);
        // ENA is typically at 00:05.0 (RID 0x28); every RID maps to the same DeviceID.
        assert_eq!(i.device_id(0, 0x28), Some((0, 0x28)));
        assert_eq!(i.device_id(0, 0xFFFF), Some((0, 0xFFFF)));
        assert_eq!(i.device_id(1, 0x28), None);
        // Nodes may not overlap the 44-byte header.
        let mut bad = GRAVITON_IORT;
        bad[40] = 40;
        bad[9] = bad[9].wrapping_add(4);
        assert_eq!(Iort::parse(&bad).unwrap_err(), IortError::BadNode);
    }

    #[test]
    fn loop_and_corruption() {
        let smmu = node(NODE_SMMU_V1V2, &[], &[(0, 0xFF, 0, 48, 0)]);
        let t = table(&[smmu, rc(0, &[(0, 0xFF, 0, 48, 0)])]);
        assert_eq!(Iort::parse(&t).unwrap_err(), IortError::Loop);
        let mut t = table(&[its(1)]);
        t[20] ^= 1;
        assert_eq!(Iort::parse(&t).unwrap_err(), IortError::BadChecksum);
        assert_eq!(Iort::parse(&t[..30]).unwrap_err(), IortError::Truncated);
    }
}
