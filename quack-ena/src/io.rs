//! I/O queue descriptors (`ena_eth_io_defs.h`).

use crate::wire::wire_struct;

/// Descriptor and completion-entry sizes in bytes.
pub const TX_DESC_SIZE: usize = 16;
pub const RX_DESC_SIZE: usize = 16;
pub const TX_CDESC_SIZE: usize = 8;
pub const RX_CDESC_BASE_SIZE: usize = 16;
pub const RX_CDESC_EXT_SIZE: usize = 32;

/// L3 protocol indices (`ena_eth_io_l3_proto_index`).
pub const L3_PROTO_UNKNOWN: u32 = 0;
pub const L3_PROTO_IPV4: u32 = 8;
pub const L3_PROTO_IPV6: u32 = 11;
/// L4 protocol indices (`ena_eth_io_l4_proto_index`).
pub const L4_PROTO_UNKNOWN: u32 = 0;
pub const L4_PROTO_TCP: u32 = 12;
pub const L4_PROTO_UDP: u32 = 13;

// `TxDesc::len_ctrl`.
pub const TX_LEN_MASK: u32 = 0xffff;
pub const TX_REQ_ID_HI_SHIFT: u32 = 16;
pub const TX_REQ_ID_HI_MASK: u32 = 0x3f << 16;
pub const TX_META_DESC: u32 = 1 << 23;
pub const TX_PHASE: u32 = 1 << 24;
pub const TX_FIRST: u32 = 1 << 26;
pub const TX_LAST: u32 = 1 << 27;
pub const TX_COMP_REQ: u32 = 1 << 28;
// `TxMetaDesc::len_ctrl` (`ena_eth_io_tx_meta_desc`).
/// Offset fields in `word2` are valid (and MSS high bits).
pub const TX_META_EXT_VALID: u32 = 1 << 14;
/// Extended metadata descriptor.
pub const TX_META_ETH_META_TYPE: u32 = 1 << 20;
/// Store the extended metadata in the queue cache.
pub const TX_META_STORE: u32 = 1 << 21;
// `TxDesc::meta_ctrl`.
pub const TX_L3_PROTO_IDX_MASK: u32 = 0xf;
pub const TX_DF: u32 = 1 << 4;
pub const TX_TSO_EN: u32 = 1 << 7;
pub const TX_L4_PROTO_IDX_SHIFT: u32 = 8;
pub const TX_L4_PROTO_IDX_MASK: u32 = 0x1f << 8;
pub const TX_L3_CSUM_EN: u32 = 1 << 13;
pub const TX_L4_CSUM_EN: u32 = 1 << 14;
pub const TX_ETHERNET_FCS_DIS: u32 = 1 << 15;
pub const TX_L4_CSUM_PARTIAL: u32 = 1 << 17;
pub const TX_REQ_ID_LO_SHIFT: u32 = 22;
pub const TX_REQ_ID_LO_MASK: u32 = 0x3ff << 22;
// `TxDesc::buff_addr_hi_hdr_sz`.
pub const TX_ADDR_HI_MASK: u32 = 0xffff;
pub const TX_HEADER_LENGTH_SHIFT: u32 = 24;
pub const TX_HEADER_LENGTH_MASK: u32 = 0xff << 24;

/// Transmit descriptor (`ena_eth_io_tx_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxDesc {
    pub len_ctrl: u32,
    pub meta_ctrl: u32,
    pub buff_addr_lo: u32,
    pub buff_addr_hi_hdr_sz: u32,
}
wire_struct!(TxDesc, 16);

impl TxDesc {
    /// Build a single-buffer descriptor. `req_id` is 16 bits; `phase` is the ring's current phase.
    #[must_use]
    pub const fn new(
        req_id: u16,
        len: u16,
        phys: u64,
        header_len: u8,
        first: bool,
        last: bool,
        comp_req: bool,
        phase: bool,
    ) -> Self {
        let req_id = req_id as u32;
        let mut len_ctrl = len as u32 | ((req_id >> 10) << TX_REQ_ID_HI_SHIFT) & TX_REQ_ID_HI_MASK;
        if phase {
            len_ctrl |= TX_PHASE;
        }
        if first {
            len_ctrl |= TX_FIRST;
        }
        if last {
            len_ctrl |= TX_LAST;
        }
        if comp_req {
            len_ctrl |= TX_COMP_REQ;
        }
        Self {
            len_ctrl,
            meta_ctrl: (req_id & 0x3ff) << TX_REQ_ID_LO_SHIFT,
            buff_addr_lo: phys as u32,
            buff_addr_hi_hdr_sz: ((phys >> 32) as u32 & TX_ADDR_HI_MASK)
                | ((header_len as u32) << TX_HEADER_LENGTH_SHIFT),
        }
    }

    /// Buffer length in bytes.
    #[must_use]
    pub const fn len(&self) -> u16 {
        (self.len_ctrl & TX_LEN_MASK) as u16
    }

    /// True if the buffer length is zero.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 16-bit request ID.
    #[must_use]
    pub const fn req_id(&self) -> u16 {
        let hi = (self.len_ctrl & TX_REQ_ID_HI_MASK) >> TX_REQ_ID_HI_SHIFT;
        let lo = (self.meta_ctrl & TX_REQ_ID_LO_MASK) >> TX_REQ_ID_LO_SHIFT;
        ((hi << 10) | lo) as u16
    }

    /// Buffer physical address.
    #[must_use]
    pub const fn addr(&self) -> u64 {
        self.buff_addr_lo as u64 | ((self.buff_addr_hi_hdr_sz & TX_ADDR_HI_MASK) as u64) << 32
    }

    /// Header length field (LLQ: bytes written to header memory).
    #[must_use]
    pub const fn header_len(&self) -> u8 {
        (self.buff_addr_hi_hdr_sz >> TX_HEADER_LENGTH_SHIFT) as u8
    }

    /// Phase bit.
    #[must_use]
    pub const fn phase(&self) -> bool {
        self.len_ctrl & TX_PHASE != 0
    }

    /// First-descriptor flag.
    #[must_use]
    pub const fn first(&self) -> bool {
        self.len_ctrl & TX_FIRST != 0
    }

    /// Last-descriptor flag.
    #[must_use]
    pub const fn last(&self) -> bool {
        self.len_ctrl & TX_LAST != 0
    }

    /// Completion requested.
    #[must_use]
    pub const fn comp_req(&self) -> bool {
        self.len_ctrl & TX_COMP_REQ != 0
    }

    /// True for a metadata descriptor.
    #[must_use]
    pub const fn is_meta(&self) -> bool {
        self.len_ctrl & TX_META_DESC != 0
    }
}

/// Transmit metadata descriptor (`ena_eth_io_tx_meta_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxMetaDesc {
    pub len_ctrl: u32,
    pub word1: u32,
    pub word2: u32,
    pub reserved: u32,
}
wire_struct!(TxMetaDesc, 16);

impl TxMetaDesc {
    /// The metadata descriptor `ena_com_create_meta` builds for a packet without offloads (MSS,
    /// header lengths and offsets all zero): extended, valid, stored, first in the transaction,
    /// carrying the ring phase. Linux sends one before every packet when `DISABLE_META_CACHING`
    /// is enabled.
    #[must_use]
    pub const fn new(phase: bool) -> Self {
        let mut len_ctrl =
            TX_META_DESC | TX_META_EXT_VALID | TX_META_ETH_META_TYPE | TX_META_STORE | TX_FIRST;
        if phase {
            len_ctrl |= TX_PHASE;
        }
        Self {
            len_ctrl,
            word1: 0,
            word2: 0,
            reserved: 0,
        }
    }

    /// True if the descriptor has the layout [`TxMetaDesc::new`] builds, with any phase.
    #[must_use]
    pub const fn is_plain_meta(&self) -> bool {
        self.len_ctrl & !TX_PHASE == Self::new(false).len_ctrl && self.word1 == 0 && self.word2 == 0
    }

    /// Phase bit.
    #[must_use]
    pub const fn phase(&self) -> bool {
        self.len_ctrl & TX_PHASE != 0
    }
}

/// Transmit completion (`ena_eth_io_tx_cdesc`). Bit 0 of `flags` is the phase.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxCdesc {
    pub req_id: u16,
    /// Zero on success.
    pub status: u8,
    pub flags: u8,
    pub sub_qid: u16,
    pub sq_head_idx: u16,
}
wire_struct!(TxCdesc, 8);

/// `TxCdesc::flags` phase bit.
pub const TX_CDESC_PHASE: u8 = 1 << 0;

// `RxDesc::ctrl`.
pub const RX_DESC_PHASE: u8 = 1 << 0;
pub const RX_DESC_FIRST: u8 = 1 << 2;
pub const RX_DESC_LAST: u8 = 1 << 3;
pub const RX_DESC_COMP_REQ: u8 = 1 << 4;
/// Reserved bit 5 must be one.
pub const RX_DESC_MBO: u8 = 1 << 5;

/// Receive descriptor (`ena_eth_io_rx_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RxDesc {
    /// Bytes; zero means 64 KiB.
    pub length: u16,
    pub reserved2: u8,
    pub ctrl: u8,
    pub req_id: u16,
    pub reserved6: u16,
    pub buff_addr_lo: u32,
    pub buff_addr_hi: u16,
    pub reserved16_w3: u16,
}
wire_struct!(RxDesc, 16);

impl RxDesc {
    /// Build a single-buffer receive descriptor.
    #[must_use]
    pub const fn new(req_id: u16, len: u16, phys: u64, phase: bool) -> Self {
        Self {
            length: len,
            reserved2: 0,
            ctrl: RX_DESC_FIRST | RX_DESC_LAST | RX_DESC_COMP_REQ | RX_DESC_MBO | phase as u8,
            req_id,
            reserved6: 0,
            buff_addr_lo: phys as u32,
            buff_addr_hi: (phys >> 32) as u16,
            reserved16_w3: 0,
        }
    }

    /// Buffer length in bytes (zero is 64 KiB).
    #[must_use]
    pub const fn buffer_len(&self) -> usize {
        if self.length == 0 {
            0x1_0000
        } else {
            self.length as usize
        }
    }

    /// Buffer physical address.
    #[must_use]
    pub const fn addr(&self) -> u64 {
        self.buff_addr_lo as u64 | (self.buff_addr_hi as u64) << 32
    }
}

// `RxCdescBase::status`.
pub const RX_CDESC_L3_PROTO_IDX_MASK: u32 = 0x1f;
pub const RX_CDESC_SRC_VLAN_CNT_SHIFT: u32 = 5;
pub const RX_CDESC_SRC_VLAN_CNT_MASK: u32 = 0x3 << 5;
pub const RX_CDESC_L4_PROTO_IDX_SHIFT: u32 = 8;
pub const RX_CDESC_L4_PROTO_IDX_MASK: u32 = 0x1f << 8;
pub const RX_CDESC_L3_CSUM_ERR: u32 = 1 << 13;
pub const RX_CDESC_L4_CSUM_ERR: u32 = 1 << 14;
pub const RX_CDESC_IPV4_FRAG: u32 = 1 << 15;
pub const RX_CDESC_L4_CSUM_CHECKED: u32 = 1 << 16;
pub const RX_CDESC_PHASE: u32 = 1 << 24;
pub const RX_CDESC_L3_CSUM2: u32 = 1 << 25;
pub const RX_CDESC_FIRST: u32 = 1 << 26;
pub const RX_CDESC_LAST: u32 = 1 << 27;
/// 0: metadata descriptor, 1: buffer descriptor was used.
pub const RX_CDESC_BUFFER: u32 = 1 << 30;

/// Receive completion, 4-word format (`ena_eth_io_rx_cdesc_base`). Parsing info is valid when `last`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RxCdescBase {
    pub status: u32,
    pub length: u16,
    pub req_id: u16,
    pub hash: u32,
    pub sub_qid: u16,
    pub offset: u8,
    pub reserved: u8,
}
wire_struct!(RxCdescBase, 16);

impl RxCdescBase {
    /// Phase bit.
    #[must_use]
    pub const fn phase(&self) -> bool {
        self.status & RX_CDESC_PHASE != 0
    }

    /// Last-descriptor flag.
    #[must_use]
    pub const fn last(&self) -> bool {
        self.status & RX_CDESC_LAST != 0
    }

    /// First-descriptor flag.
    #[must_use]
    pub const fn first(&self) -> bool {
        self.status & RX_CDESC_FIRST != 0
    }
}

/// Receive completion, 8-word format (`ena_eth_io_rx_cdesc_ext`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RxCdescExt {
    pub base: RxCdescBase,
    pub buff_addr_lo: u32,
    pub buff_addr_hi: u16,
    pub reserved16: u16,
    pub timestamp_low: u32,
    pub timestamp_high: u32,
}
wire_struct!(RxCdescExt, 32);

/// Interrupt control register layout (`ena_eth_io_intr_reg`).
pub const INTR_RX_DELAY_MASK: u32 = 0x7fff;
pub const INTR_TX_DELAY_SHIFT: u32 = 15;
pub const INTR_TX_DELAY_MASK: u32 = 0x7fff << 15;
pub const INTR_UNMASK: u32 = 1 << 30;
pub const INTR_NO_MODERATION_UPDATE: u32 = 1 << 31;
/// Encode the CQ interrupt unmask register (`ena_eth_io_intr_reg`). Delays are in device
/// moderation units and are truncated to their 15-bit fields.
#[must_use]
pub const fn intr_control(
    rx_delay: u32,
    tx_delay: u32,
    unmask: bool,
    no_moderation_update: bool,
) -> u32 {
    (rx_delay & INTR_RX_DELAY_MASK)
        | ((tx_delay << INTR_TX_DELAY_SHIFT) & INTR_TX_DELAY_MASK)
        | if unmask { INTR_UNMASK } else { 0 }
        | if no_moderation_update {
            INTR_NO_MODERATION_UPDATE
        } else {
            0
        }
}

/// Linux `ENA_INTR_INITIAL_RX_INTERVAL_USECS`.
pub const INTR_INITIAL_RX_USECS: u32 = 20;
/// Linux `ENA_INTR_INITIAL_TX_INTERVAL_USECS`.
pub const INTR_INITIAL_TX_USECS: u32 = 64;
/// The unmask register value Linux writes on its first unmask: the initial rx and tx intervals
/// in units of `resolution` microseconds (0 is treated as 1), moderation update included.
#[must_use]
pub const fn intr_control_linux_initial(resolution: u16) -> u32 {
    let res = if resolution == 0 {
        1
    } else {
        resolution as u32
    };
    intr_control(
        INTR_INITIAL_RX_USECS / res,
        INTR_INITIAL_TX_USECS / res,
        true,
        false,
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_initial_value_divides_by_resolution() {
        assert_eq!(
            intr_control_linux_initial(1),
            intr_control(20, 64, true, false)
        );
        assert_eq!(intr_control_linux_initial(0), intr_control_linux_initial(1));
        assert_eq!(
            intr_control_linux_initial(2),
            intr_control(10, 32, true, false)
        );
        assert_eq!(intr_control_linux_initial(1) & INTR_NO_MODERATION_UPDATE, 0);
    }
    #[test]
    fn intr_control_encodes_fields() {
        assert_eq!(intr_control(0, 0, true, true), 0xC000_0000);
        assert_eq!(intr_control(0, 0, false, false), 0);
        assert_eq!(intr_control(0x7fff, 0, false, false), 0x7fff);
        assert_eq!(intr_control(0, 0x7fff, false, false), 0x3fff_8000);
        assert_eq!(
            intr_control(0xffff_ffff, 0xffff_ffff, false, false),
            0x3fff_ffff
        );
        assert_eq!(intr_control(1, 2, true, false), 1 | (2 << 15) | (1 << 30));
    }
    #[test]
    fn tx_desc_fields_round_trip() {
        let d = TxDesc::new(
            0xabcd,
            1500,
            0x0000_7fff_dead_b000,
            42,
            true,
            true,
            true,
            true,
        );
        assert_eq!(d.req_id(), 0xabcd);
        assert_eq!(d.len(), 1500);
        assert_eq!(d.addr(), 0x0000_7fff_dead_b000);
        assert_eq!(d.header_len(), 42);
        assert!(d.first() && d.last() && d.comp_req() && d.phase() && !d.is_meta());
    }

    #[test]
    fn rx_desc_sets_must_be_one_bit() {
        let d = RxDesc::new(5, 2048, 0x1000, true);
        assert_eq!(d.ctrl & RX_DESC_MBO, RX_DESC_MBO);
        assert_eq!(d.addr(), 0x1000);
        assert_eq!(RxDesc::new(0, 0, 0, false).buffer_len(), 0x1_0000);
    }
}
