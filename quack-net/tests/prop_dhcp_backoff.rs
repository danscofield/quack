//! Property 10: DHCP backoff schedule.

use proptest::prelude::*;
use quack_net::dhcp_backoff;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// **Validates: Requirements 6.6**
    #[test]
    fn dhcp_backoff_is_non_decreasing_and_bounded(n in 1u32..=u32::MAX) {
        let prev = dhcp_backoff(n - 1);
        let cur = dhcp_backoff(n);
        prop_assert!(cur >= prev);
        prop_assert!(cur.as_secs() >= 1);
        prop_assert!(cur.as_secs() <= 64);
        prop_assert!(prev.as_secs() >= 1 && prev.as_secs() <= 64);
    }
}
