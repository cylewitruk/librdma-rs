# librdma-rs

Unofficial Rust bindings for Apple's RDMA over Thunderbolt (`librdma.dylib`, macOS 26.2+).

> **Unofficial.** This project is not affiliated with, endorsed by or supported by Apple.
> Only the public verbs (`ibv_*`) API described in Apple's TN3205 is used; `librdma.dylib`
> itself is Apple's and is not distributed here.

**Status:** pre-release (0.1). Tested between two Thunderbolt 5 Macs on macOS 27.2.

## Requirements

- macOS 26.2 or later (the first release shipping `librdma.dylib`).
- Thunderbolt 5 with RDMA enabled between the hosts. Follow Apple's
  [TN3205: Low-latency communication with RDMA over Thunderbolt][tn3205] for enabling it
  and for the supported verbs subset.
- Rust 1.100.1 or later. No C toolchain is needed to build.

Binaries using these crates build and start on older macOS; loading the library then fails
with an error at runtime.

## Crates

| Crate | Description |
| ----- | ----------- |
| [`librdma-sys`][sys] | Raw verbs declarations, loaded at runtime with `dlopen` into a function table. Reimplements the `static inline` data-path verbs (`ibv_post_send`, `ibv_post_recv`, `ibv_poll_cq`, `ibv_req_notify_cq`). |
| [`librdma-rs`][rs] | Safe wrappers: device list, context, protection domains, memory regions, completion queues and UC queue pairs, with zero-copy primitives. |

`librdma-rs` encodes the rule that memory the NIC may access must stay alive and untouched:
posting moves a `RegisteredBuf` into the completion queue, and polling the matching completion
hands it back. Native objects keep their parents alive, so drop order never matters.

It is workload- and wire-format-agnostic: it provides the building blocks for zero-copy
transports, not a transport. These are:

- exclusive ranges carved from registered arenas
- external memory with owner-tracked lifetimes
- one allocation registered with several protection domains
- shared read-only sends (`FrozenBuf`)
- gather/scatter and batched posting
- an unmanaged queue family for callers that manage buffers and `wr_id`s themselves

```rust
use librdma_rs::{DeviceList, InitAttr, QpConfig};

let devices = DeviceList::new()?;
let ctx = devices.get(0).expect("no RDMA device").open()?;
let pd = ctx.alloc_pd()?;
let cq = ctx.create_cq(64)?;
let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default())?;
qp.init(&InitAttr::default())?;
// Exchange `qp.qp_num()`, a PSN and a GID with the peer, then
// `qp.ready_to_receive(..)` and `qp.ready_to_send(..)`.

let mut buf = pd.alloc_buf(4096)?;
buf[..5].copy_from_slice(b"hello");
qp.post_send(buf, 1)?;
cq.poll(16, |completion| {
    assert!(completion.status().is_success());
    let _buf = completion.into_buffers().into_one(); // reusable again
})?;
```

The crate docs cover the ownership and thread-safety model, the zero-copy primitives and
what is not covered.

## Platform limits

Thunderbolt supports send/receive on UC queue pairs only. Messages are at most 16,773,120
bytes, queues are sized in 4 KiB frames, and every receive must span as many frames as the
send it matches (TN3205).

Apple's provider also has undocumented limits, measured on macOS 27.2 and listed in the crate
docs under "Provider observations":

- three queue pairs and five protection domains per process
- one scatter/gather entry per request
- `EFAULT` from `ibv_modify_qp` to INIT once a protection domain has had a registration freed and another made

## Examples

Both examples run between two hosts, with a TCP side channel to exchange queue pair details.
The Thunderbolt interface needs an IPv4 address.

```bash
cargo run --release --example uc_pingpong -- list
```

| Example | Description |
| ---- | ---- |
| [`uc_pingpong`][pingpong] | Send/receive ping-pong with round-trip latency. |
| [`probe`][probe] | Hardware probe of the provider's behaviour. It checks message sizes up to the maximum, gather/scatter, posting and polling on separate threads, the frame-count rule, and deregistration while connected. Every payload is verified. |

Run the server on one host, then the client on the other:

```bash
cargo run --release --example probe -- <device> server 0.0.0.0:18516
```

```bash
cargo run --release --example probe -- <device> client <server address>:18516
```

## Testing

```bash
cargo nextest run
```

- **Layout test:** compiles a probe against the SDK's `infiniband/verbs.h` and checks every
  declared struct size, alignment, field offset and constant. It skips with a message if the
  SDK lacks the header.
- **Unit tests:** the safe crate's unit tests run against an in-process fake provider, so they
  need no hardware.
- **Property tests:** `proptest` drives a model-based state machine of buffer ownership across
  random posts, failures, completions and teardown orders.

Tests that open a device are `#[ignore]`d. Run them on a host with an active link and no other
process using it:

```bash
cargo nextest run -p librdma-rs --run-ignored only -E 'binary(hardware)'
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE][apache])
- MIT license ([LICENSE-MIT][mit])

at your option.

The verbs declarations are hand-written from upstream [rdma-core]'s `libibverbs/verbs.h` under
its OpenIB.org BSD license option; see [NOTICE][notice]. Nothing is copied or generated from
Apple's SDK header.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.

[tn3205]: https://developer.apple.com/documentation/technotes/tn3205-low-latency-communication-with-rdma-over-thunderbolt
[rdma-core]: https://github.com/linux-rdma/rdma-core
[sys]: https://github.com/cylewitruk/librdma-rs/tree/main/crates/librdma-sys
[rs]: https://github.com/cylewitruk/librdma-rs/tree/main/crates/librdma-rs
[pingpong]: https://github.com/cylewitruk/librdma-rs/blob/main/crates/librdma-rs/examples/uc_pingpong.rs
[probe]: https://github.com/cylewitruk/librdma-rs/blob/main/crates/librdma-rs/examples/probe.rs
[apache]: https://github.com/cylewitruk/librdma-rs/blob/main/LICENSE-APACHE
[mit]: https://github.com/cylewitruk/librdma-rs/blob/main/LICENSE-MIT
[notice]: https://github.com/cylewitruk/librdma-rs/blob/main/NOTICE
