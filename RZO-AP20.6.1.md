# RZO Nexus OS — AP20.6.1 source preview

Incremental update to the NerdOS Rust-based NexusS1_2 public alpha (dual BM1373).
Upstream license and credits remain unchanged.

## Mining and transport changes

- Fixed-size 88-byte ASIC job frame, with byte-for-byte encoder regression tests.
- Bounded retry for failed ASIC job/mask transmission, starting at 10 ms.
- Ignore identical non-clean SV2 standard job replays while preserving clean-job semantics.
- Retain up to eight verified network-target candidates for transport retries; preserve original job data and stop retries on invalidated work epochs. Transport success is not a pool acceptance acknowledgement. The queue is RAM-only.
- Reuse the GBT parser buffer and decode hashes directly in internal byte order.
- In-place Merkle tree reduction, reduced allocations in SV1 coinbase/extranonce and hex conversion.
- Bounded HTTP request packing and partial-write handling.
- Independent GBT template worker, tip tracking and rejection of superseded templates; publish a coinbase-only job for a fresh tip when required metadata is available, before the full template completes.
- Increase the hashrate monitor task stack from 4096 to 8192 bytes following a low-stack warning.

## Validation of the private AP20.6.1 reference build

- 569 Rust host tests passed; the preceding mining-core revision also passed two Bitcoin Core regtest block submissions.
- ESP32-S3 build, signed release audit and USB readback succeeded.
- Short real-hardware GBT run (about 11 minutes): approximately 10.14 TH/s, 163 W, 1,169 successful job transmissions; no recorded dispatch failures or new stack warnings in that observation window.
- Mainnet observation: clean coinbase-only job for height 979093 was published approximately 27.9 seconds before the full 6,202-transaction template. This is the observed lead over the full template, not the measured network-block-to-miner latency or a guaranteed speedup over earlier firmware.
- Live SV1/SV2 operation with AP20.6.1, longer-duration stability, actual stack high-water reserve and mainnet block submission remain to be validated.

## Public snapshot scope

Nine reviewed Rust files are copied byte-for-byte from the reference development tree. The existing public neutral pool defaults are retained; personal configuration, build artifacts, private keys and hardware dumps are excluded. This is source only, not a flashable release. No claim is made that the public snapshot produces the identical private signed binary. Native Bitcoin Core Mining IPC is planned separately, not implemented in this update.

The prepared public source snapshot passed 568 Rust host tests. No new public ESP32-S3 target build was performed for this incremental update.
