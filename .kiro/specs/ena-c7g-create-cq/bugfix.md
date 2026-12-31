# Bugfix Requirements Document

## Introduction

On a c7g.xlarge Graviton instance (AMI ami-030768be1b3b191e9, built without the `qemu` feature), the `quack-ena` driver fails to bring up the network. PCI probe, reset, admin queue setup, device attributes and MTU 9001 succeed. LLQ is reported unsupported, so the driver falls back to host-memory TX queues. The first admin `CREATE_CQ` (opcode 3, 2-word entries, depth 256, the TX completion queue) then fails with status 6, extended status 0x0, and init aborts at step `CreateQueues`. The image never serves traffic. The same driver booted on t4g (commit 03adbc3), so the failure is specific to the c7g device generation, and other Nitro Graviton types may be affected.

Observed console output:

```
ena: admin CREATE_CQ (opcode 3) id 6 failed: status 6 (unknown error), extended status 0x0
ena:   (CREATE_CQ depth 256 entry 2 words ring 0x7c0e2000)
*** FATAL: ENA init failed at step CreateQueues: device status 6
```

Register dump: `DEV_STS=0x00000001` (ready), `CAPS=0x00003028`.

Note on the reported status name: status 6 is `ENA_ADMIN_UNKNOWN_ERROR` in the Linux `ena_admin_aq_completion_status` enum (5 is `ILLEGAL_PARAMETER`). The driver's "unknown error" label is therefore correct and is not a defect.

## Bug Analysis

### Current Behavior (Defect)

1.1 WHEN the driver issues the first `CREATE_CQ` on a c7g.xlarge instance (host-memory TX placement, 2-word entries, depth 256, interrupt mode flag set, `msix_vector` = 0xFFFFFFFF) THEN the device completes the command with status 6 and the driver aborts initialisation with `FATAL: ENA init failed at step CreateQueues`

1.2 WHEN `CREATE_CQ` fails during queue creation THEN the driver logs only the depth, entry words and ring address, not the queue direction or index, the CQ flags and MSI-X vector sent, or the device queue limits, so the cause cannot be narrowed from the console alone

1.3 WHEN init fails at `CreateQueues` THEN the system never reaches DHCP, the poller or the HTTP/3 listener, so `scripts/graviton-validate.sh` with `INSTANCE_TYPE=c7g.xlarge` cannot see the boot line, the ENA queue-created line or any HTTP/3 response

### Expected Behavior (Correct)

2.1 WHEN the driver issues `CREATE_CQ` on a c7g.xlarge instance or another Nitro Graviton type THEN the system SHALL have registered Linux-style host information (`os_type` Linux, Linux kernel and driver version encoding and strings, `driver_supported_features` 0x3de) beforehand, so the device accepts the unchanged CQ descriptor and the command completes with status 0 and returns a CQ index and head doorbell offset (confirmed on c7g.xlarge: the descriptor was never at fault, the DPDK-style host info was)

2.2 WHEN `CREATE_CQ` fails THEN the system SHALL log the queue direction and index, the cq_caps bytes, the MSI-X vector, the depth against the device limit, and the ring address, together with the status and extended status

2.3 WHEN the image boots on c7g.xlarge THEN the system SHALL create all IO queues, reach the ENA queue-created log line, and answer HTTP/3 requests so that `scripts/graviton-validate.sh` with `INSTANCE_TYPE=c7g.xlarge` passes

### Unchanged Behavior (Regression Prevention)

3.1 WHEN the image boots on t4g (the instance type of commit 03adbc3) THEN the system SHALL CONTINUE TO create all IO queues and serve HTTP/3 and, with `[tcp]` enabled, HTTP/1.1 and HTTP/2

3.2 WHEN the driver runs against the software device model in `quack-ena/src/mock.rs` (including the existing rule that a TX SQ needs an 8-byte CQ entry) THEN the system SHALL CONTINUE TO pass all existing `quack-ena` unit and property tests

3.3 WHEN an admin command fails with any status THEN the system SHALL CONTINUE TO log the status code with its name from `status_name` (6 stays "unknown error") and the extended status

3.4 WHEN the device offers LLQ THEN the system SHALL CONTINUE TO follow the existing LLQ negotiation and fall back to host-memory TX queues when it is rejected or unusable

3.5 WHEN the build uses the `qemu` feature THEN the system SHALL CONTINUE TO use virtio-net and not touch the ENA CQ creation path

3.6 WHEN RX CQs and SQs are created on a device that accepts them THEN the system SHALL CONTINUE TO use 4-word RX CQ entries and the existing SQ descriptor fields
