# Implementation Plan

- [x] 1. Write bug condition exploration test
  - **Property 1: Bug Condition** - c7g rejects the CREATE_CQ descriptor
  - **CRITICAL**: This test MUST FAIL on unfixed code - failure confirms the bug exists
  - **DO NOT attempt to fix the test or the code when it fails**
  - **NOTE**: This test encodes the expected behavior - it will validate the fix when it passes after implementation
  - **GOAL**: Surface counterexamples that identify which CREATE_CQ field c7g rejects
  - **Scoped PBT Approach**: Scope the property to the concrete failing case: TX CQ, host placement, depth 256, 2 words, interrupt mode set, `msix_vector` = 0xFFFFFFFF
  - Host side: add a c7g acceptance rule to the mock (`quack-ena/src/mock.rs` `create_cq`) for each hypothesis in the design (interrupt mode with vector -1, 2-word TX entry, depth limit) and assert `create_cq` returns status 0 for the bug-condition descriptor
  - Hardware side: build an image with extra CREATE_CQ failure logging only (direction, index, cq_caps_1, cq_caps_2, vector, depth vs limit, ring address) and boot it on c7g.xlarge. Record the console output
  - Run on UNFIXED code. **EXPECTED OUTCOME**: Test FAILS (status 6 for the bug-condition descriptor)
  - Document counterexamples and narrow `isBugCondition` in design.md to the confirmed field(s)
  - Mark task complete when the test is written, run, and the failure is documented
  - _Requirements: 1.1, 1.2, 1.3_

- [x] 2. Write preservation property tests (BEFORE implementing fix)
  - **Property 2: Preservation** - t4g, RX CQ, mock and logging behavior
  - **IMPORTANT**: Follow observation-first methodology
  - Observe on UNFIXED code: the `CreateCqCmd` bytes for TX (2 words) and RX (4 words) CQs in the t4g-style mock config, queue outcomes for varied pair counts and depths, and that status 6 logs "unknown error"
  - Write proptest tests (alongside `quack-ena/tests/prop_ring.rs` and `prop_budget.rs`) asserting those observations for all non-bug-condition configs
  - Run tests on UNFIXED code
  - **EXPECTED OUTCOME**: Tests PASS (confirms baseline behavior to preserve)
  - Mark task complete when tests are written, run, and passing on unfixed code
  - _Requirements: 3.1, 3.2, 3.3, 3.4, 3.5, 3.6_

- [x] 3. Fix for ENA CREATE_CQ failure on c7g

  - [x] 3.1 Implement the fix
    - Check the CREATE_CQ descriptor and the queue setup sequence against the reference drivers in https://github.com/amzn/amzn-drivers (Linux `kernel/linux/ena`: `ena_com.c`, `ena_admin_defs.h`, `ena_netdev.c`; also the FreeBSD and DPDK ENA drivers). Note how each sets `cq_caps_1`/`cq_caps_2`, the interrupt-mode bit, `msix_vector`, and the TX/RX entry size for host-memory placement, and which features they negotiate before creating queues
    - Improve CREATE_CQ failure logging in `create_cq` (`quack-ena/src/device.rs` ~lines 1159-1196). Leave `status_name` unchanged because status 6 is already named correctly
    - Apply the descriptor change confirmed by task 1, trying candidates in design order: polled CQ without the interrupt-mode bit, then a different TX entry size, then missing negotiation steps
    - Update the comments on `cq_entry_words` and `NO_MSIX_VECTOR` to match the confirmed behavior
    - Keep the t4g descriptor working; use a status-keyed fallback only if no single descriptor works on both
    - Update the mock `create_cq` so host tests encode the c7g rule
    - Do not edit anything outside `quack-ena` unless task 1 shows it is required
    - _Bug_Condition: isBugCondition(input) from design_
    - _Expected_Behavior: expectedBehavior(result) from design_
    - _Preservation: Preservation Requirements from design_
    - _Requirements: 2.1, 2.2, 2.3, 3.1, 3.2, 3.3, 3.4, 3.5, 3.6_

  - [x] 3.2 Verify bug condition exploration test now passes
    - **Property 1: Expected Behavior** - c7g accepts the CREATE_CQ descriptor
    - **IMPORTANT**: Re-run the SAME test from task 1 - do NOT write a new test
    - The test from task 1 encodes the expected behavior
    - **EXPECTED OUTCOME**: Test PASSES (confirms bug is fixed)
    - _Requirements: 2.1, 2.2, 2.3_

  - [x] 3.3 Verify preservation tests still pass
    - **Property 2: Preservation** - t4g, RX CQ, mock and logging behavior
    - **IMPORTANT**: Re-run the SAME tests from task 2 - do NOT write new tests
    - Run `cargo test -p quack-ena` and `scripts/ci-checks.sh`
    - **EXPECTED OUTCOME**: Tests PASS (confirms no regressions)

  - [x] 3.4 Validate on hardware
    - Build the AMI without the `qemu` feature
    - Run `INSTANCE_TYPE=c7g.xlarge scripts/graviton-validate.sh` (the script default) with `AMI_ID`, `SUBNET_ID`, `SECURITY_GROUP` and `CLIENT_HOST` set. Expect the boot line, the ENA queue line, HTTP/3 responses and at least `MIN_ACTIVE_QUEUES` active queues
    - Re-run with `INSTANCE_TYPE=t4g.xlarge` (same env) to confirm t4g still works
    - If `TCP_CHECKS=1` is on, confirm the HTTP/2 and HTTP/1.1 checks pass on both
    - _Requirements: 2.3, 3.1_

- [x] 4. Checkpoint - Ensure all tests pass
  - Ensure all tests pass, ask the user if questions arise.
