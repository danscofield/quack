//! BAR0 register map and PCI identifiers (`ena_regs_defs.h`, `ena_pci_id_tbl.h`).

/// Amazon PCI vendor ID.
pub const PCI_VENDOR_AMAZON: u16 = 0x1d0f;
/// ENA PCI device IDs (`ena_pci_id_tbl.h`).
pub const PCI_DEVICE_IDS: [u16; 5] = [
    0x0051, // PCI_DEV_ID_ENA_RESRV0
    0x0ec2, // PCI_DEV_ID_ENA_PF
    0x1ec2, // PCI_DEV_ID_ENA_LLQ_PF
    0xec20, // PCI_DEV_ID_ENA_VF
    0xec21, // PCI_DEV_ID_ENA_LLQ_VF
];

/// True if `(vendor, device)` identifies an ENA function.
#[must_use]
pub fn is_ena_device(vendor: u16, device: u16) -> bool {
    vendor == PCI_VENDOR_AMAZON && PCI_DEVICE_IDS.contains(&device)
}

/// BAR holding the register block.
pub const BAR_REGS: u8 = 0;
/// BAR holding LLQ device memory.
pub const BAR_LLQ: u8 = 2;

// Register offsets.
pub const VERSION_OFF: usize = 0x0;
pub const CONTROLLER_VERSION_OFF: usize = 0x4;
pub const CAPS_OFF: usize = 0x8;
pub const CAPS_EXT_OFF: usize = 0xc;
pub const AQ_BASE_LO_OFF: usize = 0x10;
pub const AQ_BASE_HI_OFF: usize = 0x14;
pub const AQ_CAPS_OFF: usize = 0x18;
pub const ACQ_BASE_LO_OFF: usize = 0x20;
pub const ACQ_BASE_HI_OFF: usize = 0x24;
pub const ACQ_CAPS_OFF: usize = 0x28;
pub const AQ_DB_OFF: usize = 0x2c;
pub const ACQ_TAIL_OFF: usize = 0x30;
pub const AENQ_CAPS_OFF: usize = 0x34;
pub const AENQ_BASE_LO_OFF: usize = 0x38;
pub const AENQ_BASE_HI_OFF: usize = 0x3c;
pub const AENQ_HEAD_DB_OFF: usize = 0x40;
pub const AENQ_TAIL_OFF: usize = 0x44;
pub const INTR_MASK_OFF: usize = 0x4c;
pub const DEV_CTL_OFF: usize = 0x54;
pub const DEV_STS_OFF: usize = 0x58;
pub const MMIO_REG_READ_OFF: usize = 0x5c;
pub const MMIO_RESP_LO_OFF: usize = 0x60;
pub const MMIO_RESP_HI_OFF: usize = 0x64;
pub const RSS_IND_ENTRY_UPDATE_OFF: usize = 0x68;
pub const PHC_DB_OFF: usize = 0x100;

// VERSION.
pub const VERSION_MINOR_MASK: u32 = 0xff;
pub const VERSION_MAJOR_SHIFT: u32 = 8;
pub const VERSION_MAJOR_MASK: u32 = 0xff00;

// CONTROLLER_VERSION.
pub const CONTROLLER_VERSION_SUBMINOR_MASK: u32 = 0xff;
pub const CONTROLLER_VERSION_MINOR_SHIFT: u32 = 8;
pub const CONTROLLER_VERSION_MINOR_MASK: u32 = 0xff00;
pub const CONTROLLER_VERSION_MAJOR_SHIFT: u32 = 16;
pub const CONTROLLER_VERSION_MAJOR_MASK: u32 = 0xff_0000;
pub const CONTROLLER_VERSION_IMPL_ID_SHIFT: u32 = 24;
pub const CONTROLLER_VERSION_IMPL_ID_MASK: u32 = 0xff00_0000;

// CAPS.
pub const CAPS_CONTIGUOUS_QUEUE_REQUIRED_MASK: u32 = 0x1;
/// Reset timeout in units of 100 ms. Zero means the device does not advertise one.
pub const CAPS_RESET_TIMEOUT_SHIFT: u32 = 1;
pub const CAPS_RESET_TIMEOUT_MASK: u32 = 0x3e;
pub const CAPS_DMA_ADDR_WIDTH_SHIFT: u32 = 8;
pub const CAPS_DMA_ADDR_WIDTH_MASK: u32 = 0xff00;
/// Admin command timeout in units of 100 ms.
pub const CAPS_ADMIN_CMD_TO_SHIFT: u32 = 16;
pub const CAPS_ADMIN_CMD_TO_MASK: u32 = 0xf_0000;

// AQ_CAPS / ACQ_CAPS / AENQ_CAPS: depth in entries (low 16), entry size in bytes (high 16).
pub const QUEUE_CAPS_DEPTH_MASK: u32 = 0xffff;
pub const QUEUE_CAPS_ENTRY_SIZE_SHIFT: u32 = 16;
pub const QUEUE_CAPS_ENTRY_SIZE_MASK: u32 = 0xffff_0000;

// DEV_CTL.
pub const DEV_CTL_DEV_RESET_MASK: u32 = 0x1;
pub const DEV_CTL_AQ_RESTART_MASK: u32 = 0x2;
pub const DEV_CTL_QUIESCENT_MASK: u32 = 0x4;
pub const DEV_CTL_IO_RESUME_MASK: u32 = 0x8;
pub const DEV_CTL_RESET_REASON_EXT_SHIFT: u32 = 24;
pub const DEV_CTL_RESET_REASON_EXT_MASK: u32 = 0x0f00_0000;
pub const DEV_CTL_RESET_REASON_SHIFT: u32 = 28;
pub const DEV_CTL_RESET_REASON_MASK: u32 = 0xf000_0000;

// DEV_STS.
pub const DEV_STS_READY_MASK: u32 = 0x1;
pub const DEV_STS_AQ_RESTART_IN_PROGRESS_MASK: u32 = 0x2;
pub const DEV_STS_AQ_RESTART_FINISHED_MASK: u32 = 0x4;
pub const DEV_STS_RESET_IN_PROGRESS_MASK: u32 = 0x8;
pub const DEV_STS_RESET_FINISHED_MASK: u32 = 0x10;
pub const DEV_STS_FATAL_ERROR_MASK: u32 = 0x20;
pub const DEV_STS_QUIESCENT_STATE_IN_PROGRESS_MASK: u32 = 0x40;
pub const DEV_STS_QUIESCENT_STATE_ACHIEVED_MASK: u32 = 0x80;

// MMIO_REG_READ (readless read request).
pub const MMIO_REG_READ_REQ_ID_MASK: u32 = 0xffff;
pub const MMIO_REG_READ_REG_OFF_SHIFT: u32 = 16;
pub const MMIO_REG_READ_REG_OFF_MASK: u32 = 0xffff_0000;

// RSS_IND_ENTRY_UPDATE.
pub const RSS_IND_ENTRY_UPDATE_INDEX_MASK: u32 = 0xffff;
pub const RSS_IND_ENTRY_UPDATE_CQ_IDX_SHIFT: u32 = 16;
pub const RSS_IND_ENTRY_UPDATE_CQ_IDX_MASK: u32 = 0xffff_0000;

/// Reset reasons written to `DEV_CTL.reset_reason` (`ena_regs_reset_reason_types`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResetReason {
    Normal = 0,
    KeepAliveTimeout = 1,
    AdminTimeout = 2,
    MissTxCompletion = 3,
    InvalidRxReqId = 4,
    InvalidTxReqId = 5,
    TooManyRxDescs = 6,
    InitError = 7,
    DriverInvalidState = 8,
    OsTrigger = 9,
    OsNetdevWatchdog = 10,
    Shutdown = 11,
    UserTrigger = 12,
    Generic = 13,
    MissInterrupt = 14,
    SuspectedPollStarvation = 15,
    RxDescriptorMalformed = 16,
    TxDescriptorMalformed = 17,
    MissingAdminInterrupt = 18,
    DeviceRequest = 19,
    MissFirstInterrupt = 20,
}

/// Decoded `CAPS` register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Reset timeout in 100 ms units (0 = not advertised).
    pub reset_timeout_100ms: u32,
    /// Device DMA address width in bits.
    pub dma_addr_width: u32,
    /// Admin command timeout in 100 ms units (0 = not advertised).
    pub admin_cmd_timeout_100ms: u32,
    /// Queues must be physically contiguous.
    pub contiguous_queue_required: bool,
}

impl Caps {
    /// Decode a raw `CAPS` value.
    #[must_use]
    pub const fn decode(raw: u32) -> Self {
        Self {
            reset_timeout_100ms: (raw & CAPS_RESET_TIMEOUT_MASK) >> CAPS_RESET_TIMEOUT_SHIFT,
            dma_addr_width: (raw & CAPS_DMA_ADDR_WIDTH_MASK) >> CAPS_DMA_ADDR_WIDTH_SHIFT,
            admin_cmd_timeout_100ms: (raw & CAPS_ADMIN_CMD_TO_MASK) >> CAPS_ADMIN_CMD_TO_SHIFT,
            contiguous_queue_required: raw & CAPS_CONTIGUOUS_QUEUE_REQUIRED_MASK != 0,
        }
    }

    /// Encode to a raw `CAPS` value.
    #[must_use]
    pub const fn encode(self) -> u32 {
        (self.reset_timeout_100ms << CAPS_RESET_TIMEOUT_SHIFT & CAPS_RESET_TIMEOUT_MASK)
            | (self.dma_addr_width << CAPS_DMA_ADDR_WIDTH_SHIFT & CAPS_DMA_ADDR_WIDTH_MASK)
            | (self.admin_cmd_timeout_100ms << CAPS_ADMIN_CMD_TO_SHIFT & CAPS_ADMIN_CMD_TO_MASK)
            | (self.contiguous_queue_required as u32)
    }
}

/// Encode `AQ_CAPS`, `ACQ_CAPS` or `AENQ_CAPS`.
#[must_use]
pub const fn queue_caps(depth: u16, entry_size: u16) -> u32 {
    depth as u32 | ((entry_size as u32) << QUEUE_CAPS_ENTRY_SIZE_SHIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pci_ids() {
        assert!(is_ena_device(0x1d0f, 0xec20));
        assert!(is_ena_device(0x1d0f, 0x0ec2));
        assert!(!is_ena_device(0x1d0f, 0x1234));
        assert!(!is_ena_device(0x8086, 0xec20));
    }

    #[test]
    fn caps_round_trip() {
        let c = Caps {
            reset_timeout_100ms: 3,
            dma_addr_width: 48,
            admin_cmd_timeout_100ms: 5,
            contiguous_queue_required: false,
        };
        assert_eq!(Caps::decode(c.encode()), c);
    }
}
