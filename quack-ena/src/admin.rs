//! Admin queue commands, completions and feature descriptors (`ena_admin_defs.h`).
//!
//! Field names follow the C headers. Admin queue entries are 64 bytes; each command or
//! response structure below is a prefix of an entry (see [`AqEntry`] and [`AcqEntry`]).

use crate::wire::{Wire, wire_struct};

pub const AQ_ENTRY_SIZE: usize = 64;
pub const ACQ_ENTRY_SIZE: usize = 64;
pub const AENQ_ENTRY_SIZE: usize = 64;

/// Admin queue opcodes (`ena_admin_aq_opcode`).
pub mod opcode {
    pub const CREATE_SQ: u8 = 1;
    pub const DESTROY_SQ: u8 = 2;
    pub const CREATE_CQ: u8 = 3;
    pub const DESTROY_CQ: u8 = 4;
    pub const GET_FEATURE: u8 = 8;
    pub const SET_FEATURE: u8 = 9;
    pub const GET_STATS: u8 = 11;
}

/// Completion status codes (`ena_admin_aq_completion_status`).
pub mod status {
    pub const SUCCESS: u8 = 0;
    pub const RESOURCE_ALLOCATION_FAILURE: u8 = 1;
    pub const BAD_OPCODE: u8 = 2;
    pub const UNSUPPORTED_OPCODE: u8 = 3;
    pub const MALFORMED_REQUEST: u8 = 4;
    /// Additional status is in `extended_status`.
    pub const ILLEGAL_PARAMETER: u8 = 5;
    pub const UNKNOWN_ERROR: u8 = 6;
    pub const RESOURCE_BUSY: u8 = 7;
}

/// Feature IDs (`ena_admin_aq_feature_id`).
pub mod feature {
    pub const DEVICE_ATTRIBUTES: u8 = 1;
    pub const MAX_QUEUES_NUM: u8 = 2;
    pub const HW_HINTS: u8 = 3;
    pub const LLQ: u8 = 4;
    pub const EXTRA_PROPERTIES_STRINGS: u8 = 5;
    pub const EXTRA_PROPERTIES_FLAGS: u8 = 6;
    pub const MAX_QUEUES_EXT: u8 = 7;
    pub const FRAG_BYPASS: u8 = 8;
    pub const RSS_HASH_FUNCTION: u8 = 10;
    pub const STATELESS_OFFLOAD_CONFIG: u8 = 11;
    pub const RSS_INDIRECTION_TABLE_CONFIG: u8 = 12;
    pub const MTU: u8 = 14;
    pub const RSS_HASH_INPUT: u8 = 18;
    pub const INTERRUPT_MODERATION: u8 = 20;
    pub const AENQ_CONFIG: u8 = 26;
    pub const LINK_CONFIG: u8 = 27;
    pub const HOST_ATTR_CONFIG: u8 = 28;
    pub const PHC_CONFIG: u8 = 29;
    pub const FLOW_STEERING_CONFIG: u8 = 30;
    pub const HW_TIMESTAMP: u8 = 31;
}

/// `GET_FEATURE` / `SET_FEATURE` `select` field values.
pub const FEAT_SELECT_CURRENT: u8 = 0x1;
pub const FEAT_SELECT_DEFAULT: u8 = 0x3;

/// LLQ feature versions (`ena_admin_llq_feature_version`).
pub const LLQ_FEATURE_VERSION_0_LEGACY: u8 = 0;
pub const LLQ_FEATURE_VERSION_1: u8 = 1;
pub const LLQ_FEATURE_VERSION_2: u8 = 2;

/// Placement policies (`ena_admin_placement_policy_type`), `create_sq.sq_caps_2[3:0]`.
pub const PLACEMENT_POLICY_HOST: u8 = 1;
pub const PLACEMENT_POLICY_HOST_LLQ: u8 = 2;
pub const PLACEMENT_POLICY_DEVICE_LLQ: u8 = 3;

/// LLQ mode bits (`ena_admin_llq_mode_bit`) in `supported_modes` / `recommended_modes`.
pub const LLQ_MODE_HOST_LLQ_BIT: u8 = 1 << 0;
pub const LLQ_MODE_DEVICE_LLQ_BIT: u8 = 1 << 1;

/// Completion policies (`ena_admin_completion_policy_type`), `create_sq.sq_caps_2[6:4]`.
pub const COMPLETION_POLICY_DESC: u8 = 0;
pub const COMPLETION_POLICY_DESC_ON_DEMAND: u8 = 1;
pub const COMPLETION_POLICY_HEAD_ON_DEMAND: u8 = 2;
pub const COMPLETION_POLICY_HEAD: u8 = 3;

/// LLQ header locations (`ena_admin_llq_header_location`), used as bitmask values.
pub const LLQ_INLINE_HEADER: u16 = 1;
pub const LLQ_HEADER_RING: u16 = 2;
/// LLQ ring entry sizes (`ena_admin_llq_ring_entry_size`), used as bitmask values.
pub const LLQ_ENTRY_SIZE_128B: u16 = 1;
pub const LLQ_ENTRY_SIZE_192B: u16 = 2;
pub const LLQ_ENTRY_SIZE_256B: u16 = 4;
/// LLQ descriptors before header (`ena_admin_llq_num_descs_before_header`), bitmask values.
pub const LLQ_NUM_DESCS_BEFORE_HEADER_0: u16 = 0;
pub const LLQ_NUM_DESCS_BEFORE_HEADER_1: u16 = 1;
pub const LLQ_NUM_DESCS_BEFORE_HEADER_2: u16 = 2;
pub const LLQ_NUM_DESCS_BEFORE_HEADER_4: u16 = 4;
pub const LLQ_NUM_DESCS_BEFORE_HEADER_8: u16 = 8;
/// LLQ descriptor stride control (`ena_admin_llq_stride_ctrl`), bitmask values.
/// `ena_admin_accel_mode_feat` as flag bits of `accel_mode` (supported on GET, enabled on SET):
/// every packet carries a metadata descriptor / at most one burst of bytes between doorbells.
pub const LLQ_ACCEL_DISABLE_META_CACHING: u16 = 1 << 0;
pub const LLQ_ACCEL_LIMIT_TX_BURST: u16 = 1 << 1;
pub const LLQ_SINGLE_DESC_PER_ENTRY: u16 = 1;
pub const LLQ_MULTIPLE_DESCS_PER_ENTRY: u16 = 2;

/// SQ direction (`ena_admin_sq_direction`), stored in `sq_identity[7:5]`.
/// `ena_admin_os_type` values for `HostInfo::os_type`.
pub const OS_TYPE_LINUX: u32 = 1;
pub const OS_TYPE_DPDK: u32 = 3;
pub const OS_TYPE_GROUPS_NUM: u32 = 6;
/// `HostInfo::driver_supported_features` bits (`ENA_ADMIN_HOST_INFO_*_MASK`).
pub const HOST_INFO_RX_OFFSET: u32 = 1 << 1;
pub const HOST_INFO_INTERRUPT_MODERATION: u32 = 1 << 2;
pub const HOST_INFO_RX_BUF_MIRRORING: u32 = 1 << 3;
pub const HOST_INFO_RSS_CONFIGURABLE_FUNCTION_KEY: u32 = 1 << 4;
pub const HOST_INFO_RX_PAGE_REUSE: u32 = 1 << 6;
pub const HOST_INFO_TX_IPV6_CSUM_OFFLOAD: u32 = 1 << 7;
pub const HOST_INFO_PHC: u32 = 1 << 8;
pub const HOST_INFO_DEBUG_AREA_EXT: u32 = 1 << 9;
/// `driver_supported_features` the Linux 3.0.0 driver declares (`ena_config_host_info`), 0x3de,
/// sent by quack as its default host info. A declared bit tells the device the host copes with
/// the capability if the device uses it; none of them makes quack do anything extra:
/// - `RX_OFFSET`: honoured, the rx path reads the completion's buffer offset.
/// - `RSS_CONFIGURABLE_FUNCTION_KEY`: honoured, `configure_rss_hash` programs function and key.
/// - `INTERRUPT_MODERATION`: quack never reads or sets `INTERRUPT_MODERATION` (feature 20, which
///   c7g advertises once this bit is declared) and writes no CQ interrupt unmask register, so the
///   device never moderates anything quack would see. Completions are polled by phase bit.
/// - `RX_BUF_MIRRORING`, `RX_PAGE_REUSE`: Linux rx buffer management hints. They have no admin
///   command in the 3.0.0 sources (nothing but the declaration), and quack posts plain rx
///   buffers either way.
/// - `TX_IPV6_CSUM_OFFLOAD`: only matters when a tx metadata descriptor requests checksum
///   offload. Quack sends no offload requests (the LLQ meta descriptor is plain).
/// - `PHC`: enables the `PHC_CONFIG` feature and PHC register block. Quack never configures it.
/// - `DEBUG_AREA_EXT`: only matters with a host debug area; quack registers none
///   (`debug_ba` 0, size 0).
pub const HOST_INFO_FEATURES_LINUX: u32 = HOST_INFO_RX_OFFSET
    | HOST_INFO_INTERRUPT_MODERATION
    | HOST_INFO_RX_BUF_MIRRORING
    | HOST_INFO_RSS_CONFIGURABLE_FUNCTION_KEY
    | HOST_INFO_RX_PAGE_REUSE
    | HOST_INFO_TX_IPV6_CSUM_OFFLOAD
    | HOST_INFO_PHC
    | HOST_INFO_DEBUG_AREA_EXT;

pub const SQ_DIRECTION_TX: u8 = 1;
pub const SQ_DIRECTION_RX: u8 = 2;
pub const SQ_DIRECTION_SHIFT: u8 = 5;

/// RSS hash functions (`ena_admin_hash_functions`), enum values. In `supported_func` and
/// `selected_func` function `f` is bit `f` (Linux `BIT(rss->hash_func)` and `1 << rss->hash_func`).
pub const HASH_TOEPLITZ: u32 = 1;
pub const HASH_CRC32: u32 = 2;
/// Size of `ena_admin_feature_rss_flow_hash_control`, the key buffer of the hash function feature:
/// `key_parts`, a reserved word and ten key words.
pub const RSS_HASH_KEY_LEN: usize = 48;
pub const RSS_FEATURE_VERSION_1: u8 = 1;
/// Number of 32-bit parts in the RSS key.
pub const RSS_KEY_PARTS: usize = 10;

/// AENQ groups (`ena_admin_aenq_group`).
pub mod aenq_group {
    pub const LINK_CHANGE: u16 = 0;
    pub const FATAL_ERROR: u16 = 1;
    pub const WARNING: u16 = 2;
    pub const NOTIFICATION: u16 = 3;
    pub const KEEP_ALIVE: u16 = 4;
    pub const REFRESH_CAPABILITIES: u16 = 5;
    pub const CONF_NOTIFICATIONS: u16 = 6;
    pub const DEVICE_REQUEST_RESET: u16 = 7;
}

/// Device capability IDs (`ena_admin_aq_caps_id`) in `device_attr.capabilities`.
pub const CAPS_ENI_STATS: u32 = 0;
pub const CAPS_ENA_SRD_INFO: u32 = 1;
pub const CAPS_CUSTOMER_METRICS: u32 = 2;
pub const CAPS_EXTENDED_RESET_REASONS: u32 = 3;
pub const CAPS_CDESC_MBZ: u32 = 4;

// Flag bits in `AqCommonDesc::flags`.
pub const AQ_FLAG_PHASE: u8 = 1 << 0;
/// Not set by Linux, FreeBSD or DPDK on any feature command; use only `AQ_FLAG_CTRL_DATA_INDIRECT`.
pub const AQ_FLAG_CTRL_DATA: u8 = 1 << 1;
pub const AQ_FLAG_CTRL_DATA_INDIRECT: u8 = 1 << 2;
/// `AqCommonDesc::command_id` is 12 bits.
pub const COMMAND_ID_MASK: u16 = 0x0fff;
/// Phase bit in `AcqCommonDesc::flags` and `AenqCommonDesc::flags`.
pub const ACQ_FLAG_PHASE: u8 = 1 << 0;

// `create_cq` capability bits.
pub const CQ_CAPS_1_INTERRUPT_MODE_ENABLED: u8 = 1 << 5;
pub const CQ_CAPS_2_ENTRY_SIZE_WORDS_MASK: u8 = 0x1f;
// `create_sq` capability bits.
pub const SQ_CAPS_2_PLACEMENT_MASK: u8 = 0x0f;
pub const SQ_CAPS_2_COMPLETION_POLICY_SHIFT: u8 = 4;
pub const SQ_CAPS_2_COMPLETION_POLICY_MASK: u8 = 0x70;
pub const SQ_CAPS_3_IS_PHYSICALLY_CONTIGUOUS: u8 = 1 << 0;

/// 48-bit DMA address split as the device expects (`ena_common_mem_addr`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemAddr {
    pub mem_addr_low: u32,
    pub mem_addr_high: u16,
    /// Must be zero.
    pub reserved16: u16,
}
wire_struct!(MemAddr, 8);

impl MemAddr {
    /// Split a physical address. Bits above 47 are dropped; the device DMA width is at most 48.
    #[must_use]
    pub const fn new(phys: u64) -> Self {
        Self {
            mem_addr_low: phys as u32,
            mem_addr_high: ((phys >> 32) & 0xffff) as u16,
            reserved16: 0,
        }
    }

    /// Joined physical address.
    #[must_use]
    pub const fn phys(self) -> u64 {
        self.mem_addr_low as u64 | (self.mem_addr_high as u64) << 32
    }
}

/// First four bytes of every admin command (`ena_admin_aq_common_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AqCommonDesc {
    /// Bits 11:0 command ID.
    pub command_id: u16,
    pub opcode: u8,
    /// Bit 0 phase, bit 1 `ctrl_data`, bit 2 `ctrl_data_indirect`.
    pub flags: u8,
}
wire_struct!(AqCommonDesc, 4);

/// Control buffer pointer (`ena_admin_ctrl_buff_info`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CtrlBuffInfo {
    pub length: u32,
    pub address: MemAddr,
}
wire_struct!(CtrlBuffInfo, 12);

/// SQ reference used by `DESTROY_SQ` (`ena_admin_sq`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SqRef {
    pub sq_idx: u16,
    /// Bits 7:5 direction.
    pub sq_identity: u8,
    pub reserved1: u8,
}
wire_struct!(SqRef, 4);

/// Completion header (`ena_admin_acq_common_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AcqCommonDesc {
    /// Bits 11:0 command ID of the matching command.
    pub command: u16,
    pub status: u8,
    /// Bit 0 phase.
    pub flags: u8,
    pub extended_status: u16,
    /// Number of AQ entries the device has consumed (wrapping).
    pub sq_head_indx: u16,
}
wire_struct!(AcqCommonDesc, 8);

/// `CREATE_SQ` command (`ena_admin_aq_create_sq_cmd`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreateSqCmd {
    pub aq_common_descriptor: AqCommonDesc,
    /// Bits 7:5 direction.
    pub sq_identity: u8,
    pub reserved8_w1: u8,
    /// Bits 3:0 placement policy, bits 6:4 completion policy.
    pub sq_caps_2: u8,
    /// Bit 0 physically contiguous.
    pub sq_caps_3: u8,
    pub cq_idx: u16,
    pub sq_depth: u16,
    pub sq_ba: MemAddr,
    pub sq_head_writeback: MemAddr,
    pub reserved0_w7: u32,
    pub reserved0_w8: u32,
}
wire_struct!(CreateSqCmd, 36);

/// `CREATE_SQ` response body, after [`AcqCommonDesc`] (`ena_admin_acq_create_sq_resp_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreateSqResp {
    pub sq_idx: u16,
    pub reserved: u16,
    /// Doorbell offset in BAR0.
    pub sq_doorbell_offset: u32,
    /// LLQ ring offset in BAR2.
    pub llq_descriptors_offset: u32,
    /// LLQ header memory offset in BAR2.
    pub llq_headers_offset: u32,
}
wire_struct!(CreateSqResp, 16);

/// `DESTROY_SQ` command (`ena_admin_aq_destroy_sq_cmd`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DestroySqCmd {
    pub aq_common_descriptor: AqCommonDesc,
    pub sq: SqRef,
}
wire_struct!(DestroySqCmd, 8);

/// `CREATE_CQ` command (`ena_admin_aq_create_cq_cmd`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreateCqCmd {
    pub aq_common_descriptor: AqCommonDesc,
    /// Bit 5 interrupt mode enabled.
    pub cq_caps_1: u8,
    /// Bits 4:0 entry size in 32-bit words (4 or 8).
    pub cq_caps_2: u8,
    /// Entries, power of two.
    pub cq_depth: u16,
    pub msix_vector: u32,
    pub cq_ba: MemAddr,
}
wire_struct!(CreateCqCmd, 20);

/// `CREATE_CQ` response body (`ena_admin_acq_create_cq_resp_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreateCqResp {
    pub cq_idx: u16,
    pub cq_actual_depth: u16,
    pub numa_node_register_offset: u32,
    pub cq_head_db_register_offset: u32,
    pub cq_interrupt_unmask_register_offset: u32,
}
wire_struct!(CreateCqResp, 16);

/// `DESTROY_CQ` command (`ena_admin_aq_destroy_cq_cmd`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DestroyCqCmd {
    pub aq_common_descriptor: AqCommonDesc,
    pub cq_idx: u16,
    pub reserved1: u16,
}
wire_struct!(DestroyCqCmd, 8);

/// `select`, `feature_id`, `feature_version` (`ena_admin_get_set_feature_common_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeatCommon {
    /// Bits 1:0 select.
    pub flags: u8,
    pub feature_id: u8,
    pub feature_version: u8,
    pub reserved8: u8,
}
wire_struct!(FeatCommon, 4);

/// Header shared by `GET_FEATURE` and `SET_FEATURE`. A feature payload (for `SET_FEATURE`)
/// follows at [`FEAT_PAYLOAD_OFFSET`] within the 64-byte entry.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeatCmdHeader {
    pub aq_common_descriptor: AqCommonDesc,
    pub control_buffer: CtrlBuffInfo,
    pub feat_common: FeatCommon,
}
wire_struct!(FeatCmdHeader, 20);

/// Byte offset of the feature payload in a `SET_FEATURE` entry.
pub const FEAT_PAYLOAD_OFFSET: usize = FeatCmdHeader::SIZE;
/// Byte offset of the response body in an ACQ entry.
pub const ACQ_PAYLOAD_OFFSET: usize = AcqCommonDesc::SIZE;

/// `DEVICE_ATTRIBUTES` feature (`ena_admin_device_attr_feature_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceAttr {
    pub impl_id: u32,
    pub device_version: u32,
    /// Bitmap of supported feature IDs.
    pub supported_features: u32,
    /// Bitmap of `CAPS_*` IDs.
    pub capabilities: u32,
    pub phys_addr_width: u32,
    pub virt_addr_width: u32,
    pub mac_addr: [u8; 6],
    pub flow_steering_max_entries: u16,
    pub max_mtu: u32,
}
wire_struct!(DeviceAttr, 36);

/// `MAX_QUEUES_NUM` feature (`ena_admin_queue_feature_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueFeature {
    pub max_sq_num: u32,
    pub max_sq_depth: u32,
    pub max_cq_num: u32,
    pub max_cq_depth: u32,
    pub max_legacy_llq_num: u32,
    pub max_legacy_llq_depth: u32,
    pub max_header_size: u32,
    pub max_packet_tx_descs: u16,
    pub max_packet_rx_descs: u16,
}
wire_struct!(QueueFeature, 32);

/// `MAX_QUEUES_EXT` feature (`ena_admin_queue_ext_feature_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueExtFeature {
    pub version: u8,
    pub reserved1: [u8; 3],
    pub max_tx_sq_num: u32,
    pub max_tx_cq_num: u32,
    pub max_rx_sq_num: u32,
    pub max_rx_cq_num: u32,
    pub max_tx_sq_depth: u32,
    pub max_tx_cq_depth: u32,
    pub max_rx_sq_depth: u32,
    pub max_rx_cq_depth: u32,
    pub max_tx_header_size: u32,
    pub max_per_packet_tx_descs: u16,
    pub max_per_packet_rx_descs: u16,
}
wire_struct!(QueueExtFeature, 44);

/// `LLQ` feature (`ena_admin_feature_llq_desc`). The `*_supported` fields are bitmasks whose
/// bit values are the enum values from the `LLQ_*` constants.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlqDesc {
    pub max_llq_num: u32,
    /// Max LLQ depth for device LLQ (push) mode, in entries.
    pub dev_llq_max_depth: u32,
    pub header_location_ctrl_supported: u16,
    pub header_location_ctrl_enabled: u16,
    pub entry_size_ctrl_supported: u16,
    pub entry_size_ctrl_enabled: u16,
    pub desc_num_before_header_supported: u16,
    pub desc_num_before_header_enabled: u16,
    pub descriptors_stride_ctrl_supported: u16,
    pub descriptors_stride_ctrl_enabled: u16,
    pub feature_version: u8,
    /// Entry size recommended by the device (`LLQ_ENTRY_SIZE_*`), GET only.
    pub entry_size_recommended: u8,
    pub dev_llq_max_wide_llq_depth: u16,
    /// `ena_admin_accel_mode_req`: two raw words (get or set view).
    pub accel_mode: [u32; 2],
    /// `LLQ_MODE_*` bits the device supports.
    pub supported_modes: u8,
    /// `LLQ_MODE_*` bits the device recommends.
    pub recommended_modes: u8,
    pub host_llq_max_depth: u16,
    pub host_llq_max_wide_llq_depth: u16,
    pub reserved: u16,
}
wire_struct!(LlqDesc, 44);

/// `SET_FEATURE(MTU)` payload (`ena_admin_set_feature_mtu_desc`), excludes L2.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MtuDesc {
    pub mtu: u32,
}
wire_struct!(MtuDesc, 4);

/// `GET_FEATURE(INTERRUPT_MODERATION)` payload (`ena_admin_feature_intr_moder_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IntrModerDesc {
    /// Microseconds per unit of the delay fields of the CQ unmask register. 0 means 1.
    pub intr_delay_resolution: u16,
    pub reserved: u16,
}
wire_struct!(IntrModerDesc, 4);

/// `SET_FEATURE(HOST_ATTR_CONFIG)` payload (`ena_admin_set_feature_host_attr_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostAttrDesc {
    /// 4 KiB physically contiguous [`HostInfo`] page.
    pub os_info_ba: MemAddr,
    pub debug_ba: MemAddr,
    pub debug_area_size: u32,
}
wire_struct!(HostAttrDesc, 20);

/// `AENQ_CONFIG` feature (`ena_admin_feature_aenq_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AenqFeatureDesc {
    pub supported_groups: u32,
    pub enabled_groups: u32,
}
wire_struct!(AenqFeatureDesc, 8);

/// Protocol slots of the RSS hash control buffer (`ena_admin_flow_hash_proto`).
pub mod rss_proto {
    pub const TCP4: usize = 0;
    pub const UDP4: usize = 1;
    pub const TCP6: usize = 2;
    pub const UDP6: usize = 3;
    pub const IP4: usize = 4;
    pub const IP6: usize = 5;
    pub const IP4_FRAG: usize = 6;
    pub const NOT_IP: usize = 7;
    /// Slots in each array of the control buffer (`ENA_ADMIN_RSS_PROTO_NUM`).
    pub const NUM: usize = 16;
}
/// Header fields that feed the RSS hash (`ena_admin_flow_hash_fields`).
pub mod rss_field {
    pub const L2_DA: u16 = 1 << 0;
    pub const L2_SA: u16 = 1 << 1;
    pub const L3_DA: u16 = 1 << 2;
    pub const L3_SA: u16 = 1 << 3;
    pub const L4_DP: u16 = 1 << 4;
    pub const L4_SP: u16 = 1 << 5;
}
/// Bytes of the `RSS_HASH_INPUT` control buffer (`ena_admin_feature_rss_hash_control`): four
/// arrays (supported, selected, two reserved) of [`rss_proto::NUM`] 4-byte entries.
pub const RSS_HASH_CTRL_LEN: usize = 4 * rss_proto::NUM * 4;
/// `ena_admin_feature_rss_flow_hash_input`: swap L3 addresses if DA < SA.
pub const RSS_INPUT_L3_SORT: u16 = 1 << 1;
/// `ena_admin_feature_rss_flow_hash_input`: swap L4 ports if DP < SP.
pub const RSS_INPUT_L4_SORT: u16 = 1 << 2;

/// `RSS_HASH_INPUT` feature payload (`ena_admin_feature_rss_flow_hash_input`). The per-protocol
/// fields travel in the control buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RssHashInput {
    pub supported_input_sort: u16,
    pub enabled_input_sort: u16,
}
wire_struct!(RssHashInput, 4);

/// `RSS_HASH_FUNCTION` feature (`ena_admin_feature_rss_flow_hash_function`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RssHashFunction {
    /// Bitmask: bit `HASH_*` is set for each supported function.
    pub supported_func: u32,
    /// Bitmask: `1 << HASH_*` for the selected function.
    pub selected_func: u32,
    pub init_val: u32,
}
wire_struct!(RssHashFunction, 12);

/// One indirection table entry (`ena_admin_rss_ind_table_entry`). Sent in the control buffer.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RssIndTableEntry {
    pub cq_idx: u16,
    pub reserved: u16,
}
wire_struct!(RssIndTableEntry, 4);

/// `RSS_INDIRECTION_TABLE_CONFIG` feature (`ena_admin_feature_rss_ind_table`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RssIndTable {
    /// Minimum table size is `2^min_size`.
    pub min_size: u16,
    pub max_size: u16,
    /// Current size is `2^size`.
    pub size: u16,
    /// Bit 0: device supports single-entry update.
    pub flags: u8,
    pub reserved: u8,
    /// `0xFFFF_FFFF` means invalid.
    pub inline_index: u32,
    pub inline_entry: RssIndTableEntry,
}
wire_struct!(RssIndTable, 16);

/// Host information page (`ena_admin_host_info`), 4 KiB buffer whose prefix is this struct.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HostInfo {
    pub os_type: u32,
    pub os_dist_str: [u8; 128],
    pub os_dist: u32,
    pub kernel_ver_str: [u8; 32],
    pub kernel_ver: u32,
    /// Bits 7:0 major, 15:8 minor, 23:16 sub-minor, 31:24 module type.
    pub driver_version: u32,
    pub supported_network_features: [u32; 2],
    pub ena_spec_version: u16,
    /// Bits 2:0 function, 7:3 device, 15:8 bus.
    pub bdf: u16,
    pub num_cpus: u16,
    pub reserved: u16,
    pub driver_supported_features: u32,
}
wire_struct!(HostInfo, 196);

/// AENQ entry header (`ena_admin_aenq_common_desc`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AenqCommonDesc {
    pub group: u16,
    pub syndrome: u16,
    /// Bit 0 phase.
    pub flags: u8,
    pub reserved1: [u8; 3],
    pub timestamp_low: u32,
    pub timestamp_high: u32,
}
wire_struct!(AenqCommonDesc, 16);

/// Readless MMIO response (`ena_admin_ena_mmio_req_read_less_resp`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MmioReadLessResp {
    pub req_id: u16,
    pub reg_off: u16,
    pub reg_val: u32,
}
wire_struct!(MmioReadLessResp, 8);

/// A 64-byte admin submission entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AqEntry(pub [u8; AQ_ENTRY_SIZE]);

impl AqEntry {
    /// Build an entry from a command structure. Unused bytes are zero.
    #[must_use]
    pub fn new<T: Wire>(cmd: &T) -> Self {
        const { assert!(T::SIZE <= AQ_ENTRY_SIZE) };
        let mut e = Self([0; AQ_ENTRY_SIZE]);
        cmd.write_to(&mut e.0);
        e
    }

    /// Overlay a feature payload at [`FEAT_PAYLOAD_OFFSET`].
    #[must_use]
    pub fn with_feature_payload<T: Wire>(mut self, payload: &T) -> Self {
        payload.write_to(&mut self.0[FEAT_PAYLOAD_OFFSET..]);
        self
    }

    /// Decode the leading command structure.
    #[must_use]
    pub fn parse<T: Wire>(&self) -> T {
        T::read_from(&self.0)
    }

    /// Decode the feature payload of a `SET_FEATURE` entry.
    #[must_use]
    pub fn feature_payload<T: Wire>(&self) -> T {
        T::read_from(&self.0[FEAT_PAYLOAD_OFFSET..])
    }

    /// Common header.
    #[must_use]
    pub fn common(&self) -> AqCommonDesc {
        self.parse()
    }

    /// Set the phase bit in the common header.
    pub fn set_phase(&mut self, phase: bool) {
        self.0[3] = (self.0[3] & !AQ_FLAG_PHASE) | u8::from(phase);
    }
}

/// A 64-byte admin completion entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcqEntry(pub [u8; ACQ_ENTRY_SIZE]);

impl AcqEntry {
    /// Build a completion with a response body.
    #[must_use]
    pub fn new<T: Wire>(common: AcqCommonDesc, body: &T) -> Self {
        let mut e = Self([0; ACQ_ENTRY_SIZE]);
        body.write_to(&mut e.0[ACQ_PAYLOAD_OFFSET..]);
        common.write_to(&mut e.0);
        e
    }

    /// Completion header.
    #[must_use]
    pub fn common(&self) -> AcqCommonDesc {
        AcqCommonDesc::read_from(&self.0)
    }

    /// Phase bit.
    #[must_use]
    pub fn phase(&self) -> bool {
        self.0[3] & ACQ_FLAG_PHASE != 0
    }

    /// Decode the response body.
    #[must_use]
    pub fn body<T: Wire>(&self) -> T {
        T::read_from(&self.0[ACQ_PAYLOAD_OFFSET..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_addr_round_trip() {
        let a = MemAddr::new(0x0000_1234_5678_9abc);
        assert_eq!(a.mem_addr_low, 0x5678_9abc);
        assert_eq!(a.mem_addr_high, 0x1234);
        assert_eq!(a.phys(), 0x0000_1234_5678_9abc);
    }

    #[test]
    fn feature_payload_offsets() {
        let hdr = FeatCmdHeader {
            aq_common_descriptor: AqCommonDesc {
                command_id: 7,
                opcode: opcode::SET_FEATURE,
                flags: 0,
            },
            feat_common: FeatCommon {
                feature_id: feature::MTU,
                ..FeatCommon::zeroed()
            },
            ..FeatCmdHeader::zeroed()
        };
        let e = AqEntry::new(&hdr).with_feature_payload(&MtuDesc { mtu: 1500 });
        assert_eq!(
            e.parse::<FeatCmdHeader>().feat_common.feature_id,
            feature::MTU
        );
        assert_eq!(e.feature_payload::<MtuDesc>().mtu, 1500);
        assert_eq!(&e.0[20..24], &1500u32.to_le_bytes());
    }

    #[test]
    fn acq_entry_layout() {
        let c = AcqCommonDesc {
            command: 3,
            status: 0,
            flags: 1,
            extended_status: 0,
            sq_head_indx: 9,
        };
        let e = AcqEntry::new(
            c,
            &CreateCqResp {
                cq_idx: 5,
                ..CreateCqResp::zeroed()
            },
        );
        assert_eq!(e.common(), c);
        assert!(e.phase());
        assert_eq!(e.body::<CreateCqResp>().cq_idx, 5);
        assert_eq!(&e.0[8..10], &5u16.to_le_bytes());
    }
}
