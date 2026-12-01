//! Tests that open a real RDMA device. Ignored by default; run on a Mac with
//! Thunderbolt RDMA enabled (TN3205), when no other process is using the
//! link:
//!
//! ```text
//! cargo nextest run -p librdma-rs --run-ignored only -E 'binary(hardware)'
//! ```

use std::{assert_matches, mem, thread};

use librdma_rs::{DeviceList, InitAttr, QpConfig, QpState, sys};

#[test]
#[ignore = "opens an RDMA device; see the module docs"]
fn control_path_smoke() {
    let devices = DeviceList::new().expect("librdma.dylib unavailable");
    let device = devices.get(0).expect("no RDMA devices");
    let ctx = device.open().unwrap();
    drop(devices); // opened contexts outlive the list

    let port = ctx.query_port(1).unwrap();
    assert!(port.gid_tbl_len > 0, "{port:?}");
    let gids = ctx.query_gids(1).unwrap();
    eprintln!("{:?}: {port:?}", ctx.device_name());
    eprintln!("GIDs: {gids:?}");

    let pd = ctx.alloc_pd().unwrap();
    let cq = ctx.create_cq(16).unwrap();
    assert!(cq.capacity() >= 16);
    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    assert_eq!(qp.state().unwrap(), QpState::Reset);
    qp.init(&InitAttr::default()).unwrap();
    assert_eq!(qp.state().unwrap(), QpState::Init);

    let buf = pd.alloc_buf(4096).unwrap();
    let (head, tail) = buf.split_at(1024);
    assert_eq!(head.addr() + 1024, tail.addr());
    let buf = head.unsplit(tail).unwrap();

    // Receives may be posted in INIT; the buffer stays with the CQ until the
    // CQ is destroyed, since UC receives never complete without a peer.
    qp.post_recv(buf, 7).unwrap();
    assert_eq!(cq.in_flight(), 1);
    assert_eq!(cq.poll(16, |_| {}).unwrap(), 0);

    // Sending before RTS is provider-specific: rdma-core providers reject it,
    // Apple's accepts it. Either way the buffer is accounted for: returned
    // on rejection, tracked (until the QP is destroyed) on acceptance.
    match qp.post_send(pd.alloc_buf(64).unwrap(), 8) {
        Ok(()) => {
            eprintln!("provider accepted a send in INIT");
            assert_eq!(cq.in_flight(), 2);
        }
        Err(err) => {
            eprintln!("provider rejected a send in INIT: {err}");
            assert_matches!(
                err.error(),
                librdma_rs::Error::Verb {
                    verb: "ibv_post_send",
                    ..
                }
            );
            assert_eq!(err.into_inner().len(), 64);
            assert_eq!(cq.in_flight(), 1);
        }
    }

    // Dropping in any order is fine: parents are kept alive by children.
    drop(ctx);
    drop(pd);
    drop(cq);
    drop(qp);
}

fn open_first() -> librdma_rs::Context {
    let devices = DeviceList::new().expect("librdma.dylib unavailable");
    devices.get(0).expect("no RDMA devices").open().unwrap()
}

/// Reports which `ibv_query_port` path the provider takes, and checks it
/// agrees with the legacy entry point.
#[test]
#[ignore = "opens an RDMA device; see the module docs"]
fn query_port_paths_agree() {
    let ctx = open_first();
    let slot = mem::offset_of!(sys::verbs_context, query_port);
    // SAFETY: the context is live; `query_port` precedes `context`.
    let field = unsafe {
        sys::inline::verbs_get_ctx_field::<Option<sys::verbs_query_port_fn>>(ctx.as_ptr(), slot)
    };
    // SAFETY: a non-null field is the provider's initialised slot.
    let extended = !field.is_null() && unsafe { *field }.is_some();
    eprintln!("extended query_port: {extended}");

    let via_wrapper = ctx.query_port(1).unwrap();
    let mut legacy = sys::ibv_port_attr::default();
    // SAFETY: the context is live and `legacy` is writable.
    let ret = unsafe { (ctx.lib().ibv_query_port)(ctx.as_ptr(), 1, (&raw mut legacy).cast()) };
    assert_eq!(ret, 0);
    let key = |a: &sys::ibv_port_attr| {
        (
            a.state,
            a.active_mtu,
            a.gid_tbl_len,
            a.lid,
            a.link_layer,
            a.max_msg_sz,
        )
    };
    assert_eq!(key(&via_wrapper), key(&legacy));
}

/// Reports which scatter/gather entry counts queue pairs can be created
/// with, and what the provider grants.
#[test]
#[ignore = "opens an RDMA device; see the module docs"]
fn reports_sge_limits() {
    let ctx = open_first();
    let pd = ctx.alloc_pd().unwrap();
    let cq = ctx.create_cq(16).unwrap();
    for sge in 1..=8 {
        let config = QpConfig {
            max_send_sge: sge,
            max_recv_sge: sge,
            ..QpConfig::default()
        };
        match pd.create_qp(&cq, &cq, &config) {
            Ok(qp) => {
                let cap = qp.capabilities().unwrap();
                eprintln!(
                    "{sge} SGE(s): created, granted {} send / {} receive",
                    cap.max_send_sge, cap.max_recv_sge
                );
            }
            Err(error) => eprintln!("{sge} SGE(s): rejected ({error})"),
        }
    }
    let one = QpConfig::default();
    pd.create_qp(&cq, &cq, &one).expect("one SGE must work");
}

/// Hammers control-path verbs from two threads on one context.
///
/// Stays clear of two provider issues seen on macOS 27.2: at most three
/// queue pairs per process, and `ENOMEM` from `ibv_reg_mr` on a protection
/// domain shared across threads that register and deregister while posting.
/// Each round therefore uses its own protection domain.
#[test]
#[ignore = "opens an RDMA device; see the module docs"]
fn concurrent_control_path() {
    const THREADS: usize = 2;
    const ROUNDS: usize = 100;
    let ctx = open_first();
    thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    let pd = ctx.alloc_pd().unwrap();
                    let cq = ctx.create_cq(16).unwrap();
                    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
                    qp.init(&InitAttr::default()).unwrap();
                    assert_eq!(qp.state().unwrap(), QpState::Init);
                    qp.post_recv(pd.alloc_buf(16 * 1024).unwrap(), 1).unwrap();
                    ctx.query_port(1).unwrap();
                    ctx.query_gid(1, 0).unwrap();
                }
            });
        }
    });
}
