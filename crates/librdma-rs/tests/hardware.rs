//! Tests that open a real RDMA device. Ignored by default; run on a Mac with
//! Thunderbolt RDMA enabled (TN3205), when no other process is using the
//! link:
//!
//! ```text
//! cargo nextest run -p librdma-rs --run-ignored only -E 'binary(hardware)'
//! ```

use std::assert_matches;

use librdma_rs::{DeviceList, InitAttr, QpConfig, QpState};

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
