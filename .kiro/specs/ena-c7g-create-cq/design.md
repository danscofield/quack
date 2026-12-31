# ENA c7g CREATE_CQ Bugfix Design

## Overview

On c7g.xlarge the first `CREATE_CQ` the driver sends is rejected with admin status 6 (`UNKNOWN_ERROR`), so ENA init aborts at `CreateQueues`. t4g accepts the same command. The fix changes the CQ descriptor that `create_cq` in `quack-ena/src/device.rs` builds, so that c7g accepts it, without altering what t4g and the software device model see. Because the device's rejection reason is opaque (status 6, extended status 0), the plan starts by improving diagnostics and then tests the candidate causes on real hardware, ordered by likelihood.

## Root cause (confirmed on hardware, Run 5)

c7g.xlarge rejects every `CREATE_CQ` with status 6 when the host information sent in `SET_FEATURE(HOST_ATTR_CONFIG)` is the DPDK-style set quack used (`os_type` 3, strings "quack", `driver_version` 1.0.0, `kernel_ver` equal to it, `driver_supported_features` 0x12). The CQ descriptor was never the problem. In the 24-attempt probe matrix (see Run 5), all 8 attempts that sent Linux's host info created queues, and all 16 that did not got status 6, whatever the other knobs were (MSI-X unmask, ring depth, LLQ version 2, extra GETs, 128 B entries). The bring-up order and the other earlier changes (host info first, LLQ v1, RSS hash before the queues, MSI-X enabled and masked, accel flags, MTU after the queues) were in place in every attempt, so the matrix shows Linux host info is sufficient on top of them; it does not show that each earlier change is required. Which host info field the device checks (`os_type`, the strings, `kernel_ver`, `driver_version` or the feature bits) is not isolated.

Fix: the default host info is now exactly what the probe sent in attempt 3 and what Linux 3.0.0 sends (`ena_config_host_info`): `os_type` 1, `kernel_ver` 0x60166, `kernel_ver_str` "#1 SMP Tue Oct  1 12:00:00 UTC", `os_dist_str` "6.1.102-108.177.amzn2023.aarch64", `driver_version` 0x67000003 (3.0.0, module type 'g'), `ena_spec_version` 2.0, `bdf`, `num_cpus`, `driver_supported_features` 0x3de. They are named constants in `quack-ena/src/device.rs` (`HOST_OS_DIST_STR`, `HOST_KERNEL_VER_STR`, `HOST_KERNEL_VER`, `HOST_DRIVER_VERSION`) and `quack-ena/src/admin.rs` (`HOST_INFO_FEATURES_LINUX`). The `ena-probe` `hostinfo` knob is removed (the matrix is now 18 attempts over 5 knobs) and stays behind the feature, default off.

Review of the 0x3de bits (bits 1, 2, 3, 4, 6, 7, 8, 9). Declaring a bit tells the device what the host copes with; it enables nothing on the host side, and quack acts on none beyond the first and fourth:

| Bit | Name | What quack does |
|---|---|---|
| 1 | `RX_OFFSET` | Honoured: the rx path uses the completion's buffer offset. Also in the old 0x12. |
| 2 | `INTERRUPT_MODERATION` | Not used. The device now advertises feature 20 (`supported features` 0x14305df6). Quack never sends `GET_FEATURE`/`SET_FEATURE` for it (the `gets` probe knob that read it is off) and writes no CQ interrupt unmask register, so no moderation timer is ever armed. Completions are polled by phase bit. Harmless. |
| 3 | `RX_BUF_MIRRORING` | Linux only declares it; nothing in the 3.0.0 sources reads or acts on it. Quack posts plain rx buffers. Harmless. |
| 4 | `RSS_CONFIGURABLE_FUNCTION_KEY` | Honoured: `configure_rss_hash` sets the function and key. Also in the old 0x12. |
| 6 | `RX_PAGE_REUSE` | A host-side Linux rx buffer policy (`ena_try_rx_buf_page_reuse`); no admin command. Quack's rx buffers are its own pool, and the device does not change its behaviour in a way quack must handle beyond what a Linux host sees. Harmless. |
| 7 | `TX_IPV6_CSUM_OFFLOAD` | Matters only when a tx descriptor requests checksum offload. Quack's LLQ meta descriptor is plain (no offload) and host TX sets none. Harmless. |
| 8 | `PHC` | Enables the `PHC_CONFIG` feature and the PHC register block. Quack never configures or reads either. Harmless. |
| 9 | `DEBUG_AREA_EXT` | Only matters with a host debug area. Quack registers none (`debug_ba` 0, size 0). Harmless. |

No bit was dropped: the probe proved 0x3de together with the Linux fields, and dropping one would leave an untested combination. If t4g or c7g misbehaves with them, bits 2, 3, 6, 7, 8 and 9 are the candidates to drop first, since quack uses none of them.

Mock and tests (host side): `C7gCqRule::ReferenceHandshake` now requires `os_type` Linux and all of `HOST_INFO_FEATURES_LINUX` (measured), and its doc separates what Run 5 proved from what is reference-matching but unproven (host info before device attributes, LLQ version at least 1, RSS hash SET before the first CQ, no MTU before the first CQ, MSI-X enabled with a valid vector and interrupt mode, accel flags enabled). Run 5 disproved unmask, depth, LLQ v2, extra GETs and 128 B entries, so none of those is a mock requirement (they stay in `ProbeNeed` for the `ena-probe` loop only). The mock also advertises `INTERRUPT_MODERATION` to a host that declares it, as c7g did. Tests: `c7g_accepts_cq_after_reference_handshake` (passes with the default), `c7g_rejects_the_old_dpdk_style_host_info` (the old bytes, sent through a test-only switch, get status 6), `default_host_info_is_the_linux_one` (pins every byte field), `interrupt_moderation_is_advertised_but_never_used`.

Preservation: t4g runs the same sequence. The only change in what it sends is the host info page (above); the earlier intentional changes (MSI-X vectors in `CREATE_CQ`, host info first, LLQ v1 and accel flags when offered, RSS hash before the queues, MTU after them) are documented in their sections. No preservation test asserted the host info bytes, so none changed. t4g may report different supported features once it sees Linux host info; quack only acts on the features it already used. Hardware validation on both types is task 3.4.

## Glossary

- **Bug_Condition (C)**: A `CREATE_CQ` request the c7g device rejects with status 6
- **Property (P)**: The device accepts the CQ (status 0) and returns a head doorbell offset
- **Preservation**: Behaviour on t4g, the mock device, LLQ negotiation and RX queue creation, which must not change
- **create_cq**: Function in `quack-ena/src/device.rs` (~lines 1159-1196) that builds `CreateCqCmd` and runs it on the admin queue
- **cq_entry_words**: `const fn` in `device.rs` (~line 52) returning 2 words for TX and 4 for RX
- **NO_MSIX_VECTOR**: `u32::MAX` (~line 60), the vector value sent for polled CQs
- **CreateCqCmd**: Wire struct in `quack-ena/src/admin.rs` (~lines 278-289): `cq_caps_1` (bit 5 interrupt mode), `cq_caps_2` (bits 4:0 entry words), `cq_depth`, `msix_vector`, `cq_ba`
- **status 6**: `ENA_ADMIN_UNKNOWN_ERROR` in Linux `ena_admin_defs.h`. Status 5 is `ILLEGAL_PARAMETER`. `status_name` in `diag.rs` is already correct.

## Bug Details

> Historical: this section and the ones up to Run 5 record the investigation as it went. The confirmed root cause is in "Root cause (confirmed on hardware, Run 5)" above: the host information sent in `SET_FEATURE(HOST_ATTR_CONFIG)`. The CQ descriptor was never at fault, so the `isBugCondition` below, which is stated over descriptor fields, is superseded.

### Bug Condition

The device rejects the descriptor with a generic error rather than `ILLEGAL_PARAMETER`, which suggests a firmware-internal failure on a combination of fields, not a plain range check. The failing command had: opcode 3, `cq_caps_1` = interrupt mode enabled (0x20), `cq_caps_2` = 2, `cq_depth` = 256, `msix_vector` = 0xFFFFFFFF, ring at 0x7c0e2000 (4 KiB aligned, within the 48-bit DMA width implied by CAPS 0x3028).

**Formal Specification:**
```
FUNCTION isBugCondition(input)
  INPUT: input of type CreateCqRequest
         { device_generation, direction, entry_words, depth,
           interrupt_mode, msix_vector, placement }
  OUTPUT: boolean

  RETURN input.device_generation IN {c7g, other Nitro Graviton types of the same generation}
         AND input.placement = Host
         AND input.direction = TX
         AND input.entry_words = 2
         AND input.interrupt_mode = enabled
         AND input.msix_vector = NO_MSIX_VECTOR
         AND device_rejects(input)            // status 6, extended status 0
END FUNCTION
```

The precise field(s) that trigger the rejection are unknown. Task 1 narrows `isBugCondition` to the confirmed field(s).

### Task 1 findings (confirmed on hardware, c7g.xlarge, AMI ami-0e714da13817db21c)
Console of i-0864d80e33c0079ae (diagnostics build, no `qemu` feature) shows:
```
ena: queue limits (MAX_QUEUES_EXT): 4 pair(s), tx depth 1024, rx depth 1024
ena: LLQ: feature not supported; using host-memory tx queues
ena: admin CREATE_CQ (opcode 3) id 6 failed: status 6 (unknown error), extended status 0x0
ena:   (CREATE_CQ dir tx queue 0 cq_caps_1 0x20 cq_caps_2 0x02 msix 0xffffffff depth 256 (device limit 1024) entry 2 words ring 0x7c0e2000)
*** FATAL: ENA init failed at step CreateQueues: device status 6
```
Confirmed: the rejected command is the first TX CQ (queue 0), `cq_caps_1` 0x20, `cq_caps_2` 2, `msix_vector` 0xFFFFFFFF, depth 256, ring 0x7c0e2000. The depth hypothesis (3) is ruled out as a plain limit violation: 256 is well below the device limit of 1024. The ring is 4 KiB aligned and the DMA width is 48 bits, so placement (5) stays unlikely.

NOT confirmed: which of `cq_caps_1` interrupt mode, `msix_vector` = -1, or 2-word entries triggers the rejection. A single failing command cannot separate them, and no probe with a changed descriptor was run (the task forbids changing the code). Also unobserved: the RX CQ (4 words), and whether missing feature negotiation (4) matters. Task 3.1 must probe candidates A, B, C in order on hardware.

Narrowed condition (fields known to be present in the failing command; the culprit is one or more of the last three):
```
isBugCondition(input) :=
  input.device_generation = c7g (and possibly other Nitro Graviton types, unverified)
  AND input.direction = TX AND input.placement = Host AND input.depth = 256 (<= device limit)
  AND (input.interrupt_mode = enabled OR input.msix_vector = NO_MSIX_VECTOR OR input.entry_words = 2)  // unresolved
  AND device_rejects(input)
```

### Task 3.1 findings: reference drivers and hardware probe

#### Reference drivers compared

Sources, all from [amzn/amzn-drivers](https://github.com/amzn/amzn-drivers) `master`, summarized rather than copied:

- Linux: [`kernel/linux/common/ena_com/ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/linux/common/ena_com/ena_com.c) (`ena_com_create_io_cq`, `ena_com_init_io_cq`, `ena_com_create_io_queue`), [`ena_admin_defs.h`](https://github.com/amzn/amzn-drivers/blob/master/kernel/linux/common/ena_com/ena_admin_defs.h), [`kernel/linux/ena/ena_netdev.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/linux/ena/ena_netdev.c) (`ena_device_init`, `ena_config_host_info`, `ena_create_io_tx_queue`, `ena_up_complete`)
- FreeBSD: [`kernel/fbsd/ena/ena.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/fbsd/ena/ena.c) (`ena_config_host_info`, `ena_up_complete`) and [`kernel/fbsd/ena/ena-com/ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/fbsd/ena/ena-com/ena_com.c)
- DPDK: [`userspace/dpdk/ena/ena_ethdev.c`](https://github.com/amzn/amzn-drivers/blob/master/userspace/dpdk/ena/ena_ethdev.c) (`ena_device_init`, `ena_config_host_info`, `ena_create_io_queue`) and [`userspace/dpdk/ena/base/ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/userspace/dpdk/ena/base/ena_com.c)

The CREATE_CQ descriptor is the same in all three and in quack:

| Field | Linux | FreeBSD | DPDK | quack |
|---|---|---|---|---|
| `cq_caps_1` | interrupt mode always set | same | same | 0x20 |
| `cq_caps_2` | CDESC size / 4: 2 tx, 4 rx (extended CDESC optional, Linux only) | same | same | 2 tx, 4 rx |
| `msix_vector` | per-queue IRQ index | per-queue vector | -1 for tx; rx gets a vector only with rx interrupts on | -1 |
| depth | ring size, power of two | same | same | 256 |

The admin sequence differs. All three drivers run reset, admin queue init, then `SET_FEATURE(HOST_ATTR_CONFIG)` before `GET_FEATURE(DEVICE_ATTRIBUTES)` (Linux `ena_device_init`, FreeBSD `ena_device_init`, DPDK `ena_device_init` calling `ena_config_host_info` then `ena_com_get_dev_attr_feat`). Linux and FreeBSD send `SET_FEATURE(MTU)` after queue creation and RSS (`ena_up_complete`). Differences found in quack before this fix:

1. **Host attributes sent late.** quack read `DEVICE_ATTRIBUTES` and `MAX_QUEUES_EXT` first and registered host attributes afterwards.
2. **`driver_supported_features` = 0.** FreeBSD and DPDK declare `RX_OFFSET | RSS_CONFIGURABLE_FUNCTION_KEY` (0x12). Linux declares those plus interrupt moderation, rx buffer mirroring, page reuse, IPv6 tx checksum, PHC and the extended debug area.
3. **`kernel_ver` = 0 and `kernel_ver_str` empty.** All three fill them.
4. **`SET_FEATURE(MTU)` before queue creation.** Linux and FreeBSD set it after (DPDK sets it from `mtu_set`, independent of start).
5. LLQ `accel_mode.enabled_flags`: Linux always requests `DISABLE_META_CACHING | LIMIT_TX_BURST`; quack sends 0. Not reached on c7g because LLQ was not offered.
6. Not different: AENQ config before queues, polled admin queue, interrupt-mode bit with vector -1 (DPDK does the same for tx), TX-before-RX creation order, 2-word tx CQ.

Supporting evidence from a third-party driver with the same symptom on c7g.large ([felipedbene's Haiku ENA findings gist](https://gist.github.com/felipedbene/879b62bda6af34f2a4b407026647310b), linked from [amzn-drivers#381](https://github.com/amzn/amzn-drivers/issues/381)): the maintainer said CREATE_CQ may fail if host features set earlier are incompatible with the instance type, and advised matching the reference driver's admin sequence and parameters. That author found the device hides LLQ when host info is sent after `DEVICE_ATTRIBUTES`, and that `RSS_CONFIGURABLE_FUNCTION_KEY` in `driver_supported_features` changes the advertised feature bits. Their fix combined those with moving MTU after queue creation. Content was rephrased for compliance with licensing restrictions.

The c7g console matches the late-host-info state: `supported features 0x14205986` has the LLQ bit (4) clear, and the driver logged "LLQ: feature not supported". The Haiku report shows `0x142059f6` (LLQ set) on c7g.large with host info sent first.

#### Hardware probe (one image, user-approved)

AMI `ami-0146476dda41734d5` (snapshot `snap-082aab46032901e47`, name `quack-ena-probe-1798695212`, no `qemu` feature), instance `i-0666de2bfd9095a80` (c7g.xlarge, us-west-2, terminated after reading the console; console saved at `/tmp/quack-c7g-probe-console.txt`). On the first CREATE_CQ failure it retried in the same device state:

| Candidate | `cq_caps_1` | vector | words | Result |
|---|---|---|---|---|
| original | 0x20 | -1 | 2 | status 6 |
| A polled | 0x00 | -1 | 2 | status 6 |
| A2 polled | 0x00 | 0 | 2 | status 6 |
| A3 | 0x20 | 0 | 2 | status 6 |
| A4 | 0x20 | 1 | 2 | status 6 |
| B | 0x20 | -1 | 4 | status 6 |
| B2 | 0x00 | -1 | 4 | status 6 |
| C, after resending HOST_ATTR with 0x12 features and kernel version | 0x20 | -1 | 2 | status 6 (HOST_ATTR accepted) |
| C2, same | 0x00 | -1 | 2 | status 6 |

So descriptor fields (hypotheses 1, 2, 3 and 5) are ruled out: no single descriptor is accepted in that state. Re-registering host info late does not recover the device either, which points to the order of the handshake (hypothesis 4).

#### Root cause (from reference comparison; hardware confirmation pending in task 3.4)

> Superseded: this was the hypothesis before hardware runs 3 to 5. Run 5 showed that Linux-style host info alone is sufficient, and that the late host info order and the missing feature bits were not the isolated cause. See "Root cause (confirmed on hardware, Run 5)".

quack's admin handshake differs from every reference driver. It registers host attributes after reading the device attributes, declares no driver features, and sets the MTU before creating queues. On c7g the device then hides LLQ and rejects every CREATE_CQ with status 6 whatever the descriptor. t4g tolerates the same sequence. The fix matches the reference sequence: host attributes first, with `RX_OFFSET | RSS_CONFIGURABLE_FUNCTION_KEY` and a non-zero kernel version, and `SET_FEATURE(MTU)` after queue creation and RSS. The CREATE_CQ descriptor is unchanged, so t4g and the mock see the same bytes.

The probe could not test the reordered sequence (the retries ran after the device attributes had been read), so the fix is not yet confirmed on hardware. If task 3.4 still fails, the next candidates are the remaining Linux `driver_supported_features` bits and LLQ `accel_mode` (difference 5), which matters once c7g offers LLQ.

Narrowed condition:
```
isBugCondition(input) :=
  input.device_generation = c7g (and possibly other Nitro Graviton types, unverified)
  AND input.handshake.host_attr_before_device_attributes = false
      // with driver_supported_features lacking RX_OFFSET|RSS_CONFIGURABLE_FUNCTION_KEY
      // and SET_FEATURE(MTU) sent before the first CREATE_CQ; which of these is necessary is unproven
  AND device_rejects(input)   // status 6, extended 0, for any CQ descriptor tried
```

### Sequence comparison

Second hardware run (console `/tmp/c7g-console.txt`, c7g.xlarge) with the first fix in place: the device now advertises LLQ and `RSS_HASH_FUNCTION` (supported features `0x14205df6`), quack picks LLQ (128 B entries, 2 descriptors before header), and the first TX `CREATE_CQ` still returns status 6. That run was the baseline for this comparison.

Sources (all `master`): Linux [`ena_netdev.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/linux/ena/ena_netdev.c) (`ena_device_init`, `ena_config_host_info`, `ena_set_llq_configurations`, `ena_set_queues_placement_policy`, `ena_rss_init_default`, `ena_up_complete`) and [`ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/linux/common/ena_com/ena_com.c) (`ena_com_get_dev_attr_feat`, `ena_com_config_llq_info`, `ena_com_set_llq`, `ena_com_fill_hash_function`, `ena_com_set_hash_function`, `ena_com_create_io_queue`, `ena_com_create_io_cq`, `ena_com_create_io_sq`); FreeBSD [`ena.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/fbsd/ena/ena.c), [`ena_rss.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/fbsd/ena/ena_rss.c) and [`ena-com/ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/kernel/fbsd/ena/ena-com/ena_com.c); DPDK [`ena_ethdev.c`](https://github.com/amzn/amzn-drivers/blob/master/userspace/dpdk/ena/ena_ethdev.c) and [`base/ena_com.c`](https://github.com/amzn/amzn-drivers/blob/master/userspace/dpdk/ena/base/ena_com.c); the Haiku report ([gist](https://gist.github.com/felipedbene/879b62bda6af34f2a4b407026647310b), [issue 381](https://github.com/amzn/amzn-drivers/issues/381), related [issue 368](https://github.com/amzn/amzn-drivers/issues/368)); quack `quack-ena/src/device.rs` and `admin.rs`. Content was rephrased for compliance with licensing restrictions.

Bring-up from reset to the first IO queue. "Before" is the sequence behind the second run; "now" is after this task. Rows marked **differs** were different before this change.

| # | Step | Linux / FreeBSD / DPDK | quack before | quack now |
|---|---|---|---|---|
| 1 | Readless MMIO | `ena_com_mmio_reg_read_request_init` (writes `MMIO_RESP_LO/HI`), then `set_mmio_read_mode` (readless unless the PCI revision bit says otherwise), before reset | `step_probe`: `MMIO_RESP_LO/HI`, `MMIO_REG_READ` for `VERSION`; same | same |
| 2 | Reset | read `CAPS`, write `DEV_CTL` = reset + reason, wait `reset_in_progress`, write `DEV_CTL` = 0, wait clear | same, timeouts from `CAPS` | same |
| 3 | Admin queues | allocate AQ/ACQ/AENQ; write `AQ_BASE`, `AQ_CAPS`, `ACQ_BASE`, `ACQ_CAPS`, `AENQ_BASE`, `AENQ_CAPS`, `AENQ_HEAD_DB`; polling mode | same (depth 32, 64 B entries; AENQ 16) | same |
| 4 | Host info | `SET_FEATURE(HOST_ATTR_CONFIG)` first, before any `GET_FEATURE` (Linux `ena_config_host_info`, FreeBSD, DPDK) | **differed** (late) in run 1; first since the first fix | first |
| 5 | Host info fields | `os_type` own OS; `os_dist_str`/`kernel_ver_str`/`kernel_ver` set; `driver_version` = module version (FreeBSD 2.8.4, DPDK 2.11.0, Linux 3.0.0 with module type `g`); `ena_spec_version` 2.0 (`2<<8`, set by `ena_com_allocate_host_info`); `bdf`; `num_cpus`; `driver_supported_features` = `RX_OFFSET` + `RSS_CONFIGURABLE_FUNCTION_KEY` (FreeBSD, DPDK), Linux adds interrupt moderation, rx buf mirroring, rx page reuse, tx IPv6 csum, PHC, debug area ext; buffer is 4 KiB zeroed; no debug area | `os_type` DPDK(3), strings `quack`, `driver_version` 1.0.0, spec 2.0, bdf, cpus, features 0x12 | unchanged (version 1.0.0 is the remaining difference, ranked 4 below) |
| 6 | Device attributes | `GET_FEATURE(DEVICE_ATTRIBUTES)`, then `MAX_QUEUES_EXT` v1 (else `MAX_QUEUES_NUM`), `AENQ_CONFIG`, `STATELESS_OFFLOAD_CONFIG`, `HW_HINTS`, `LLQ` | `DEVICE_ATTRIBUTES`, `MAX_QUEUES_EXT` v1, `AENQ_CONFIG` (offload and hints are not read; harmless GETs) | same |
| 7 | **GET LLQ version** | Linux asks version **2**, FreeBSD and DPDK version **1** (`ena_com_get_dev_attr_feat`) | **differed**: version **0** (legacy layout) | version 1 |
| 8 | AENQ config | `SET_FEATURE(AENQ_CONFIG)` with supported groups, before LLQ and queues | same, groups 0x3 | same |
| 9 | LLQ choice | header location inline; stride multiple, else single; entry size 128 B unless recommended is 256 B (Linux `ena_set_llq_configurations`); 2 descriptors before header, else 1, 4, 8 | same preferences; `recommended` read as a value; `entry_size_ctrl_supported` is a bitmask (`1`=128, `2`=192, `4`=256), so `0x5` = 128 B or 256 B | same; `recommended` 0 only appears for version 0 |
| 10 | **SET LLQ** | `ena_com_set_llq`: zeroed command with the four `*_enabled` fields, `accel_mode.enabled_flags` = `DISABLE_META_CACHING \| LIMIT_TX_BURST`, `feature_version` from the offer (FreeBSD leaves 0) | **differed**: echoed the whole offer (limits, supported words), accel 0, `feature_version` 0 | four `*_enabled` fields only, `feature_version` from the offer, accel 0 (see below) |
| 11 | Queue depth | `min(max_tx_sq_depth, dev_llq_max_depth)`; 256 B entries use `dev_llq_max_wide_llq_depth`, or half when 0 | `min` with `dev_llq_max_depth` only | wide rule added |
| 12 | **RSS hash function** | Linux `ena_probe` -> `ena_rss_init_default` -> `ena_com_fill_hash_function`: `GET_FEATURE(RSS_HASH_FUNCTION)` and `SET_FEATURE(RSS_HASH_FUNCTION)`, both with the 48-byte hash key control buffer; `selected_func` = `1 << TOEPLITZ`; runs before queues, with any queue count. Haiku's FreeBSD capture shows three RSS_HASH_FUNCTION commands before the first `CREATE_CQ`. DPDK does not send them | **differed**: only inside `step_rss`, after the queues, only for 2+ pairs, no control buffer, and the function was sent as the enum value (`1`) instead of `1 << 1` | `configure_rss_hash` runs before `step_create_queues`, for any queue count, with the key buffer |
| 13 | Interrupt moderation, HW hints | Linux `ena_com_init_interrupt_moderation` (`GET_FEATURE(INTERRUPT_MODERATION)`), FreeBSD likewise | not sent | not sent (read-only GET, ranked 5) |
| 14 | Placement | `ena_set_queues_placement_policy` after the `SET LLQ`; host placement when LLQ is off | same | same |
| 15 | IO queues | per queue: `CREATE_CQ` then `CREATE_SQ` for TX and RX alike; TX before RX in Linux, RX first only in Haiku mutations that still worked | CQ then SQ, TX then RX | same |
| 16 | `CREATE_CQ` | `cq_caps_1` = interrupt mode (always), `cq_caps_2` = cdesc bytes / 4 (2 TX, 4 RX), `msix_vector` per queue (DPDK -1), depth, ring address. Nothing depends on LLQ or the SQ placement; a CQ is always host memory | same bytes | same bytes |
| 17 | `CREATE_SQ` | `sq_caps_2` = placement policy (host or device LLQ) + completion policy; `sq_ba` omitted for device LLQ | same | same |
| 18 | RSS table, MTU | `SET_FEATURE(RSS_INDIRECTION_TABLE_CONFIG)` after queue creation (`ena_rss_configure`), then `SET_FEATURE(MTU)` (`ena_up_complete`) | MTU moved after RSS by the first fix | same |

(Superseded by Run 4: the tx path now honours them.) The accel flags stayed clear because the tx path did not honour them: `DISABLE_META_CACHING` means every packet carries a metadata descriptor, and `LIMIT_TX_BURST` caps the entries between doorbells. Setting them without that support would corrupt LLQ transmit. Issue 368 reports that Nitro v5 and later require them; the Haiku report calls c7g Nitro v4 and says FreeBSD works there with host placement. Whether c7g accepts LLQ without them is untested.

Meaning of "entry size 0x5, recommended 0x0": `entry_size_ctrl_supported` is a bitmask of `ena_admin_llq_ring_entry_size` (`1` = 128 B, `2` = 192 B, `4` = 256 B), so `0x5` offers 128 B and 256 B. `entry_size_recommended` is a single enum value in the same encoding, not a mask. A recommendation of 0 on c7g was a symptom of the version 0 query: the Haiku run on c7g.large reads recommended 4 (256 B), wide depth 512 and accel 0x3 with a version 1 query.

#### Haiku author's findings

The report resolved on 2026-08-20 on c7g.large. It names a conjunction of four fixes, none of which worked alone:

1. `driver_supported_features` must include `RSS_CONFIGURABLE_FUNCTION_KEY` (0x12 instead of 0x02). Without it the device withheld feature 10 (`RSS_HASH_FUNCTION`) from `supported_features` (`0x142059f6` to `0x14205df6`), so the driver skipped the hash function commands that FreeBSD sends before its first `CREATE_CQ`.
2. LLQ depth limits (`max_llq_depth`, and the wide depth for 256 B entries) bound the TX ring.
3. `interrupt_mode_enabled` with a real MSI-X vector. This one had been correct in source but a stale object file kept an experiment (polling, vector 0) in the binary.
4. `SET_FEATURE(MTU)` after every queue pair exists.

Host info first (before `GET_FEATURE`) was already in place in their final build and changes what the device reports (without it LLQ vanishes). Their capture of the first ten admin commands matched FreeBSD's exactly; the commands that differed were the RSS hash function ones. Maintainer advice on issue 381: use the same command sequence and parameters as a reference driver. The exact bit that unlocks `CREATE_CQ` is not isolated by that report. Items 2 and 3 do not match quack's state on c7g (depth 256 is under every limit; DPDK sends vector -1 on the same device generation), so quack's open items were 1 and the command stream (item 12 above).

#### Remaining differences, ranked by likelihood of status 6 on c7g

1. **LLQ queried as version 0 and set with a stripped, version 0 command** (rows 7, 10). Linux, FreeBSD and DPDK all query version 1 or 2. At version 0 the device answers in the legacy layout, which is why the console showed `recommended 0x0`, `wide 0`, `modes 0x0`, `version 0` where Haiku saw recommended 4 and wide 512. A device that sees a legacy LLQ negotiation can accept `SET_FEATURE(LLQ)` and then refuse queue creation, the pattern issue 368 reports for Nitro. The status is the same unknown error with extended status 0. It is the only difference that exists purely in LLQ mode, which is the only state that changed between the first fix and this run. Fixed.
2. **RSS hash function not sent before the first `CREATE_CQ`** (row 12). Linux and FreeBSD send it first, the Haiku capture shows three such commands in FreeBSD's stream, and quack's c7g console shows the feature bit now advertised but unused. The old code also encoded the function as the enum value instead of a bit, so it would have selected the wrong function once advertised. Fixed.
3. **Accel mode flags not enabled** (row 10). Linux and FreeBSD always enable both. Not fixed here because the tx path cannot honour them. This is the first candidate if run 3 still fails; the supported flags are now logged.
4. **Host info `driver_version` 1.0.0 and `os_type` DPDK** (row 5). The device may gate features on the reported driver version. Not changed: it is speculative and it does not explain `recommended 0x0` with a version 1 query. Candidates if needed: DPDK 2.11.0 with `os_type` DPDK.
5. **Interrupt moderation and HW hints GETs, Linux's extra host-info feature bits, `CREATE_CQ` with a real vector** (rows 5, 13, 16). Read-only or already ruled out by the hardware probe (descriptor fields); lowest likelihood.

Not different from the references: CQ-then-SQ order, TX-then-RX order, `CREATE_CQ` bytes (nothing in it depends on LLQ), AENQ before queues, polled admin queue. The register writes in rows 1-3 were not compared byte by byte, but every admin command completes, so the admin queue setup is functionally accepted.

#### Changes made for this section

- `device.rs`: `GET_FEATURE(LLQ)` asks version 1; `SET_FEATURE(LLQ)` carries only the enabled fields and the offer's `feature_version`; 256 B entries use the wide depth limit; the offer log line adds the accel flags and burst sizes. `configure_rss_hash` moved before `step_create_queues`, uses the key control buffer and the bit encoding. `admin.rs`: `RSS_HASH_KEY_LEN` and the corrected hash function comments.
- `mock.rs`: `C7gCqRule::ReferenceHandshake` now also rejects a version 0 LLQ query and a missing `SET_FEATURE(RSS_HASH_FUNCTION)` before the first `CREATE_CQ` (when the host declared the RSS bit), and hides `RSS_HASH_FUNCTION` from a host that did not declare it. The mock encodes hash functions as bits. These two rules are hypotheses taken from the references, not measured on hardware.

### Run 3: RSS hash SET rejected (status 5)

Console `/tmp/ena-fix2-c7g.xlarge-console.txt` (c7g.xlarge, after the LLQ version 1 fix). The LLQ offer now reads version 1, recommended `0x4`, wide depth 512, accel `0x3`; quack chose 256 B entries and depth 512. The next command failed:

```
ena: admin SET_FEATURE (opcode 9) id 8 failed: status 5 (illegal parameter), extended status 0x0
ena:   (SET_FEATURE RSS_HASH_FUNCTION id 10)
*** FATAL: ENA init failed at step Rss: device status 5
```

`id 8` is the admin **command id** (`AdminQueue::next_id`, ninth command), and `10` is the **feature id** (`feature::RSS_HASH_FUNCTION`). The log was ambiguous; it now reads `(opcode 9, command id 8)` and `(SET_FEATURE RSS_HASH_FUNCTION, feature id 10)`. The preceding GET (with the key buffer) succeeded, so only the SET was refused, with `CREATE_CQ` never reached.

Reference sources (local checkout, tag `ena_linux_3.0.0` of amzn-drivers): `kernel/linux/common/ena_com/ena_com.c` (`ena_com_get_feature_ex` 1133, `ena_com_hash_key_fill_default_key` 1276, `ena_com_set_hash_function` 2836, `ena_com_fill_hash_function` 2893, `ena_com_get_hash_function` 2944), `kernel/linux/common/ena_com/ena_admin_defs.h` (`ena_admin_ctrl_buff_info` 228, `ena_admin_feature_rss_flow_hash_control` 1026, `ena_admin_feature_rss_flow_hash_function` 1034, `ena_admin_set_feat_cmd` 1328, `AQ_COMMON_DESC_CTRL_DATA*` masks 1487-1490), `kernel/linux/ena/ena_netdev.c` (`ena_rss_init_default` 5508), `kernel/fbsd/ena/ena-com/ena_com.c` (flags at 2873, 3032) and `kernel/fbsd/ena/ena_rss.c` (122, 178), `userspace/dpdk/ena/base/ena_com.c` (`ena_com_set_hash_function` about 2750-2800). The Haiku gist lists the FreeBSD stream as `GET 10`, `GET 10`, `SET 10` before the first `CREATE_CQ`; it gives no byte dump of the hash commands.

| Field | Linux / FreeBSD / DPDK | quack before | Match |
|---|---|---|---|
| Control buffer flags | `CTRL_DATA_INDIRECT` (bit 2) only, for GET and SET; no tree sets `CTRL_DATA` (bit 1) | bits 1 and 2 | **differs** |
| `feat_common.flags` select | 0 (command zeroed; never set) | 1 (current) | **differs** |
| `supported_func` in the SET payload | 0 (zeroed command; only `selected_func`, `init_val` set) | echoed the device's `supported_func` | **differs** |
| Key buffer content | pre-filled by `ena_com_hash_key_fill_default_key`: `key_parts` = 10 and a key; the GET may overwrite; the SET sends the buffer | all zero (`key_parts` 0) unless the device wrote it | **differs** |
| Command sequence | GET with buffer, GET without buffer (inside `ena_com_set_hash_function`), SET | GET with buffer, SET | **differs** |
| Control buffer length | `sizeof(ena_admin_feature_rss_flow_hash_control)` = 48 (`key_parts`, reserved, 10 key words) | 48 | same |
| Control buffer address | DMA address of the key buffer | same | same |
| `selected_func` | `1 << hash_func` (bit encoding) | `1 << f` | same |
| `feature_version` | 0 | 0 | same |
| `init_val` | Linux `0xFFFFFFFF`; FreeBSD `0` | 0 | same as FreeBSD |
| Failure handling | `ena_rss_init_default` aborts on any error but `-EOPNOTSUPP`; FreeBSD likewise | fatal at step `Rss` | **differs** (policy below) |

The structs match the references (12-byte payload at offset 20; 48-byte key control buffer; key array is ten u32 words, `ENA_ADMIN_RSS_KEY_PARTS`). Which differing field makes c7g answer status 5 is not isolated; the commonly suspect ones are the extra `CTRL_DATA` bit, the non-zero `supported_func` and the all-zero key buffer. All five now match Linux. The next run will show which one mattered, or that none did and the rejection is now harmless.

The same `CTRL_DATA` bit and select value were also sent with `SET_FEATURE(RSS_INDIRECTION_TABLE_CONFIG)`, which Linux sends with `CTRL_DATA_INDIRECT` only (`ena_com_indirect_table_set`). It follows the same rule now. t4g never exercised the hash path (feature absent), but it does run the indirection table SET with the new flags; the 4-queue mock accepts it, hardware untested.

Policy change: a rejected hash command is no longer fatal. The hash is an optimisation, and a rejection must not stand between the device and `CREATE_CQ`. A command that returns a status is logged (`RSS: hash function rejected (status 5); device default hash`) and bring-up continues with the device default hash. A timeout still fails the step. This also covers "no supported function" and GET failures. t4g is unchanged: the feature bit is clear and it logs `hash function not configurable`.

Changes: `quack-ena/src/device.rs` `feature_header` (flags and select for control-buffer commands), `configure_rss_hash` (key pre-fill, second GET, `supported_func` 0, non-fatal), log wording in `execute`, `get_feature_ctrl`, `set_feature_versioned`; `quack-ena/src/admin.rs` doc on `AQ_FLAG_CTRL_DATA`; `quack-ena/src/mock.rs` `check_hash_set` (status 5 unless the SET matches the layout above) and the same flags check for the indirection table SET, plus `MockConfig::reject_hash_set`; tests `rejected_hash_set_is_not_fatal`, `c7g_accepts_cq_after_reference_handshake` (now asserts the hash was set), and the pinned log needle in `quack-ena/tests/prop_preservation.rs`.

Next c7g console should show, after `LLQ: entry 256 B ...`, either `RSS: hash function Toeplitz (supported 0x...)` (the layout fix worked) or `RSS: hash function rejected (status 5); device default hash`, followed by the first `CREATE_CQ`. If `CREATE_CQ` still fails with status 6, the remaining ranked candidates are the accel flags and host info `driver_version` above.

### Run 4: MSI-X vectors and LLQ accel flags

Console `/tmp/ena-fix3-c7g.xlarge-console.txt` (c7g.xlarge, after the RSS hash layout fix). Host attributes first, LLQ v1 (256 B entries recommended, wide depth 512, accel supported `0x3`, device burst 512 B) and `RSS: hash function Toeplitz (supported 0x6)` all succeed. The first TX `CREATE_CQ` (`cq_caps_1` 0x20, `cq_caps_2` 0x02, msix 0xffffffff, depth 256) still fails with status 6. The PCI command register after the failure is `0x0016` (memory space, bus master, MWI): INTx is not disabled and no MSI-X is enabled. Two differences from every reference driver remain: no MSI-X, and `SET_FEATURE(LLQ)` without accel flags (the previous section kept them clear because the TX path could not honour them). Both are implemented now.

#### Reference findings (amzn-drivers, tag `ena_linux_3.0.0`, local checkout)

MSI-X:
- Linux `kernel/linux/ena/ena_netdev.c`: `ena_device_init` (4526-4537) calls `ena_com_admin_init` then `ena_com_set_admin_polling_mode(true)` (writes `INTR_MASK` = 1; `kernel/linux/common/ena_com/ena_com.c` 1826), so the device attributes, AENQ config (4559) and `ena_set_queues_placement_policy` (LLQ, 4569) run polled. `ena_probe` then calls `ena_enable_msix_and_set_admin_interrupts` (4613, called at 5841), before `ena_rss_init_default`: `ena_enable_msix` (2069: `pci_alloc_irq_vectors(MIN 2, 1 + max_io_queues, PCI_IRQ_MSIX)`, and when fewer vectors come back `num_io_queues = irq_cnt - 1`), `ena_setup_mgmnt_intr` and `ena_request_mgmnt_irq` (vector 0, `ENA_MGMNT_IRQ_IDX`), `ena_com_set_admin_polling_mode(false)` (writes `INTR_MASK` = 0) and `ena_com_admin_aenq_enable` (writes `AENQ_HEAD_DB`, `ena_com.c` 1670). `ena_netdev.h` 56-57, 70, 127-129: `ENA_ADMIN_MSIX_VEC` 1, `ENA_MIN_MSIX_VEC` 2, I/O queue `q` uses vector `ENA_IO_IRQ_FIRST_IDX + q` = `q + 1`.
- The device is never told about the admin interrupt through any other register: `INTR_MASK` (offset 0x4c, `ena_regs_defs.h` 54) is the only knob, and vector 0 is implicit.
- `ena_up` (2893) requests the I/O IRQs (`ena_request_io_irq`, 2210) **before** `create_queues_with_size_backoff`, so in Linux every I/O vector is requested (and unmasked at the MSI-X table) when the first `CREATE_CQ` runs. `ena_create_io_tx_queue` and the RX counterpart (2505-2610) pass `msix_vector = ENA_IO_IRQ_IDX(qid)` for both directions; `ena_com_create_io_cq` (`ena_com.c` 1529-1546) always sets interrupt mode and copies `msix_vector`. Interrupts are unmasked at the device only afterwards (`ena_unmask_interrupt`, 1854, from `ena_up` 2960).
- FreeBSD `kernel/fbsd/ena/ena.c`: same order (polling on at 3059, `ena_enable_msix_and_set_admin_interrupts` 3105-3132, `ENA_IO_IRQ_IDX(i)` for both CQs at 1596-1642). `ena.h` 163-165 defines the same indices.
- DPDK `userspace/dpdk/ena/ena_ethdev.c`: `ctx.msix_vector = -1` (1423) for TX, a real vector for RX only when RX interrupts are on (1434), but device init registers the control path interrupt and calls `rte_intr_enable` (2432-2437), then `ena_com_set_admin_polling_mode(false)` and `ena_com_admin_aenq_enable` (2438-2448). So DPDK also runs with MSI-X enabled on the PCI function (vector 0) before any CQ is created, whatever vector it passes. This is the likeliest reason a vector of -1 works there and failed on c7g here: the function-level state differs, not the descriptor.
- The Linux PCI core (`pci_alloc_irq_vectors`, from the kernel PCI core and not in this checkout; recalled, unverified locally) writes the MSI-X message control (Enable plus Function Mask while the table is written), masks every entry before writing its message, disables INTx in the command register, and clears Function Mask once the table is set. Each vector is unmasked later by `request_irq`.

LLQ accel flags:
- `ena_com_set_llq` (`ena_com.c` 787-819) always sets `enabled_flags` = `BIT(DISABLE_META_CACHING) | BIT(LIMIT_TX_BURST)` (`ena_admin_defs.h` 657-694) and copies the device's `feature_version`. `ena_com_config_llq_info` (821-965) derives `disable_meta_caching` from the **supported** flag and `dev_llq_max_entries_in_tx_burst = dev_llq_max_tx_burst_size / desc_list_entry_size` (940-948); `ena_com_init_io_sq` (355-440) copies it into the SQ (`entries_in_tx_burst_left` starts at the maximum, 0 means no limit).
- `ena_com_prepare_tx` (`ena_eth_com.c` 469-607) writes the header, then `ena_com_create_and_store_tx_meta_desc` (422): with `disable_meta_caching` it always calls `ena_com_create_meta` (385): `META_DESC | EXT_VALID | ETH_META_TYPE | META_STORE | FIRST | phase`, `word2` from the offload context (all zero for plain frames). The packet descriptor carries `FIRST` only when there is no meta descriptor (line ~517). Both descriptors live in the first LLQ entry because `descs_num_before_header` is 2 (`get_sq_desc_llq`, 175; `ena_com_sq_update_llq_tail`, 274).
- `ena_com_is_doorbell_needed` (`ena_eth_com.h` 143-172) counts the entries a packet needs (meta descriptor included) and returns true when they exceed `entries_in_tx_burst_left`; `ena_start_xmit` rings the doorbell first in that case. `ena_com_write_and_advance_llq_entry` (`ena_eth_com.c` 195) decrements the budget per entry and fails with `-ENOSPC` when it is zero; `ena_com_write_tx_sq_doorbell` (`ena_eth_com.h` 184) resets it.

#### Changes

PCI and MSI-X (host-testable; the platform provides only raw PCI config and BAR access through `Hal`):
- `quack-ena/src/hal.rs:62-77`: `Hal::pci_config_read32`, `pci_config_write32` and `bar_size`. Defaults report no config space, so a `Hal` that does not implement them skips MSI-X.
- `quack-ena/src/msix.rs` (new): `find` walks the capability list (ID 0x11, at most 48 hops) and reads table size, table BIR/offset and PBA BIR/offset, rejecting reserved BIRs and tables outside their BAR. `Msix::enable`: set Enable | Function Mask in message control, write every table entry (vector control = 1 first, then message address, data, vector control = 1 again), set the command register INTx disable bit (command half only, since the status half is write-one-to-clear), read every entry back, and clear Function Mask only if every entry reads masked (Linux's final state). It logs the capability, table and PBA locations, message control and the target. `max_pairs`/`vector_for_pair` give Linux's mapping (vector 0 admin, pair `i` uses `i + 1`, tx and rx CQ share it; a one-entry table makes a single pair share vector 0).
- `quack-ena/src/device.rs`: `probe_inner` (526) with `Switches` (488) so tests can turn MSI-X and the accel flags off; order after the LLQ step: `Msix::enable`, `enable_admin_interrupt` (978), queue pair reduction when the table is too small (log: `MSI-X: N vector(s) serve M queue pair(s) ... reducing X requested pair(s) to M`), `configure_rss_hash`, `step_create_queues` (1546, vector per pair at 1579, `create_cq` at 1379 sends it with interrupt mode). `step_admin_queue` writes `INTR_MASK` = 1 after the admin queue is up (951, Linux's polling mode); `enable_admin_interrupt` writes `INTR_MASK` = 0 and then `AENQ_HEAD_DB` (moved there from `step_admin_queue`, as Linux's `ena_com_admin_aenq_enable`). `EnaDevice::msix()` exposes the capability info. After queue creation the driver logs `MSI-X: PBA pending bits 0x...`.
- `quack-kernel/src/nic.rs` (`target::TargetHal`): holds all six BAR windows and the function's bus/device/function; implements `pci_config_read32/write32` and `bar_size`; `init_device` maps every memory BAR with a size (BAR2 stays write-combining, the others plain device memory; a failed or unassigned non-BAR0/2 mapping only disables MSI-X). `quack-kernel/src/platform.rs:181`: `pci_config_write32` next to `pci_config_read32`.

LLQ accel flags:
- `quack-ena/src/admin.rs:100-101`: `LLQ_ACCEL_DISABLE_META_CACHING`, `LLQ_ACCEL_LIMIT_TX_BURST`.
- `quack-ena/src/device.rs` `choose_llq` (1197): `SET_FEATURE(LLQ)` carries `enabled_flags` = supported flags that the TX path can honour. Unlike Linux it never enables an unsupported flag, and it drops `DISABLE_META_CACHING` when only one descriptor fits before the header (meta and packet descriptor would not share the first entry, which would break the one-entry-per-frame pool bound). `llq_settings` (1256) computes `max_entries_in_tx_burst` = device burst bytes / entry size, at least 1, 0 when the device sets no limit. `LlqSettings` gained `disable_meta_caching` and `max_entries_in_tx_burst`.
- `quack-ena/src/io.rs:175`: `TxMetaDesc::new` (plain metadata descriptor, as `ena_com_create_meta` with zero offload context) and `is_plain_meta`.
- `quack-ena/src/queue.rs`: `TxBurst` (124), LLQ entries start with the meta descriptor when `meta` is set and the packet descriptor loses `FIRST`; before writing an entry, if the budget is spent and entries are pending, the doorbell is rung first; every frame still rings its own doorbell, which resets the budget (`try_send`, 395). Host-memory TX is untouched.

#### How interrupts are kept from firing

1. Every MSI-X table entry is written with vector control bit 0 set (masked) before and after its message, and read back; Function Mask is kept set if any entry does not read back masked.
2. Quack never unmasks a vector and never writes a CQ interrupt unmask register (`cq_unmask`, which Linux writes in `ena_unmask_interrupt`), so the device does not signal CQ events at all. It only sets PBA pending bits for admin and AENQ events, which the driver logs.
3. The message address of every entry is a private 4 KiB page in host DMA memory (the sink), not a GIC distributor or ITS address, so even a message that escaped both layers would write the vector number into that page and never reach the GIC. No GIC or ITS programming is needed: with the entries masked nothing is sent, and with the sink nothing could be misdirected. A zero address was rejected as unsafe, because without an IOMMU a device write to physical address 0 may hit RAM.
4. INTx is disabled in the command register.
5. After the setup the admin interrupt is unmasked (`INTR_MASK` = 0, as before this change on t4g and as Linux ends up), but its vector 0 entry is masked.

#### Mock and tests

- `quack-ena/src/mock.rs`: a PCI function with a power management capability and an MSI-X capability (`MockConfig::msix_table_size`, default 32, 0 removes it), table and PBA in BAR1, command register 0x0016, entries starting unmasked (stricter than the PCI reset value, so masking is observable); `MockHal::msix_state`, `pci_command`, `admin_intr_writes`, `tx_doorbells`, `max_entries_per_doorbell`, `tx_rule_faults`, `llq_memory`. `MockConfig::llq_accel` and `llq_dev_burst_bytes` advertise accel flags (default off, so t4g-like runs are unchanged); `SET_FEATURE(LLQ)` rejects flags that were not offered. Under `C7gCqRule::ReferenceHandshake` the CQ is also rejected (status 6) unless MSI-X is enabled, interrupt mode is set and the vector exists in the table, and unless every offered accel flag was enabled when LLQ was configured. These two rules are hypotheses taken from the references and the console, not measured on hardware. The LLQ TX path of the mock parses the metadata descriptor, requires a plain one with the right phase and no `FIRST` on the packet descriptor when `DISABLE_META_CACHING` is enabled, and refuses (error completion, nothing on the wire, counted) entries beyond the device burst between two doorbells.
- `device.rs` tests: `c7g_needs_both_msix_and_llq_accel` (passes with both, status 6 without either or both; `c7g_accepts_cq_after_reference_handshake` still passes with both), `msix_enabled_with_every_entry_masked_before_the_first_cq`, `cq_vectors_follow_linux_pair_mapping_with_interrupt_mode`, `queue_pairs_are_reduced_to_the_msix_table`, `without_msix_capability_cqs_keep_vector_minus_one`, `admin_interrupt_follows_linux_order`, `llq_accel_flags_are_requested_when_supported`, `accel_choice_follows_support_and_layout`. `queue.rs` tests: `llq_sends_a_meta_descriptor_with_every_packet` (several ring laps, checks the bytes in BAR2), `device_refuses_packets_without_meta_descriptor`, `llq_doorbells_stay_inside_the_burst_budget`, `exhausted_burst_budget_rings_the_doorbell_first`, `device_refuses_entries_beyond_its_burst`, `burst_budget_accounting`, `host_tx_is_unchanged_by_the_accel_flags`.

#### Preservation changes (documented)

- `quack-ena/tests/prop_preservation.rs` `cq_descriptors_and_outcomes_unchanged`: the `msix_vector` assertion changed. With an MSI-X capability the vector is `pair + 1` (shared by the pair's tx and rx CQ); a function without the capability still gets `0xFFFFFFFF`, so the original bytes are preserved for that case, and a new `msix` input covers both. `cq_caps_1` 0x20, `cq_caps_2` (2 TX, 4 RX words), depth, ring alignment, TX-before-RX order and the status logging properties are untouched. The change is the one intentional change to the CREATE_CQ bytes (requirements 3.1 and 3.6 keep the entry sizes and flags; the vector is the bug fix itself, so 2.1 takes precedence).
- Other behaviour changes visible on t4g: MSI-X is enabled with all entries masked and INTx disabled; `INTR_MASK` is written 1 then 0 and `AENQ_HEAD_DB` moves from right after the admin queue setup to after the LLQ step. Host-memory TX, RX CQ 4 words, TX CQ 2 words and the log lines for failed commands are unchanged. The accel flags only apply when LLQ is negotiated and offered with them (t4g offers no LLQ).

#### Risks

- t4g now runs a real vector with interrupt mode and MSI-X enabled, which no earlier run exercised; the three references do it on t4g-class devices, but it is unverified here. If t4g regresses, the MSI-X setup is the first suspect.
- The device may check the vector entry beyond "enabled" (for example an unmasked vector, as Linux has at `CREATE_CQ` time after `request_irq`). Entries are deliberately left masked. If c7g still returns status 6, the next experiment is unmasking the entries (the sink page keeps that safe) and writing no unmask register.
- `INTR_MASK` ends at 0 as in Linux, so the device may raise the admin vector; it is masked and pends in the PBA.
- The accel rule in the mock (flags required when offered) comes from issue 368 and Linux's unconditional request; whether c7g enforces it at `CREATE_CQ` is unknown.
- BAR1 is mapped for every ENA function now. A device whose MSI-X table sits in an unmapped or unassigned BAR gets no MSI-X and the old behaviour.
- The burst guard is rarely taken: each frame rings its own doorbell, so the budget (2 entries on c7g) is never exhausted in normal operation.

#### Next c7g console

Expected lines, in order: `admin queue: ...`, device attributes, LLQ offer, `LLQ: entry 256 B, 2 desc(s) before header, ..., accel enabled 0x3 (meta descriptor per packet yes, burst limit 2 entries)`, `MSI-X: capability at 0x.., N vector(s), table BARb+0x.., PBA BARb+0x..; message control `0x8000 | (N - 1)` (enabled 1, function mask 0), all entries masked, ...`, optionally `MSI-X: ... reducing ...`, the RSS line, `queue pair 0: MSI-X vector 0x1, tx SQ ... rx ...` and the `ready:` line with `tx LLQ`, then `MSI-X: PBA pending bits 0x...`. A failing CQ would print `msix 0x1` in the `CREATE_CQ dir tx queue 0 cq_caps_1 0x20 ...` diagnostic and the PCI command should read `0x0416` in the after-failure dump. If `CREATE_CQ` still returns status 6, the PCI line plus the MSI-X line show whether enabling took effect (message control and command register as read back), and the PBA line shows whether any vector fired.

### Run 5: probe matrix

Console `/tmp/ena-probe2-c7g.xlarge-console.txt` (c7g.xlarge, AMI `ami-0adc4314555f8170a`, snapshot `snap-03cbe72665c0cafdf`, name `quack-ena-probe2-1798735497`, instance `i-0c714d696b4fb3933`, terminated after reading the console; the AMI stays registered). The image was built with the `ena-probe` feature only (no `qemu`: kernel entry 0x40200000, no "no virtio-net device found" string).

The `ena-probe` feature of `quack-ena` (as run; the `hostinfo` knob below was removed afterwards because Linux host info is now the default, so the current matrix has 18 attempts over the other five knobs) (passed through `quack-kernel` and `quack-app`; `QUACK_KERNEL_FEATURES=ena-probe`) runs the normal bring-up first. If a `CREATE_CQ` is rejected, it resets the device (`DEV_CTL` reset, wait for `DEV_STS`), repeats the bring-up from the admin queue with another combination of knobs (one queue pair each), logs one line per attempt, re-masks every MSI-X entry after each attempt, and recycles DMA buffers (`Recycler` in `quack-ena/src/probe.rs`). After the matrix it resets once more and boots with the first combination that created queues. Knobs, each checked against the Linux driver (tag `ena_linux_3.0.0`):

| Knob | What it does | Linux source |
|---|---|---|
| `unmask` | Unmask MSI-X entries of the admin vector and the I/O vectors before `CREATE_CQ`. The messages still go to the private sink page; no CQ interrupt unmask register is written. | `ena_up` requests the I/O IRQs before `create_queues_with_size_backoff` |
| `hostinfo` | `os_type` 1 (Linux), `kernel_ver` 0x60166 (6.1.102), `kernel_ver_str` "#1 SMP Tue Oct  1 12:00:00 UTC", `os_dist_str` "6.1.102-108.177.amzn2023.aarch64", `driver_version` 3.0.0 with module type 'g' (0x67000003), `driver_supported_features` 0x3de (RX_OFFSET, INTERRUPT_MODERATION, RX_BUF_MIRRORING, RSS_CONFIGURABLE_FUNCTION_KEY, RX_PAGE_REUSE, TX_IPV6_CSUM_OFFLOAD, PHC, DEBUG_AREA_EXT). Quack's normal values: `os_type` 3 (DPDK), strings "quack", version 1.0.0, features 0x12. | `ena_config_host_info` (`ena_netdev.c` 3584-3633) |
| `depth` | tx 512 with 256 B LLQ entries (else 1024), rx 1024, CQ the same size as its SQ (normal: 256 for both). | `ena_calc_io_queue_size`, `ENA_DEFAULT_RING_SIZE` 1024, `ENA_DEFAULT_WIDE_LLQ_RING_SIZE` 512 |
| `llqv2` | `GET_FEATURE(LLQ)` with feature version 2 (normal: 1); `SET_FEATURE(LLQ)` echoes the device's version. | `ena_com_get_dev_attr_feat` (`ena_com.c` 2490) |
| `gets` | The read-only GETs Linux sends and quack skips: `STATELESS_OFFLOAD_CONFIG` and `HW_HINTS` after the device attributes, `INTERRUPT_MODERATION` before MSI-X. Each only when the device advertises it. | `ena_com_get_dev_attr_feat`, `ena_com_init_interrupt_moderation` |
| `entry128` | Pick 128 B LLQ entries instead of the recommended 256 B. | `ena_set_llq_configurations` default |

Matrix (24 attempts): baseline, each knob alone, all knobs except `entry128` (the Linux-like set), all knobs, then the 15 pairs. `ena_com_set_dev_mtu` placement was not a knob: quack already sets the MTU after the queues, and Linux 3.0.0 only calls it from `ena_change_mtu`.

Results, verbatim from the console:

```
ena-probe: attempt 1/24 [unmask=0 hostinfo=0 depth=0 llqv2=0 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 2/24 [unmask=1 hostinfo=0 depth=0 llqv2=0 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 3/24 [unmask=0 hostinfo=1 depth=0 llqv2=0 gets=0 entry128=0] -> queues created
ena-probe: attempt 4/24 [unmask=0 hostinfo=0 depth=1 llqv2=0 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 5/24 [unmask=0 hostinfo=0 depth=0 llqv2=1 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 6/24 [unmask=0 hostinfo=0 depth=0 llqv2=0 gets=1 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 7/24 [unmask=0 hostinfo=0 depth=0 llqv2=0 gets=0 entry128=1] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 8/24 [unmask=1 hostinfo=1 depth=1 llqv2=1 gets=1 entry128=0] -> queues created
ena-probe: attempt 9/24 [unmask=1 hostinfo=1 depth=1 llqv2=1 gets=1 entry128=1] -> queues created
ena-probe: attempt 10/24 [unmask=1 hostinfo=1 depth=0 llqv2=0 gets=0 entry128=0] -> queues created
ena-probe: attempt 11/24 [unmask=1 hostinfo=0 depth=1 llqv2=0 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 12/24 [unmask=1 hostinfo=0 depth=0 llqv2=1 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 13/24 [unmask=1 hostinfo=0 depth=0 llqv2=0 gets=1 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 14/24 [unmask=1 hostinfo=0 depth=0 llqv2=0 gets=0 entry128=1] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 15/24 [unmask=0 hostinfo=1 depth=1 llqv2=0 gets=0 entry128=0] -> queues created
ena-probe: attempt 16/24 [unmask=0 hostinfo=1 depth=0 llqv2=1 gets=0 entry128=0] -> queues created
ena-probe: attempt 17/24 [unmask=0 hostinfo=1 depth=0 llqv2=0 gets=1 entry128=0] -> queues created
ena-probe: attempt 18/24 [unmask=0 hostinfo=1 depth=0 llqv2=0 gets=0 entry128=1] -> queues created
ena-probe: attempt 19/24 [unmask=0 hostinfo=0 depth=1 llqv2=1 gets=0 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 20/24 [unmask=0 hostinfo=0 depth=1 llqv2=0 gets=1 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 21/24 [unmask=0 hostinfo=0 depth=1 llqv2=0 gets=0 entry128=1] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 22/24 [unmask=0 hostinfo=0 depth=0 llqv2=1 gets=1 entry128=0] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 23/24 [unmask=0 hostinfo=0 depth=0 llqv2=1 gets=0 entry128=1] -> CREATE_CQ status 6 (unknown error)
ena-probe: attempt 24/24 [unmask=0 hostinfo=0 depth=0 llqv2=0 gets=1 entry128=1] -> CREATE_CQ status 6 (unknown error)
ena-probe: continuing boot with [unmask=0 hostinfo=1 depth=0 llqv2=0 gets=0 entry128=0] (full reset, 4 queue pair(s))
```

Conclusion: `hostinfo` is the only knob that matters. Every attempt with it created queues (3, 8, 9, 10, 15, 16, 17, 18) and every attempt without it got status 6 at the first `CREATE_CQ`, whatever the other knobs were (unmask, depth, LLQ v2, the extra GETs, 128 B entries). The MSI-X unmask hypothesis from Run 4 is ruled out. The final bring-up with `hostinfo` alone created all four queue pairs on the first try: `MSI-X vector 0x1..0x4`, tx LLQ (256 B entries, accel 0x3), RSS Toeplitz with a 2^7 table, MTU 9001, then DHCP leased 172.31.27.130/20 and the QUIC and TCP listeners started on all four cores (rx 6, tx 3 on queue 0 at the first stats line). PBA pending bits 0x1 (the admin vector, masked) as before. No HTTP client ran against it.

Side observations: with the Linux host info the device advertises `supported features 0x14305df6` instead of `0x14205df6` (bit 20, `INTERRUPT_MODERATION`, appears). The CQ head doorbell offset in the `CREATE_CQ` response reads 0x0 for every CQ on c7g (tx and rx), and rx CQ interrupt unmask offsets are 0x10c8-style values; both the t4g and c7g paths poll the CQ by phase bit, and rx/tx worked, so this is only noted. `rx depth` from `MAX_QUEUES_EXT` varied between attempts (8192, 2048) with the same host info state; it is not used above 1024.

Which host info field the device checks is not isolated: `hostinfo` changes `os_type`, both strings, `kernel_ver`, `driver_version` and `driver_supported_features` together. Next narrowing step (not done): bisect those fields, starting with `os_type` (3 to 1) and `driver_supported_features` (0x12 to 0x3de), since both Linux-only values are the likeliest. Resolution: the Linux host info is the default (see Root cause (confirmed)); the probe code stays behind the `ena-probe` feature.

### Exploration test (host side)
`quack-ena/src/device.rs` tests `c7g_accepts_cq_interrupt_mode_without_vector`, `c7g_accepts_two_word_tx_cq` and `c7g_accepts_cq_depth_256` ran `EnaDevice::probe` against `MockConfig { c7g_cq_rule: Some(..) }` (`C7gCqRule` in `quack-ena/src/mock.rs`). All three failed on unfixed code with `DeviceError { step: CreateQueues, status: 6 }`.
Task 3.1 removed them: the hardware probe disproved the rules they encode (descriptor fields), and no driver change could make a device with those rules accept quack's unchanged descriptor. They are replaced by `c7g_accepts_cq_after_reference_handshake`, which uses `C7gCqRule::ReferenceHandshake`: the mock rejects every CREATE_CQ with status 6 unless `HOST_ATTR_CONFIG` came before `DEVICE_ATTRIBUTES` with `RX_OFFSET | RSS_CONFIGURABLE_FUNCTION_KEY` declared, and no MTU was set before the first CREATE_CQ. Under the rule the mock also hides the LLQ feature bit when the device attributes are read first, as c7g did. The test fails on the pre-fix sequence and passes on the fixed one.

### Examples

- c7g.xlarge, TX CQ, depth 256, 2 words, interrupt mode, vector -1: expected status 0, actual status 6.
- t4g, same descriptor: status 0 (commit 03adbc3).
- t4g, TX SQ bound to a 4-word CQ: status 6 (documented in the `cq_entry_words` comment), which is why TX uses 2 words.
- Edge: RX CQ (4 words) on c7g has not been observed because TX CQ creation runs first. It may fail too.

## Expected Behavior

### Preservation Requirements

**Unchanged Behaviors:**
- t4g boots, creates all queues and serves HTTP/3, HTTP/2 and HTTP/1.1
- The mock device accepts and rejects the same descriptors as before for existing tests
- Failed admin commands log status code plus `status_name`
- LLQ negotiation and host-memory fallback are unchanged
- RX CQ entry size (4 words) and SQ descriptor fields are unchanged unless Task 1 shows RX also needs a change

**Scope:**
All inputs outside the confirmed bug condition (other device generations, other CQ directions, other descriptor fields) must produce byte-identical `CreateCqCmd` values.

## Hypothesized Root Cause

> Superseded by "Root cause (confirmed on hardware, Run 5)". None of the descriptor hypotheses below was the cause; hypothesis 4 (missing negotiation) was closest, and the missing piece was Linux-style host information.

Ordered by likelihood. The Linux header documents "valid values: 4, 8" for `cq_entry_size_words`, yet Linux and DPDK send 2 for TX (`ena_com_create_io_cq` uses the CDESC size), so the header is not authoritative for the device.

1. **Interrupt mode with no valid MSI-X vector**: The driver sets `interrupt_mode_enabled` and passes -1 (the DPDK convention for polled queues). Newer firmware may validate the vector when interrupt mode is on. Candidates: clear the interrupt-mode bit for polled CQs (header: "otherwise - polling"), or send vector 0.
2. **2-word TX CQ entries**: A newer device generation may require a larger minimum entry (4 words) or a separate TX completion format. This conflicts with the t4g evidence, so it would imply the two generations differ.
3. **Depth above a per-CQ limit**: Depth 256 might exceed `max_tx_cq_depth` on c7g. The driver takes `min(max_tx_sq_depth, max_tx_cq_depth)` from `MAX_QUEUES_EXT`, which makes this unlikely. The status would normally be 5.
4. **Missing feature negotiation before queue creation**: A feature that t4g treats as optional (for example host attributes, AENQ config, or a required SET_FEATURE) may be mandatory on c7g.
5. **Ring placement or DMA constraints**: The address passes the width check (CAPS 0x3028 decodes to a 48-bit DMA width, 2 s reset timeout) and is 4 KiB aligned, so this is the least likely.

## Correctness Properties

Property 1: Bug Condition - c7g accepts the CREATE_CQ descriptor

_For any_ `CreateCqRequest` where the bug condition holds (isBugCondition returns true), the fixed `create_cq` SHALL build a descriptor that the device (real c7g, or the mock configured with the c7g acceptance rule) completes with status 0, returning a valid CQ index and head doorbell offset, and queue creation SHALL continue to SQ creation.

**Validates: Requirements 2.1, 2.2, 2.3**

Property 2: Preservation - other devices and queue types are unchanged

_For any_ `CreateCqRequest` where the bug condition does NOT hold (isBugCondition returns false), the fixed `create_cq` SHALL produce the same `CreateCqCmd` bytes and the same outcome as the original function, preserving t4g bring-up, RX CQ creation, status naming and the mock device's behaviour.

**Validates: Requirements 3.1, 3.2, 3.3, 3.4, 3.5, 3.6**

## Fix Implementation

### Changes Required

> Superseded: the changes actually made are listed under "Root cause (confirmed on hardware, Run 5)" and Runs 3 and 4. The `create_cq` descriptor is unchanged, so the candidates A to C below were not applied.

Assuming the root-cause analysis holds. Do not edit code until Task 1 identifies the field.

**File**: `quack-ena/src/device.rs`

**Function**: `create_cq`

**Specific Changes**:
1. **Diagnostics first**: On failure, log direction, queue index, `cq_caps_1`, `cq_caps_2`, `msix_vector`, depth, the device depth limit, and ring address (Req 2.2). The `status_name` mapping already matches Linux and stays as is.
2. **Candidate A (interrupt mode)**: Build `cq_caps_1` without `CQ_CAPS_1_INTERRUPT_MODE_ENABLED` for polled CQs, keeping `msix_vector` consistent with it. Update the comment that cites `ena_com_create_io_cq`.
3. **Candidate B (entry size)**: If A fails, probe 4-word TX CQ entries on c7g. The TX completion descriptor parsing in `io.rs` (`TX_CDESC_SIZE`) and the compile-time asserts at ~lines 1496-1497 would need to follow, and t4g must still get 2 words.
4. **Candidate C (negotiation)**: If A and B fail, compare the admin command sequence with Linux `ena_com_init`/`ena_up` and DPDK `ena_com_create_io_queue` and add the missing step.
5. **Gate by evidence, not by instance name**: Prefer a descriptor that both t4g and c7g accept. Add a retry/fallback keyed on the failing status only if no single descriptor works.
6. **Mock**: Extend `MockConfig` in `quack-ena/src/mock.rs` (`create_cq`, ~line 947) with the c7g rule so host tests reproduce the failure before the fix.

## Testing Strategy

### Validation Approach

Surface the failure on unfixed code with a mock that encodes the confirmed c7g rule, then confirm the same descriptor logic on both real instance types.

### Exploratory Bug Condition Checking

**Goal**: Identify which descriptor field c7g rejects, before changing the driver.

**Test Plan**: Add a mock rule for each hypothesis in turn and assert `create_cq` succeeds. On hardware, build instrumented images (diagnostic logging only, then one candidate change at a time) and read the serial console. Run on UNFIXED code first.

**Test Cases**:
1. **Interrupt-mode rule**: Mock rejects interrupt mode with vector -1 (will fail on unfixed code)
2. **Entry-size rule**: Mock rejects 2-word TX CQ (will fail on unfixed code)
3. **Depth rule**: Mock rejects depth above a lowered CQ limit (may fail on unfixed code)
4. **Hardware probe**: c7g.xlarge boot with diagnostics shows the exact failing descriptor (will fail on unfixed code)

**Expected Counterexamples**:
- `create_cq` returns `CmdError::Status(6)` for TX, depth 256, 2 words, interrupt mode, vector -1
- Possible causes: interrupt mode with invalid vector, entry size, missing prior negotiation

### Fix Checking

**Goal**: For all inputs where the bug condition holds, the fixed function gets status 0.

**Pseudocode:**
```
FOR ALL input WHERE isBugCondition(input) DO
  result := create_cq_fixed(input)
  ASSERT result.status = SUCCESS AND result.cq_head_db_register_offset != 0
END FOR
```

### Preservation Checking

**Goal**: For all inputs where the bug condition does NOT hold, the fixed function behaves like the original.

**Pseudocode:**
```
FOR ALL input WHERE NOT isBugCondition(input) DO
  ASSERT create_cq_original(input) = create_cq_fixed(input)
END FOR
```

**Testing Approach**: Property-based testing (proptest, already used in `quack-ena/tests/prop_ring.rs` and `prop_budget.rs`) over queue pair counts, depths and directions against the mock, plus a golden-bytes check of `CreateCqCmd` for the t4g configuration.

**Test Plan**: Capture the `CreateCqCmd` bytes and queue outcomes from the mock on unfixed code for non-c7g configs, then assert they are unchanged.

**Test Cases**:
1. **t4g descriptor preservation**: Command bytes for the t4g-style mock config are unchanged
2. **RX CQ preservation**: RX CQ stays 4 words with the same flags
3. **Error logging preservation**: Status 6 still logs "unknown error"

### Unit Tests

- `create_cq` descriptor bytes per direction
- Failure log includes direction, index, flags, vector and limit
- Mock c7g rule rejects the old descriptor and accepts the new one

### Property-Based Tests

- For any pair count and depth within limits, init succeeds on both mock profiles (t4g-like and c7g-like)
- For any non-bug-condition config, the `CreateCqCmd` equals the original

### Integration Tests

- `cargo test -p quack-ena` and workspace CI checks (`scripts/ci-checks.sh`)
- Hardware: `INSTANCE_TYPE=c7g.xlarge scripts/graviton-validate.sh` with `AMI_ID`, `SUBNET_ID`, `SECURITY_GROUP` and `CLIENT_HOST` set, then `INSTANCE_TYPE=t4g.xlarge` for regression (the script needs the HTTP/3 responses, the ENA queue line and per-queue rx counters)
