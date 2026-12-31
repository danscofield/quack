//! Diagnostic helpers for initialization logging through [`Hal::log`](crate::Hal::log).
use core::fmt;

use crate::admin::{feature, opcode, status};
use crate::regs;

/// `ena_log!(hal, "fmt", args...)` writes one diagnostic line through `Hal::log`.
macro_rules! ena_log {
    ($hal:expr, $($arg:tt)*) => {
        $crate::hal::Hal::log($hal, format_args!("ena: {}", format_args!($($arg)*)))
    };
}
pub(crate) use ena_log;

const DEV_STS_BITS: [(u32, &str); 8] = [
    (regs::DEV_STS_READY_MASK, "ready"),
    (regs::DEV_STS_AQ_RESTART_IN_PROGRESS_MASK, "aq_restart_in_progress"),
    (regs::DEV_STS_AQ_RESTART_FINISHED_MASK, "aq_restart_finished"),
    (regs::DEV_STS_RESET_IN_PROGRESS_MASK, "reset_in_progress"),
    (regs::DEV_STS_RESET_FINISHED_MASK, "reset_finished"),
    (regs::DEV_STS_FATAL_ERROR_MASK, "fatal_error"),
    (regs::DEV_STS_QUIESCENT_STATE_IN_PROGRESS_MASK, "quiescent_in_progress"),
    (regs::DEV_STS_QUIESCENT_STATE_ACHIEVED_MASK, "quiescent_achieved"),
];

/// `DEV_STS` printed as hex plus the names of the set bits.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DevSts(pub u32);

impl fmt::Display for DevSts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#010x}", self.0)?;
        if self.0 == u32::MAX {
            return f.write_str(" [all ones: no response]");
        }
        let mut sep = " [";
        for (mask, name) in DEV_STS_BITS {
            if self.0 & mask != 0 {
                write!(f, "{sep}{name}")?;
                sep = " ";
            }
        }
        if sep == " " { f.write_str("]") } else { f.write_str(" [none]") }
    }
}

/// Admin opcode name.
pub(crate) fn opcode_name(op: u8) -> &'static str {
    match op {
        opcode::CREATE_SQ => "CREATE_SQ",
        opcode::DESTROY_SQ => "DESTROY_SQ",
        opcode::CREATE_CQ => "CREATE_CQ",
        opcode::DESTROY_CQ => "DESTROY_CQ",
        opcode::GET_FEATURE => "GET_FEATURE",
        opcode::SET_FEATURE => "SET_FEATURE",
        opcode::GET_STATS => "GET_STATS",
        _ => "unknown opcode",
    }
}

/// Admin completion status name.
pub(crate) fn status_name(s: u8) -> &'static str {
    match s {
        status::SUCCESS => "success",
        status::RESOURCE_ALLOCATION_FAILURE => "resource allocation failure",
        status::BAD_OPCODE => "bad opcode",
        status::UNSUPPORTED_OPCODE => "unsupported opcode",
        status::MALFORMED_REQUEST => "malformed request",
        status::ILLEGAL_PARAMETER => "illegal parameter",
        status::UNKNOWN_ERROR => "unknown error",
        status::RESOURCE_BUSY => "resource busy",
        _ => "unlisted status",
    }
}

/// Feature id name.
pub(crate) fn feature_name(id: u8) -> &'static str {
    match id {
        feature::DEVICE_ATTRIBUTES => "DEVICE_ATTRIBUTES",
        feature::MAX_QUEUES_NUM => "MAX_QUEUES_NUM",
        feature::LLQ => "LLQ",
        feature::MAX_QUEUES_EXT => "MAX_QUEUES_EXT",
        feature::RSS_HASH_FUNCTION => "RSS_HASH_FUNCTION",
        feature::RSS_INDIRECTION_TABLE_CONFIG => "RSS_INDIRECTION_TABLE_CONFIG",
        feature::MTU => "MTU",
        feature::AENQ_CONFIG => "AENQ_CONFIG",
        feature::HOST_ATTR_CONFIG => "HOST_ATTR_CONFIG",
        _ => "other feature",
    }
}

/// Six-byte MAC address in colon form.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mac(pub [u8; 6]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.0;
        write!(f, "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", m[0], m[1], m[2], m[3], m[4], m[5])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    #[test]
    fn dev_sts_names_set_bits() {
        assert_eq!(DevSts(0).to_string(), "0x00000000 [none]");
        assert_eq!(DevSts(0x21).to_string(), "0x00000021 [ready fatal_error]");
        assert_eq!(DevSts(u32::MAX).to_string(), "0xffffffff [all ones: no response]");
    }

    #[test]
    fn mac_is_colon_separated() {
        assert_eq!(Mac([0x02, 0, 0, 0xab, 0xcd, 0xef]).to_string(), "02:00:00:ab:cd:ef");
    }
}
