# Requirements Document

## Introduction

QUACK (QUIC Unikernel Application) is a Rust unikernel that boots directly on AWS Nitro-based Graviton (aarch64) EC2 instances. It has no operating system, no filesystem, and no user/kernel split. A single image contains the kernel runtime, an Elastic Network Adapter (ENA) driver, a network stack, a QUIC and HTTP/3 server, and one or more web service modules. Web services are built modularly using a combination of axum, tokio, and quiche. The initial prototype serves static content packaged into the image and held in memory.

The ENA driver is written in Rust, using the reference C driver at https://github.com/amzn/amzn-drivers as the specification of the device interface.

This document covers the initial prototype. Items outside the prototype are listed under Requirement 13.

## Glossary

- **QUACK**: The QUIC Unikernel Application. The complete bootable image, including the Kernel_Runtime, ENA_Driver, Network_Stack, QUIC_Server, and Service_Modules.
- **Kernel_Runtime**: The part of QUACK that runs from reset to the first Service_Module. It handles early boot, exception vectors, interrupts, timers, memory management, PCI enumeration, and the async executor.
- **Image**: The single bootable binary artifact produced by the Build_System.
- **AMI**: An Amazon Machine Image from which an EC2_Instance boots.
- **EC2_Instance**: An AWS Nitro-based Graviton (aarch64) virtual machine running an Image.
- **ENA_Driver**: The Rust driver within QUACK for the AWS Elastic Network Adapter PCI device.
- **ENA_Admin_Queue**: The ENA control channel used to configure the device and create I/O queues.
- **ENA_IO_Queue**: A transmit or receive submission and completion queue pair used to move packets.
- **Network_Stack**: The IP-layer component providing Ethernet framing, ARP, IPv4, ICMP echo, UDP, and DHCP client.
- **QUIC_Server**: The component that terminates QUIC connections using quiche over UDP sockets provided by the Network_Stack.
- **HTTP3_Layer**: The component that carries HTTP/3 requests and responses between QUIC_Server connections and the Service_Router.
- **Service_Router**: The axum Router that dispatches HTTP requests to registered Service_Modules.
- **Service_Module**: A Rust crate that exposes an axum Router and is linked into the Image at build time.
- **Executor**: The tokio-compatible async runtime within the Kernel_Runtime that schedules tasks on one or more CPU cores.
- **Static_Content_Store**: The read-only in-memory store of resources embedded in the Image at build time.
- **Resource**: A named byte sequence with a content type held in the Static_Content_Store.
- **Build_System**: The Cargo-based tooling that compiles Service_Modules, packages Resources, and produces the Image and AMI.
- **Memory_Manager**: The Kernel_Runtime component that manages the page tables, the physical page allocator, and the heap.
- **Console**: The diagnostic output channel. On EC2 this is the serial console.
- **Client**: A remote HTTP/3 peer.
- **TLS_Credentials**: The certificate chain and private key QUIC_Server uses for the TLS 1.3 handshake.

## Requirements

### Requirement 1: Boot on Graviton Nitro instances

**User Story:** As an operator, I want QUACK to boot as the only software on a Graviton EC2 instance, so that I can run a web service without a general-purpose operating system.

#### Acceptance Criteria

1. WHEN an EC2_Instance is started from an AMI containing an Image, THE Kernel_Runtime SHALL begin executing the Image and reach the first Service_Module without an intervening operating system.
2. THE Kernel_Runtime SHALL target the aarch64 architecture.
3. WHEN the Kernel_Runtime starts, THE Kernel_Runtime SHALL discover system memory, interrupt controller, timer, and PCI configuration from the firmware-provided hardware description.
4. WHEN the Kernel_Runtime has completed initialization, THE Console SHALL emit a line stating the Image version and the time elapsed since reset.
5. IF the Kernel_Runtime encounters an unrecoverable fault during boot, THEN THE Kernel_Runtime SHALL write the fault type and program counter to the Console and halt the CPU.
6. WHEN an EC2_Instance receives a shutdown request through the EC2 control plane, THE Kernel_Runtime SHALL stop accepting new connections and power off the EC2_Instance.

### Requirement 2: No filesystem

**User Story:** As an operator, I want QUACK to contain no filesystem or block storage support, so that the attack surface and image size stay small.

#### Acceptance Criteria

1. THE QUACK SHALL contain no filesystem implementation and no block device driver.
2. THE QUACK SHALL expose no API to Service_Modules for opening, reading, or writing files by path.
3. THE QUACK SHALL read all runtime content from the Image or from the network.
4. WHILE an EC2_Instance is running, THE QUACK SHALL keep all mutable state in memory.

### Requirement 3: Memory management

**User Story:** As a developer, I want a working heap and memory protection, so that I can use standard Rust allocation patterns in Service_Modules.

#### Acceptance Criteria

1. WHEN the Kernel_Runtime starts, THE Memory_Manager SHALL enable the MMU with page tables that map kernel code as read-only and executable, kernel read-only data as read-only and non-executable, and all other memory as non-executable.
2. THE Memory_Manager SHALL provide a global heap allocator that supports the Rust `alloc` crate.
3. THE Memory_Manager SHALL provide physically contiguous, DMA-capable buffers to the ENA_Driver.
4. IF a heap allocation cannot be satisfied, THEN THE Memory_Manager SHALL invoke the Rust allocation error handler and THE Kernel_Runtime SHALL write a diagnostic to the Console.
5. IF an access to an unmapped address occurs, THEN THE Kernel_Runtime SHALL write the faulting address to the Console and halt the faulting CPU.

### Requirement 4: ENA device initialization

**User Story:** As a developer, I want a Rust ENA driver, so that QUACK can send and receive Ethernet frames on Nitro instances.

#### Acceptance Criteria

1. WHEN the Kernel_Runtime enumerates PCI devices, THE ENA_Driver SHALL identify ENA devices by the Amazon PCI vendor ID and the ENA PCI device IDs.
2. WHEN an ENA device is identified, THE ENA_Driver SHALL map the device registers and reset the device.
3. WHEN the device reset completes, THE ENA_Driver SHALL create the ENA_Admin_Queue and negotiate device features through it.
4. WHEN the ENA_Admin_Queue is operational, THE ENA_Driver SHALL read the device MAC address, maximum transmission unit, and queue limits.
5. WHEN the device attributes have been read, THE ENA_Driver SHALL create at least one transmit ENA_IO_Queue and one receive ENA_IO_Queue.
6. IF the device does not respond to reset or an ENA_Admin_Queue command within a timeout, THEN THE ENA_Driver SHALL write the failing step to the Console and report an initialization failure to the Kernel_Runtime.
7. IF no ENA device is found, THEN THE Kernel_Runtime SHALL write a diagnostic to the Console and halt.

### Requirement 5: ENA packet I/O

**User Story:** As a developer, I want reliable packet transmit and receive, so that the Network_Stack can build on it.

#### Acceptance Criteria

1. WHEN the Network_Stack submits an Ethernet frame for transmission, THE ENA_Driver SHALL place it on a transmit ENA_IO_Queue and notify the device.
2. WHEN the device completes a transmission, THE ENA_Driver SHALL release the associated transmit buffer.
3. WHEN the device delivers a frame to a receive ENA_IO_Queue, THE ENA_Driver SHALL pass the frame to the Network_Stack and replenish the receive descriptor.
4. WHILE a transmit ENA_IO_Queue is full, THE ENA_Driver SHALL report back-pressure to the Network_Stack instead of dropping the frame silently.
5. IF the device reports an error completion for a frame, THEN THE ENA_Driver SHALL increment an error counter and release the buffer.
6. WHEN the device raises a completion interrupt or the driver polls a completion queue, THE ENA_Driver SHALL process all available completions within a bounded batch size so that other tasks on the Executor are not starved.
7. THE ENA_Driver SHALL expose counters for transmitted frames, received frames, dropped frames, and error completions.
8. WHERE multiple ENA_IO_Queue pairs are available, THE ENA_Driver SHALL distribute received flows across them using the device receive-side scaling feature.

### Requirement 6: Network stack

**User Story:** As an operator, I want the instance to acquire an address and answer on the network, so that Clients can reach it inside a VPC.

#### Acceptance Criteria

1. WHEN the ENA_Driver reports the link is ready, THE Network_Stack SHALL obtain an IPv4 address, subnet mask, default gateway, and DNS servers through DHCP.
2. WHEN the Network_Stack receives an ARP request for its IPv4 address, THE Network_Stack SHALL send an ARP reply with the device MAC address.
3. WHEN the Network_Stack receives an ICMP echo request addressed to its IPv4 address, THE Network_Stack SHALL send an ICMP echo reply.
4. WHEN the Network_Stack receives a UDP datagram for a bound port, THE Network_Stack SHALL deliver it to the owning socket.
5. IF the Network_Stack receives a frame with an invalid checksum or a malformed header, THEN THE Network_Stack SHALL discard the frame and increment a drop counter.
6. IF the DHCP lease cannot be obtained within a timeout, THEN THE Network_Stack SHALL retry with exponential backoff and write each failure to the Console.
7. WHEN the DHCP lease reaches its renewal time, THE Network_Stack SHALL renew the lease without interrupting established connections.
8. WHEN the Network_Stack receives an IP datagram larger than the path MTU that cannot be fragmented, THE Network_Stack SHALL discard it.
9. THE Network_Stack SHALL provide an async UDP socket interface usable from Executor tasks.

### Requirement 7: Async runtime

**User Story:** As a developer, I want to write async Rust against tokio-style APIs, so that axum and quiche-based code runs with minimal changes.

#### Acceptance Criteria

1. THE Executor SHALL schedule async tasks, timers, and wake-ups on the available CPU cores.
2. THE Executor SHALL provide timer, spawn, channel, and synchronization primitives that Service_Modules use through a tokio-compatible interface.
3. THE Executor SHALL provide a monotonic clock derived from the architectural timer.
4. WHEN a task is ready to run, THE Executor SHALL poll the task within a bounded delay under normal load.
5. WHEN all tasks are idle, THE Executor SHALL put the CPU into a low-power wait state until the next interrupt or timer expiry.
6. IF a task panics, THEN THE Executor SHALL write the panic message and location to the Console and terminate only that task, unless the panic occurred in the Kernel_Runtime.
7. IF a panic occurs in the Kernel_Runtime, THEN THE Kernel_Runtime SHALL write the panic message and location to the Console and halt.

### Requirement 8: QUIC and HTTP/3 server

**User Story:** As an operator, I want the instance to serve HTTP/3 over QUIC, so that Clients get low-latency, multiplexed connections.

#### Acceptance Criteria

1. WHEN a Client sends a QUIC Initial packet to the configured UDP port, THE QUIC_Server SHALL accept the connection and complete a TLS 1.3 handshake using the TLS_Credentials.
2. THE QUIC_Server SHALL negotiate the `h3` ALPN protocol.
3. WHEN a QUIC connection is established, THE HTTP3_Layer SHALL decode HTTP/3 requests from request streams and pass each request to the Service_Router.
4. WHEN the Service_Router returns a response, THE HTTP3_Layer SHALL encode the response on the originating stream.
5. THE QUIC_Server SHALL serve multiple connections and multiple concurrent streams per connection.
6. WHEN a connection is idle longer than the configured idle timeout, THE QUIC_Server SHALL close the connection.
7. IF a Client sends a malformed QUIC packet, THEN THE QUIC_Server SHALL discard the packet and increment a drop counter.
8. IF a QUIC connection violates the HTTP/3 protocol, THEN THE QUIC_Server SHALL close the connection with the matching HTTP/3 error code.
9. WHERE address validation is enabled, THE QUIC_Server SHALL send a Retry packet and require a valid token before allocating connection state.
10. THE QUIC_Server SHALL enforce a configurable maximum number of concurrent connections and SHALL refuse new connections beyond the limit.
11. THE QUIC_Server SHALL source random numbers for handshakes and connection IDs from a hardware or seeded entropy source provided by the Kernel_Runtime.

### Requirement 9: TLS credentials

**User Story:** As an operator, I want to supply TLS credentials without a filesystem, so that Clients can authenticate the service.

#### Acceptance Criteria

1. THE Build_System SHALL embed the TLS_Credentials into the Image from paths given in the build configuration.
2. IF the TLS_Credentials are missing or cannot be parsed at boot, THEN THE QUIC_Server SHALL write the reason to the Console and refuse to start.
3. THE QUACK SHALL NOT write the TLS_Credentials private key to the Console.
4. WHERE a development build is selected, THE Build_System SHALL generate a self-signed certificate and embed it in the Image.

### Requirement 10: Modular web services

**User Story:** As a developer, I want to compose web services as separate modules, so that I can add or swap services without changing the platform.

#### Acceptance Criteria

1. THE QUACK SHALL define a Service_Module interface through which a module provides an axum Router and a mount path prefix.
2. WHEN the Image is built, THE Build_System SHALL link the set of Service_Modules named in the build configuration.
3. WHEN the Kernel_Runtime starts the Service_Router, THE Service_Router SHALL mount each configured Service_Module at its mount path prefix.
4. IF two Service_Modules declare overlapping mount path prefixes, THEN THE Build_System SHALL fail the build and name both modules.
5. WHEN a request path matches no mounted Service_Module, THE Service_Router SHALL return an HTTP 404 response.
6. THE Service_Module interface SHALL allow a module to be developed and unit-tested on a Linux host without the Kernel_Runtime.
7. THE Service_Module interface SHALL give modules access to the Executor, the monotonic clock, and the QUACK logging facility.

### Requirement 11: Static content service

**User Story:** As a site owner, I want to package static files into the Image and have QUACK serve them, so that I can host a static site without a filesystem.

#### Acceptance Criteria

1. WHEN the Image is built, THE Build_System SHALL read all files from the configured content directory and embed them as Resources in the Static_Content_Store.
2. THE Build_System SHALL assign each Resource a content type derived from its file extension, falling back to `application/octet-stream`.
3. THE Build_System SHALL compute an entity tag for each Resource from its bytes.
4. WHEN the Service_Router receives a GET request whose path matches a Resource, THE static content Service_Module SHALL return HTTP 200 with the Resource bytes, its content type, and its entity tag.
5. WHEN the Service_Router receives a GET request for a directory path that has an `index.html` Resource, THE static content Service_Module SHALL return that Resource.
6. WHEN the Service_Router receives a HEAD request for a matching Resource, THE static content Service_Module SHALL return the same headers as for GET and no body.
7. WHEN a request carries an `If-None-Match` header equal to the entity tag of the matching Resource, THE static content Service_Module SHALL return HTTP 304 with no body.
8. WHEN a request carries a single valid `Range` header for a matching Resource, THE static content Service_Module SHALL return HTTP 206 with the requested byte range.
9. IF a request path matches no Resource, THEN THE static content Service_Module SHALL return HTTP 404.
10. IF a request path contains `..` segments or an encoded equivalent, THEN THE static content Service_Module SHALL treat the path as a literal and SHALL NOT resolve it outside the Static_Content_Store namespace.
11. IF a request uses a method other than GET or HEAD, THEN THE static content Service_Module SHALL return HTTP 405 with an `Allow` header.
12. THE static content Service_Module SHALL serve Resources directly from the Image without copying them into the heap.
13. WHERE a Resource is stored precompressed, THE static content Service_Module SHALL return the compressed form when the request `Accept-Encoding` header permits it.

### Requirement 12: Build, packaging, and deployment

**User Story:** As a developer, I want a repeatable build that produces a deployable AMI, so that I can iterate quickly.

#### Acceptance Criteria

1. THE Build_System SHALL compile the Image for aarch64 from a Cargo workspace using a single documented command.
2. THE Build_System SHALL read a build configuration naming the Service_Modules, content directory, TLS_Credentials, listening port, and connection limits.
3. WHEN the Image has been built, THE Build_System SHALL provide a command that registers it as an AMI bootable on Graviton Nitro instance types.
4. THE Build_System SHALL provide a command that runs the Image under QEMU on aarch64 for local smoke testing.
5. THE Build_System SHALL produce byte-identical Images from identical sources, configuration, and toolchain versions.
6. WHEN the Image is built, THE Build_System SHALL report the Image size and the size of each embedded Resource category.
7. IF a build configuration value is missing or invalid, THEN THE Build_System SHALL fail with a message naming the value.

### Requirement 13: Observability and prototype scope

**User Story:** As an operator, I want basic diagnostics and a clearly bounded prototype, so that I can debug problems and know what is not yet supported.

#### Acceptance Criteria

1. THE QUACK SHALL provide a logging facility that writes leveled, timestamped lines to the Console.
2. WHEN the QUIC_Server accepts a connection or closes one, THE QUACK SHALL log the event with the peer address and connection duration.
3. THE QUACK SHALL expose an HTTP endpoint through a Service_Module that returns the ENA_Driver, Network_Stack, and QUIC_Server counters.
4. THE QUACK SHALL treat the following as outside the prototype: IPv6, dynamic loading of Service_Modules, persistent storage, live reconfiguration, and instance types without an ENA device. TCP, HTTP/1.1, and HTTP/2 are covered by the `tcp-alt-svc` spec (`.kiro/specs/tcp-alt-svc/requirements.md`), which amends this criterion.
5. WHILE the Console log rate exceeds a configured limit, THE QUACK SHALL drop excess log lines and count the drops.
