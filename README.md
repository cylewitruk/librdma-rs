# librdma-rs

Unofficial Rust bindings for Apple's RDMA over Thunderbolt (`librdma.dylib`, macOS 26.2+).

> **Unofficial.** This project is not affiliated with, endorsed by or supported by Apple.
> Only the public verbs (`ibv_*`) API described in Apple's TN3205 is used; `librdma.dylib`
> itself is Apple's and is not distributed here.

## Requirements

- macOS 26.2 or later (the first release shipping `librdma.dylib`).
- Thunderbolt 5 with RDMA enabled between the hosts. Follow Apple's
  [TN3205: Low-latency communication with RDMA over Thunderbolt][tn3205] for enabling it
  and for the supported verbs subset.
- Rust 1.100.1 (pinned in `rust-toolchain.toml`). No C toolchain is needed to build.

Binaries using these crates build and start on older macOS; loading the library then fails
with an error at runtime.

## Crates

| Crate | Description |
| ----- | ----------- |
| [`librdma-sys`](crates/librdma-sys) | Raw verbs declarations, loaded at runtime with `dlopen` into a function table. Reimplements the `static inline` data-path verbs (`ibv_post_send`, `ibv_post_recv`, `ibv_poll_cq`, `ibv_req_notify_cq`). |
| [`librdma-rs`](crates/librdma-rs) | Safe wrappers: device list, context, protection domains, memory regions, completion queues and UC queue pairs, with zero-copy primitives. |

`librdma-rs` encodes the rule that memory the NIC may access must stay alive and untouched:
posting moves a `RegisteredBuf` into the completion queue, and polling the matching completion
hands it back. Native objects keep their parents alive, so drop order never matters.

It is workload- and wire-format-agnostic, and provides the building blocks for zero-copy
transports rather than a transport: exclusive ranges carved from registered arenas, external
memory with owner-tracked lifetimes, one allocation registered with several protection domains,
shared read-only sends (`FrozenBuf`), gather/scatter, batched posting, and an unmanaged queue
family for callers that manage buffers and `wr_id`s themselves. See the crate docs for the
ownership and thread-safety model, Thunderbolt's limits (send/receive only, 4 KiB frames,
matching frame counts per send and receive) and what is not covered.

```rust
use librdma_rs::{DeviceList, InitAttr, QpConfig};

let devices = DeviceList::new()?;
let ctx = devices.get(0).expect("no RDMA device").open()?;
let pd = ctx.alloc_pd()?;
let cq = ctx.create_cq(64)?;
let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default())?;
qp.init(&InitAttr::default())?;
// Exchange qp.qp_num(), a PSN and a GID with the peer, then move to RTR/RTS.
let mut buf = pd.alloc_buf(4096)?;
buf[..5].copy_from_slice(b"hello");
qp.post_send(buf, 1)?;
cq.poll(16, |completion| {
    let buf = completion.into_buffers().into_one(); // reusable again
})?;
```

`crates/librdma-rs/examples/uc_pingpong.rs` runs a send/receive ping-pong between two hosts.

## Testing

```bash
cargo nextest run
```

The layout test compiles a probe against the SDK's `infiniband/verbs.h` and checks every
declared struct size, alignment, field offset and constant; it skips with a message if the SDK
lacks the header. The safe crate's unit tests run against an in-process fake provider, covering
buffer hand-off, completion matching, gather/scatter, batching, shared sends, multi-PD
registration, the unmanaged queues and teardown order without hardware. Property tests
(`proptest`) cover a model-based state machine of buffer ownership across random posts,
failures, completions and teardown orders, plus buffer splitting, completion sanitising and
the extended-context field lookup. Tests that open a device are `#[ignore]`d:

```bash
cargo nextest run -p librdma-rs --run-ignored only -E 'binary(hardware)'
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

The verbs declarations are hand-written from upstream [rdma-core]'s `libibverbs/verbs.h` under
its OpenIB.org BSD license option; see [NOTICE](NOTICE). Nothing is copied or generated from
Apple's SDK header.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.

[tn3205]: https://developer.apple.com/documentation/technotes/tn3205-low-latency-communication-with-rdma-over-thunderbolt
[rdma-core]: https://github.com/linux-rdma/rdma-core
