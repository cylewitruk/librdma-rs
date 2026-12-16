//! Ownership and teardown tests against the fake provider.

use std::assert_matches;
use std::hint::black_box;
use std::panic::{self, AssertUnwindSafe};
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};

use proptest::prelude::*;

use librdma_sys::{
    IBV_QP_CAP, IBV_SEND_SIGNALED, IBV_WC_RECV, IBV_WC_REM_ACCESS_ERR, IBV_WC_SEND, IBV_WC_SUCCESS,
    IBV_WC_WITH_IMM, IBV_WC_WITH_INV, IBV_WC_WR_FLUSH_ERR, IBV_WR_SEND, ibv_qp_attr, ibv_qp_cap,
    ibv_recv_wr, ibv_send_wr, ibv_sge, ibv_wc, ibv_wc_imm,
};

use super::{
    Completion, CompletionQueue, InFlight, MAX_SGE, POLL_BATCH, QpConfig, QueuePair, RecvBatch,
    RecvParts, SendBatch, SendPart, SendParts, WcStatus, WorkKind, read_defined,
};
use crate::fake::{self, Posted};
use crate::{AccessFlags, Context, Error, MemoryRegion, ProtectionDomain, RegisteredBuf};

struct Fixture {
    ctx: Context,
    pd: ProtectionDomain,
    cq: CompletionQueue,
    qp: QueuePair,
}

fn fixture() -> Fixture {
    let ctx = fake::context();
    let pd = ctx.alloc_pd().unwrap();
    let cq = ctx.create_cq(16).unwrap();
    let config = QpConfig {
        max_send_sge: 4,
        max_recv_sge: 4,
        ..QpConfig::default()
    };
    let qp = pd.create_qp(&cq, &cq, &config).unwrap();
    Fixture { ctx, pd, cq, qp }
}

fn poll_all(cq: &CompletionQueue) -> Vec<Completion> {
    let mut out = Vec::new();
    cq.poll(usize::MAX, |completion| out.push(completion))
        .unwrap();
    out
}

fn last_posted() -> Posted {
    fake::posted().last().expect("nothing posted").clone()
}

fn one(completion: Completion) -> RegisteredBuf {
    completion.into_buffers().into_one().unwrap()
}

/// Registers 256 bytes of external memory whose owner also holds `marker`.
fn register_vec(pds: &[&ProtectionDomain], marker: Arc<()>) -> crate::Result<RegisteredBuf> {
    let mut memory = vec![0_u8; 256];
    let base = NonNull::new(memory.as_mut_ptr()).unwrap();
    // SAFETY: `memory` is owned by the registration (moving a `Vec` does not
    // move its heap buffer) and only reachable through the buffer.
    unsafe {
        RegisteredBuf::register_external(
            pds.iter().copied(),
            base,
            256,
            AccessFlags::LOCAL_WRITE,
            (memory, marker),
        )
    }
}

#[test]
fn send_completion_returns_the_posted_buffer() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let mut buf = pd.alloc_buf(8192).unwrap();
    buf[..4].copy_from_slice(b"ping");
    let (addr, len) = (buf.addr(), buf.len());
    let lkey = buf.region_for(&pd).unwrap().lkey();

    qp.post_send(buf, 7).unwrap();
    assert_eq!(cq.in_flight(), 1);
    let posted = last_posted();
    let [sge] = posted.sges[..] else {
        panic!("one SGE expected: {posted:?}")
    };
    assert_eq!((sge.addr, sge.length as usize, sge.lkey), (addr, len, lkey));
    assert_eq!(posted.opcode, IBV_WR_SEND);
    // Unsignaled sends would never complete, stranding the buffer.
    assert_ne!(posted.send_flags & IBV_SEND_SIGNALED, 0);
    assert_eq!(poll_all(&cq).len(), 0, "nothing completed yet");

    fake::complete(&posted, IBV_WC_SUCCESS);
    let [completion] = poll_all(&cq).try_into().unwrap();
    let raw = completion.raw();
    assert_eq!(
        (raw.src_qp, raw.pkey_index, raw.slid),
        (0, 0, 0),
        "UD-only fields are not exposed"
    );
    // SAFETY: both union variants are a `u32`.
    assert_eq!(unsafe { raw.imm.imm_data }, 0, "no IBV_WC_WITH_IMM");
    assert_eq!(raw.byte_len, 0, "undefined for sends");
    assert_eq!(completion.tag(), 7);
    assert_eq!(completion.kind(), WorkKind::Send);
    assert_eq!(completion.qp_num(), qp.qp_num());
    assert_eq!(completion.received().count(), 0);
    let buf = one(completion);
    assert_eq!((buf.addr(), buf.len()), (addr, len));
    assert_eq!(&buf[..4], b"ping");
    assert_eq!(cq.in_flight(), 0);
}

#[test]
fn receive_completes_on_the_receive_cq() {
    let ctx = fake::context();
    let pd = ctx.alloc_pd().unwrap();
    let send_cq = ctx.create_cq(16).unwrap();
    let recv_cq = ctx.create_cq(16).unwrap();
    let mut qp = pd
        .create_qp(&send_cq, &recv_cq, &QpConfig::default())
        .unwrap();

    qp.post_recv(pd.alloc_buf(4096).unwrap(), 3).unwrap();
    assert_eq!((send_cq.in_flight(), recv_cq.in_flight()), (0, 1));
    fake::complete(&last_posted(), IBV_WC_SUCCESS);

    assert_eq!(poll_all(&send_cq).len(), 0);
    let [completion] = poll_all(&recv_cq).try_into().unwrap();
    assert!(completion.is_recv());
    assert_eq!(completion.tag(), 3);
    assert_eq!(completion.received().map(<[u8]>::len).sum::<usize>(), 4096);
}

#[test]
fn shared_cq_matches_out_of_order_completions_across_qps() {
    let Fixture {
        pd, cq, qp: mut a, ..
    } = fixture();
    let mut b = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    let bufs: Vec<_> = (0..3).map(|_| pd.alloc_buf(4096).unwrap()).collect();
    let addrs: Vec<_> = bufs.iter().map(RegisteredBuf::addr).collect();
    let mut bufs = bufs.into_iter();

    a.post_recv(bufs.next().unwrap(), 1).unwrap();
    b.post_send(bufs.next().unwrap(), 2).unwrap();
    a.post_send(bufs.next().unwrap(), 3).unwrap();
    let posted = fake::posted();
    for index in [2, 0, 1] {
        fake::complete(&posted[index], IBV_WC_SUCCESS);
    }

    let got: Vec<_> = poll_all(&cq)
        .into_iter()
        .map(|c| (c.tag(), c.kind(), c.qp_num(), one(c).addr()))
        .collect();
    assert_eq!(
        got,
        [
            (3, WorkKind::Send, a.qp_num(), addrs[2]),
            (1, WorkKind::Recv, a.qp_num(), addrs[0]),
            (2, WorkKind::Send, b.qp_num(), addrs[1]),
        ]
    );
}

#[test]
fn split_ranges_are_posted_and_returned_exactly() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let (head, mut tail) = pd.alloc_buf(8192).unwrap().split_at(4096);
    let head_addr = head.addr();

    qp.post_recv(head, 0).unwrap();
    tail.fill(0xab); // still exclusively ours while the head is posted
    let posted = last_posted();
    assert_eq!((posted.sges[0].addr, posted.len()), (head_addr, 4096));

    fake::complete(&posted, IBV_WC_SUCCESS);
    let [completion] = poll_all(&cq).try_into().unwrap();
    let head = one(completion);
    assert_eq!(head.addr(), head_addr);
    let whole = head.unsplit(tail).unwrap();
    assert_eq!(whole.len(), 8192);
}

#[test]
fn failed_post_returns_the_buffer_untracked() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let buf = pd.alloc_buf(64).unwrap();
    let addr = buf.addr();

    fake::fail_next("ibv_post_send");
    let err = qp.post_send(buf, 1).unwrap_err();
    assert_matches!(
        err.error(),
        Error::Verb {
            verb: "ibv_post_send",
            ..
        }
    );
    assert_eq!(err.into_inner().addr(), addr);
    assert_eq!(cq.in_flight(), 0);
}

#[test]
fn buffer_without_a_region_for_the_pd_is_rejected() {
    let Fixture {
        ctx, cq, mut qp, ..
    } = fixture();
    let other = ctx.alloc_pd().unwrap();

    let err = qp.post_recv(other.alloc_buf(64).unwrap(), 1).unwrap_err();
    assert_matches!(err.error(), Error::InvalidArgument(_));
    assert!(fake::posted().is_empty());
    assert_eq!(cq.in_flight(), 0);
}

#[test]
fn receive_needs_local_write_access() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    // SAFETY: no remote access is granted.
    let buf = unsafe { RegisteredBuf::alloc_with_access([&pd], 64, AccessFlags::empty()) }.unwrap();

    let err = qp.post_recv(buf, 1).unwrap_err();
    assert_matches!(err.error(), Error::InvalidArgument(_));
    qp.post_send(err.into_inner(), 2).unwrap(); // sending only reads
    assert_eq!(cq.in_flight(), 1);
}

#[test]
fn zero_based_regions_are_rejected() {
    let Fixture { pd, .. } = fixture();
    let zero_based = AccessFlags::LOCAL_WRITE | AccessFlags::ZERO_BASED;
    // SAFETY: no remote access is granted.
    let result = unsafe { RegisteredBuf::alloc_with_access([&pd], 64, zero_based) };
    assert_matches!(result, Err(Error::InvalidArgument(_)));
}

#[test]
fn failed_receive_keeps_its_direction() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    qp.post_recv(pd.alloc_buf(64).unwrap(), 5).unwrap();

    // Flushed completions leave `opcode` undefined (garbage here).
    fake::complete(&last_posted(), IBV_WC_WR_FLUSH_ERR);
    let [completion] = poll_all(&cq).try_into().unwrap();
    assert!(completion.status().is_flush());
    assert!(completion.is_recv());
    assert_eq!(completion.received().count(), 0);
    assert!(format!("{completion:?}").contains("vendor_err"));
    let raw = completion.raw();
    assert_eq!(
        (raw.opcode, raw.byte_len),
        (0, 0),
        "undefined fields are not exposed"
    );
    assert_eq!(
        completion.into_buffers().len(),
        1,
        "failed receives return their buffer"
    );
}

#[test]
fn foreign_completion_panics_and_keeps_the_buffer() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    qp.post_recv(pd.alloc_buf(64).unwrap(), 5).unwrap();
    let posted = last_posted();

    let foreign = ibv_wc {
        wr_id: posted.wr_id,
        qp_num: posted.qp_num + 100,
        ..Default::default()
    };
    fake::push_completion(&cq, foreign);
    let result = panic::catch_unwind(AssertUnwindSafe(|| poll_all(&cq)));
    assert!(result.is_err());
    assert_eq!(cq.in_flight(), 1, "the tracked receive is still in flight");

    fake::complete(&posted, IBV_WC_SUCCESS);
    assert_eq!(poll_all(&cq)[0].tag(), 5);
}

/// A full provider batch of stale IDs must not exhaust the caller's limit.
#[test]
fn poll_skips_stale_batch_after_qp_number_reuse() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let frozen = pd.alloc_buf(64).unwrap().freeze();
    for _ in 0..POLL_BATCH {
        qp.post_send_shared(&frozen, 0).unwrap();
    }
    for posted in fake::posted() {
        fake::complete(&posted, IBV_WC_SUCCESS);
    }
    fake::reuse_qp_num(qp.qp_num());
    drop(qp);

    let mut replacement = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    replacement.post_send_shared(&frozen, 42).unwrap();
    fake::complete(&last_posted(), IBV_WC_SUCCESS);

    let count = cq.poll(POLL_BATCH, |wc| assert_eq!(wc.tag(), 42)).unwrap();
    assert_eq!(count, 1);
    frozen.try_thaw().unwrap();
}

/// Even the first callback can reclaim all shared parts and post again.
#[test]
fn full_batch_releases_shared_parts_before_callbacks() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let frozen = pd.alloc_buf(64).unwrap().freeze();
    for tag in 0..POLL_BATCH {
        let mut parts = SendParts::new();
        for _ in 0..MAX_SGE {
            parts.push(frozen.clone()).unwrap();
        }
        qp.post_send_gather(parts, tag as u64).unwrap();
    }
    for posted in fake::posted() {
        fake::complete(&posted, IBV_WC_SUCCESS);
    }

    let mut first = Some(frozen);
    let mut tags = Vec::new();
    let count = cq
        .poll(POLL_BATCH, |wc| {
            tags.push(wc.tag());
            if let Some(buf) = first.take() {
                qp.post_recv(buf.try_thaw().unwrap(), 99).unwrap();
            }
        })
        .unwrap();
    assert_eq!(count, POLL_BATCH);
    assert!(tags.into_iter().eq(0..POLL_BATCH as u64));
    assert_eq!(cq.in_flight(), 1);
}

/// A panicking callback drops the rest of the fetched batch only.
#[test]
fn callback_panic_drops_undelivered_buffers() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let marker = Arc::new(());
    for tag in 0..3 {
        qp.post_recv(register_vec(&[&pd], marker.clone()).unwrap(), tag)
            .unwrap();
    }
    for posted in fake::posted() {
        fake::complete(&posted, IBV_WC_SUCCESS);
    }

    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        cq.poll(2, |_| panic!("callback")).unwrap();
    }));
    assert!(result.is_err());
    assert_eq!(Arc::strong_count(&marker), 2);
    assert_eq!(poll_all(&cq)[0].tag(), 2);
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[test]
fn poll_failure_does_not_invent_an_errno() {
    let Fixture { cq, .. } = fixture();
    fake::fail_next("ibv_poll_cq");
    let err = cq.poll(1, |_| {}).unwrap_err();
    assert_matches!(
        err,
        Error::Verb {
            verb: "ibv_poll_cq",
            ..
        }
    );
    assert_eq!(err.raw_os_error(), None);
}

#[test]
fn capabilities_query_the_provider() {
    let Fixture { pd, cq, .. } = fixture();
    let config = QpConfig {
        max_send_wr: 20,
        max_recv_wr: 5,
        ..QpConfig::default()
    };
    let mut qp = pd.create_qp(&cq, &cq, &config).unwrap();
    let cap = qp.capabilities().unwrap();
    assert_eq!((cap.max_send_wr, cap.max_recv_wr), (32, 8));

    let resized = ibv_qp_attr {
        cap: ibv_qp_cap {
            max_send_wr: 64,
            ..cap
        },
        ..Default::default()
    };
    qp.modify(&resized, IBV_QP_CAP).unwrap();
    assert_eq!(qp.capabilities().unwrap().max_send_wr, 64);
}

#[test]
fn resize_uses_the_granted_sge_count() {
    let Fixture { pd, cq, .. } = fixture();
    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap(); // 1 SGE
    let cap = qp.capabilities().unwrap();
    let resized = ibv_qp_attr {
        cap: ibv_qp_cap {
            max_send_sge: 2,
            ..cap
        },
        ..Default::default()
    };
    qp.modify(&resized, IBV_QP_CAP).unwrap();
    assert_eq!(
        qp.capabilities().unwrap().max_send_sge,
        4,
        "the fake grants more"
    );

    let mut parts = SendParts::new();
    for _ in 0..3 {
        parts.push(pd.alloc_buf(64).unwrap()).unwrap();
    }
    qp.post_send_gather(parts, 1)
        .expect("three parts fit the granted four, though two were requested");
}

#[test]
fn teardown_is_child_first_regardless_of_drop_order() {
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    qp.post_recv(pd.alloc_buf(64).unwrap(), 1).unwrap(); // never completes

    drop((ctx, pd, cq));
    assert!(fake::events().is_empty(), "the QP keeps everything alive");
    drop(qp);
    assert_eq!(
        fake::events(),
        [
            "ibv_destroy_qp",
            "ibv_dereg_mr", // the in-flight buffer, released with its QP
            "ibv_dealloc_pd",
            "ibv_destroy_cq",
            "ibv_close_device",
        ]
    );
}

#[test]
fn destroyed_qp_releases_its_buffers_and_skips_stale_completions() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let mut other = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    qp.post_recv(pd.alloc_buf(64).unwrap(), 1).unwrap(); // never completes
    qp.post_send(pd.alloc_buf(64).unwrap(), 2).unwrap();
    let stale = last_posted();
    fake::complete(&stale, IBV_WC_SUCCESS); // queued before the destroy
    assert_eq!(cq.in_flight(), 2);

    drop(qp);
    assert_eq!(
        fake::events(),
        ["ibv_destroy_qp", "ibv_dereg_mr", "ibv_dereg_mr"],
        "both buffers are released right after the destroy"
    );
    assert_eq!(cq.in_flight(), 0);

    // `wr_id`s are never reused, so the stale completion matches nothing.
    other.post_send(pd.alloc_buf(64).unwrap(), 3).unwrap();
    let fresh = last_posted();
    let old: Vec<_> = fake::posted().iter().take(2).map(|p| p.wr_id).collect();
    assert!(
        !old.contains(&fresh.wr_id),
        "{old:?} reused for {}",
        fresh.wr_id
    );

    // The stale completion is consumed silently; the live one is reported.
    fake::complete(&fresh, IBV_WC_SUCCESS);
    let tags: Vec<_> = poll_all(&cq).iter().map(Completion::tag).collect();
    assert_eq!(tags, [3]);
}

#[test]
fn destroy_releases_only_its_own_requests_despite_qp_num_reuse() {
    let Fixture { pd, cq, qp, .. } = fixture();
    // A replacement QP that got the same number (as after a destroy, while
    // the old QP's cleanup has not run yet).
    fake::reuse_qp_num(qp.qp_num());
    let mut replacement = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    assert_eq!(replacement.qp_num(), qp.qp_num());
    let frozen = pd.alloc_buf(64).unwrap().freeze();
    replacement.post_send_shared(&frozen, 1).unwrap();

    drop(qp);
    assert_eq!(cq.in_flight(), 1, "the replacement's send stays tracked");
    let frozen = frozen
        .try_thaw()
        .expect_err("its in-flight clone must not be released");
    fake::complete(&last_posted(), IBV_WC_SUCCESS);
    assert_eq!(poll_all(&cq).len(), 1);
    frozen.try_thaw().unwrap();
}

#[test]
fn sge_limit_is_retried_after_a_failed_capability_query() {
    let Fixture { pd, cq, .. } = fixture();
    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap(); // 1 SGE
    let cap = qp.capabilities().unwrap();
    let resized = ibv_qp_attr {
        cap: ibv_qp_cap {
            max_send_sge: 2,
            ..cap
        },
        ..Default::default()
    };
    fake::fail_next("ibv_query_qp"); // the refresh inside `modify`
    qp.modify(&resized, IBV_QP_CAP).unwrap();

    let mut parts = SendParts::new();
    for _ in 0..3 {
        parts.push(pd.alloc_buf(64).unwrap()).unwrap();
    }
    qp.post_send_gather(parts, 1)
        .expect("the post retries the query and finds four granted");
}

#[test]
fn failed_qp_destroy_leaks_its_parents() {
    let Fixture { pd, mut qp, .. } = fixture();
    qp.post_recv(pd.alloc_buf(64).unwrap(), 1).unwrap();
    drop(pd);

    fake::fail_next("ibv_destroy_qp");
    drop(qp);
    assert!(fake::events().is_empty(), "{:?}", fake::events());
}

#[test]
fn external_memory_owner_outlives_a_failed_deregistration() {
    let Fixture { pd, .. } = fixture();
    let owner = Arc::new(());
    drop(register_vec(&[&pd], Arc::clone(&owner)).unwrap());
    assert_eq!(Arc::strong_count(&owner), 1, "dropped after deregistration");

    fake::fail_next("ibv_dereg_mr");
    drop(register_vec(&[&pd], Arc::clone(&owner)).unwrap());
    assert_eq!(
        Arc::strong_count(&owner),
        2,
        "leaked: the NIC may still use it"
    );
}

#[test]
fn one_buffer_posts_on_queue_pairs_in_several_pds() {
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    let other_pd = ctx.alloc_pd().unwrap();
    let mut other_qp = other_pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();

    let buf = RegisteredBuf::alloc_in([&pd, &other_pd, &pd], 8192).unwrap();
    assert_eq!(buf.regions().len(), 2, "duplicate PDs are registered once");
    let lkeys = (
        buf.region_for(&pd).unwrap().lkey(),
        buf.region_for(&other_pd).unwrap().lkey(),
    );
    assert_ne!(lkeys.0, lkeys.1);

    let (a, b) = buf.split_at(4096);
    qp.post_send(a, 1).unwrap();
    other_qp.post_send(b, 2).unwrap();
    let posted = fake::posted();
    assert_eq!((posted[0].sges[0].lkey, posted[1].sges[0].lkey), lkeys);
}

#[test]
fn partial_multi_pd_registration_is_rolled_back() {
    let Fixture { ctx, pd, .. } = fixture();
    let other_pd = ctx.alloc_pd().unwrap();
    let owner = Arc::new(());
    let before = fake::events().len();

    fake::fail_next_at("ibv_reg_mr", 1); // the second registration
    let err = register_vec(&[&pd, &other_pd], Arc::clone(&owner)).unwrap_err();
    assert_matches!(
        err,
        Error::Verb {
            verb: "ibv_reg_mr",
            ..
        }
    );
    assert_eq!(
        fake::events()[before..],
        ["ibv_dereg_mr"],
        "the first is undone"
    );
    assert_eq!(Arc::strong_count(&owner), 1, "the owner is dropped");
}

#[test]
fn frozen_buffer_fans_out_and_thaws_after_every_send() {
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    let other_pd = ctx.alloc_pd().unwrap();
    let mut other_qp = other_pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    let mut buf = RegisteredBuf::alloc_in([&pd, &other_pd], 4096).unwrap();
    buf[0] = 42;
    let addr = buf.addr();
    let frozen = buf.freeze();

    qp.post_send_shared(&frozen, 1).unwrap();
    other_qp.post_send_shared(&frozen, 2).unwrap();
    assert_eq!(
        frozen[0], 42,
        "shared reads are fine while sends are in flight"
    );
    let frozen = frozen.try_thaw().unwrap_err();

    let posted = fake::posted();
    assert!(posted.iter().all(|p| p.sges[0].addr == addr));
    fake::complete(&posted[0], IBV_WC_SUCCESS);
    let [completion] = poll_all(&cq).try_into().unwrap();
    assert!(
        completion.buffers().is_empty(),
        "shared sends return no buffers"
    );
    let frozen = frozen.try_thaw().unwrap_err();

    fake::complete(&posted[1], IBV_WC_SUCCESS);
    assert_eq!(poll_all(&cq).len(), 1);
    let thawed = frozen.try_thaw().unwrap();
    assert_eq!(thawed.addr(), addr);
}

#[test]
fn gather_send_returns_owned_parts_and_releases_shared_ones() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let header = pd.alloc_buf(64).unwrap();
    let payload = pd.alloc_buf(4096).unwrap().freeze();
    let trailer = pd.alloc_buf(32).unwrap();
    let addrs = [header.addr(), payload.buf().addr(), trailer.addr()];

    let mut parts = SendParts::new();
    parts.push(header).unwrap();
    parts.push(payload.clone()).unwrap();
    parts.push(trailer).unwrap();
    qp.post_send_gather(parts, 9).unwrap();

    let posted = last_posted();
    let sges: Vec<_> = posted.sges.iter().map(|sge| sge.addr).collect();
    assert_eq!(sges, addrs, "one work request, parts in order");
    assert_eq!(posted.len(), 64 + 4096 + 32);

    fake::complete(&posted, IBV_WC_SUCCESS);
    let [completion] = poll_all(&cq).try_into().unwrap();
    let returned: Vec<_> = completion
        .into_buffers()
        .into_iter()
        .map(|b| b.addr())
        .collect();
    assert_eq!(returned, [addrs[0], addrs[2]]);
    payload.try_thaw().unwrap();
}

#[test]
fn scatter_receive_fills_parts_in_order() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let (first, second) = (pd.alloc_buf(100).unwrap(), pd.alloc_buf(200).unwrap());
    let expected: Vec<_> = [&first, &second]
        .iter()
        .map(|buf| {
            (
                buf.addr(),
                u32::try_from(buf.len()).unwrap(),
                buf.region_for(&pd).unwrap().lkey(),
            )
        })
        .collect();
    let mut parts = RecvParts::new();
    parts.push(first).unwrap();
    parts.push(second).unwrap();
    qp.post_recv_scatter(parts, 4).unwrap();

    let posted = last_posted();
    let sges: Vec<_> = posted
        .sges
        .iter()
        .map(|sge| (sge.addr, sge.length, sge.lkey))
        .collect();
    assert_eq!(sges, expected, "SGEs follow the parts, in order");

    // 150 bytes: all of the first buffer and half of the second.
    let payload: Vec<u8> = (0..150_u8).collect();
    fake::complete_with_payload(&posted, &payload);
    let [completion] = poll_all(&cq).try_into().unwrap();
    let received: Vec<&[u8]> = completion.received().collect();
    assert_eq!(received, [&payload[..100], &payload[100..]]);
    let buffers = completion.into_buffers();
    assert_eq!(buffers.len(), 2);
    assert!(buffers.into_one().is_err(), "more than one buffer");
}

/// A short receive can start after empty parts and end within a cache line.
#[test]
fn short_receive_after_empty_part() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let (empty, data) = pd.alloc_buf(4096).unwrap().split_at(0);
    let mut parts = RecvParts::new();
    parts.push(empty).unwrap();
    parts.push(data).unwrap();
    qp.post_recv_scatter(parts, 7).unwrap();

    let payload = [0x5a; 129];
    fake::complete_with_payload(&last_posted(), &payload);

    let count = cq
        .poll(1, |completion| {
            let mut received = completion.received();
            assert_eq!(received.next(), Some([].as_slice()));
            assert_eq!(received.next(), Some(payload.as_slice()));
            assert_eq!(received.next(), None);
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn gather_failure_returns_every_part() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let frozen = pd.alloc_buf(64).unwrap().freeze();
    let mut parts = SendParts::new();
    parts.push(pd.alloc_buf(64).unwrap()).unwrap();
    parts.push(frozen.clone()).unwrap();

    fake::fail_next("ibv_post_send");
    let err = qp.post_send_gather(parts, 1).unwrap_err();
    let parts: Vec<_> = err.into_inner().into_iter().collect();
    assert_matches!(parts[..], [SendPart::Owned(_), SendPart::Shared(_)]);
    drop(parts);
    assert_eq!(cq.in_flight(), 0);
    frozen.try_thaw().unwrap();
}

#[test]
fn batch_posts_in_one_call_and_keeps_the_unposted_suffix() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let mut batch = SendBatch::new();
    for tag in 0..4 {
        batch.push(pd.alloc_buf(64).unwrap(), tag);
    }

    fake::fail_next_at("ibv_post_send", 2);
    let err = qp.post_send_batch(&mut batch).unwrap_err();
    assert_eq!(err.posted(), Some(2));
    assert_eq!(cq.in_flight(), 2, "the accepted prefix is tracked");
    assert_eq!(batch.len(), 2, "the rest stays in the batch, in order");

    qp.post_send_batch(&mut batch).unwrap();
    assert!(batch.is_empty());
    let posted = fake::posted();
    assert_eq!(posted.len(), 4);
    for p in &posted {
        fake::complete(p, IBV_WC_SUCCESS);
    }
    let tags: Vec<_> = poll_all(&cq).iter().map(Completion::tag).collect();
    assert_eq!(tags, [0, 1, 2, 3]);
}

/// A partial retry must rebuild the entries and count and end the new chain.
#[test]
fn scatter_batch_rebuilds_entries_for_the_unposted_suffix() {
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    let other = ctx.alloc_pd().unwrap();
    let (empty, first) = pd.alloc_buf(16).unwrap().split_at(0);
    let (second, third) = RegisteredBuf::alloc_in([&other, &pd], 48)
        .unwrap()
        .split_at(20);
    let key = second.region_for(&pd).unwrap().lkey();
    let expected = [first.addr(), second.addr(), third.addr()];
    let mut parts = RecvParts::from(first);
    parts.push(empty).unwrap();
    parts.push(second).unwrap();

    let mut batch = RecvBatch::new();
    batch.push(RecvParts::new(), 0);
    batch.push(parts, 1);
    batch.push(third, 2);
    batch.push(pd.alloc_buf(12).unwrap(), 3);

    // The third request follows a gap left by the empty part of the second.
    fake::fail_next_at("ibv_post_recv", 3);
    let err = qp.post_recv_batch(&mut batch).unwrap_err();
    assert_eq!(err.posted(), Some(3));
    assert_eq!(batch.len(), 1);
    assert_eq!(cq.in_flight(), 3);

    qp.post_recv_batch(&mut batch).unwrap();
    let posts = fake::posted();
    assert_eq!(posts.len(), 4);
    assert!(posts[0].sges.is_empty());
    assert_eq!(posts[3].len(), 12);
    let [a, b] = posts[1].sges.as_slice() else {
        panic!("expected two entries")
    };
    let [c] = posts[2].sges.as_slice() else {
        panic!("expected one entry")
    };
    assert_eq!([a.addr, b.addr, c.addr], expected);
    assert_eq!([a.length, b.length, c.length], [16, 20, 28]);
    assert_eq!([b.lkey, c.lkey], [key, key]);

    fake::complete_posted(IBV_WC_SUCCESS);
    let completions = poll_all(&cq);
    let tags: Vec<_> = completions.iter().map(Completion::tag).collect();
    assert_eq!(tags, [0, 1, 2, 3]);
    let sizes: Vec<_> = completions[1].received().map(<[u8]>::len).collect();
    assert_eq!(sizes, [16, 0, 20]);
}

#[test]
fn rejected_batch_posts_nothing_and_can_be_drained() {
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    let other_pd = ctx.alloc_pd().unwrap();
    let mut batch = RecvBatch::with_capacity(2);

    // A foreign part invalidates the whole batch even when it is empty.
    for len in [64, 0] {
        let first = pd.alloc_buf(64).unwrap();
        let second = pd.alloc_buf(64).unwrap();
        let (foreign, _) = other_pd.alloc_buf(64).unwrap().split_at(len);
        let expected = [first.addr(), second.addr(), foreign.addr()];
        let mut parts = RecvParts::from(second);
        parts.push(foreign).unwrap();
        batch.push(first, 1);
        batch.push(parts, 2);

        let err = qp.post_recv_batch(&mut batch).unwrap_err();
        assert_eq!(err.posted(), Some(0));
        assert_matches!(err.error(), Error::InvalidArgument(_));
        assert!(fake::posted().is_empty());
        assert_eq!(cq.in_flight(), 0);

        let [(a, tag_a), (b, tag_b)] = batch.drain().collect::<Vec<_>>().try_into().unwrap();
        assert_eq!([tag_a, tag_b], [1, 2]);
        let addresses: Vec<_> = a.iter().chain(&b).map(RegisteredBuf::addr).collect();
        assert_eq!(addresses, expected);
        let sizes: Vec<_> = b.iter().map(|buf| buf.len()).collect();
        assert_eq!(sizes, [64, len]);
        assert!(batch.is_empty());
    }
}

/// A failed second provider poll leaves the first chunk and the untouched tail intact.
#[test]
fn unmanaged_poll_returns_completed_chunk_on_later_error() {
    let ctx = fake::context();
    let mut cq = ctx.create_unmanaged_cq(32).unwrap();
    for wr_id in 0..=POLL_BATCH as u64 {
        fake::push_completion(
            &cq,
            ibv_wc {
                wr_id,
                ..Default::default()
            },
        );
    }

    fake::fail_next_at("ibv_poll_cq", 1);
    let mut out = [ibv_wc {
        wr_id: u64::MAX,
        ..Default::default()
    }; POLL_BATCH + 1];
    assert_eq!(cq.poll(&mut out).unwrap(), POLL_BATCH);
    assert!(
        out[..POLL_BATCH]
            .iter()
            .map(|wc| wc.wr_id)
            .eq(0..POLL_BATCH as u64)
    );
    assert_eq!(out[POLL_BATCH].wr_id, u64::MAX);

    assert_eq!(cq.poll(&mut out).unwrap(), 1);
    assert_eq!(out[0].wr_id, POLL_BATCH as u64);
}

#[test]
fn unmanaged_queue_pair_posts_raw_requests() {
    let ctx = fake::context();
    let pd = ctx.alloc_pd().unwrap();
    let mut cq = ctx.create_unmanaged_cq(16).unwrap();
    let mut qp = pd
        .create_unmanaged_qp(&cq, &cq, &QpConfig::default())
        .unwrap();

    let mut memory = vec![0_u8; 128];
    let base = NonNull::new(memory.as_mut_ptr()).unwrap();
    // SAFETY: `memory` outlives the region (dropped after it, below) and is
    // not touched while the NIC may use it.
    let mr =
        unsafe { MemoryRegion::register_external(&pd, base, 128, AccessFlags::LOCAL_WRITE, ()) }
            .unwrap();
    let mut sge = ibv_sge {
        addr: mr.addr(),
        length: 128,
        lkey: mr.lkey(),
    };
    let mut send = ibv_send_wr {
        wr_id: 0xfeed,
        sg_list: &raw mut sge,
        num_sge: 1,
        opcode: IBV_WR_SEND,
        send_flags: IBV_SEND_SIGNALED,
        ..Default::default()
    };
    // SAFETY: the memory stays registered and unwritten until its
    // completion is polled below.
    unsafe { qp.post_send(&mut send) }.unwrap();

    let posted = last_posted();
    assert_eq!((posted.wr_id, posted.sges[0].addr), (0xfeed, mr.addr()));
    fake::complete(&posted, IBV_WC_SUCCESS);
    let mut out = [ibv_wc::default(); 4];
    assert_eq!(cq.poll(&mut out).unwrap(), 1);
    assert_eq!((out[0].wr_id, out[0].status), (0xfeed, IBV_WC_SUCCESS));

    let mut recv = ibv_recv_wr {
        wr_id: 0xbad,
        ..Default::default()
    };
    fake::fail_next("ibv_post_recv");
    // SAFETY: an empty receive references no memory.
    let err = unsafe { qp.post_recv(&mut recv) }.unwrap_err();
    assert_eq!(err.bad_wr(), &raw mut recv);

    qp.try_destroy().unwrap();
    assert!(fake::events().contains(&"ibv_destroy_qp"));
    drop(mr);
    drop(memory);
}

#[test]
fn failed_unmanaged_destroy_returns_the_live_queue_pair() {
    let ctx = fake::context();
    let pd = ctx.alloc_pd().unwrap();
    let cq = ctx.create_unmanaged_cq(16).unwrap();
    let qp = pd
        .create_unmanaged_qp(&cq, &cq, &QpConfig::default())
        .unwrap();

    fake::fail_next("ibv_destroy_qp");
    let (err, qp) = qp.try_destroy().unwrap_err();
    assert_matches!(
        err,
        Error::Verb {
            verb: "ibv_destroy_qp",
            ..
        }
    );
    assert_eq!(fake::events(), Vec::<&str>::new());
    qp.try_destroy().unwrap();
    assert_eq!(fake::events(), ["ibv_destroy_qp"]);
}

#[test]
fn wc_status_formats() {
    assert!(WcStatus(IBV_WC_SUCCESS).is_success());
    assert!(WcStatus(IBV_WC_WR_FLUSH_ERR).is_flush());
    assert_eq!(
        WcStatus(IBV_WC_REM_ACCESS_ERR).to_string(),
        "remote access error"
    );
    assert_eq!(WcStatus(999).to_string(), "status 999");
}

/// A one-entry QP can gather or scatter a buffer plus an empty part.
#[test]
fn empty_parts_do_not_consume_sge_slots() {
    let Fixture { pd, cq, .. } = fixture();
    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap();
    // SAFETY: no remote access is granted. The empty receive needs no write access.
    let read_only =
        unsafe { RegisteredBuf::alloc_with_access([&pd], 64, AccessFlags::empty()) }.unwrap();
    let (empty, data) = read_only.split_at(0);
    let mut recv = RecvParts::from(pd.alloc_buf(32).unwrap());
    recv.push(empty).unwrap();
    qp.post_recv_scatter(recv, 1).unwrap();

    let (empty, _) = pd.alloc_buf(64).unwrap().split_at(0);
    let mut send = SendParts::from(data);
    send.push(empty).unwrap();
    qp.post_send_gather(send, 2).unwrap();

    let posts = fake::posted();
    assert_eq!(posts.len(), 2);
    assert_matches!(posts[0].sges.as_slice(), [ibv_sge { length: 32, .. }]);
    assert_matches!(posts[1].sges.as_slice(), [ibv_sge { length: 64, .. }]);
}

#[test]
fn requests_beyond_the_sge_limit_are_rejected_before_posting() {
    let Fixture { pd, cq, .. } = fixture();
    let mut qp = pd.create_qp(&cq, &cq, &QpConfig::default()).unwrap(); // 1 SGE
    let two_parts = || {
        let mut parts = SendParts::new();
        parts.push(pd.alloc_buf(64).unwrap()).unwrap();
        parts.push(pd.alloc_buf(64).unwrap()).unwrap();
        parts
    };

    let err = qp.post_send_gather(two_parts(), 1).unwrap_err();
    assert_matches!(err.error(), Error::InvalidArgument(_));

    let mut batch = SendBatch::new();
    batch.push(pd.alloc_buf(64).unwrap(), 2);
    batch.push(two_parts(), 3);
    let err = qp.post_send_batch(&mut batch).unwrap_err();
    assert_eq!(err.posted(), Some(0), "nothing is posted");
    assert_eq!(batch.len(), 2);
    assert!(fake::posted().is_empty());
    assert_eq!(cq.in_flight(), 0);
}

#[test]
fn unidentified_batch_failure_keeps_every_request_tracked() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let mut batch = SendBatch::new();
    batch.push(pd.alloc_buf(64).unwrap(), 1);
    batch.push(pd.alloc_buf(64).unwrap(), 2);

    fake::fail_next_hidden_at("ibv_post_send", 1);
    let err = qp.post_send_batch(&mut batch).unwrap_err();
    assert_eq!(err.posted(), None, "the provider did not say");
    assert!(batch.is_empty());
    assert_eq!(cq.in_flight(), 2, "any of them may have been posted");
}

/// An external memory owner that touches the CQ when dropped.
struct CqTouchingOwner {
    cq: CompletionQueue,
    _memory: Vec<u8>,
}

impl Drop for CqTouchingOwner {
    fn drop(&mut self) {
        let _ = self.cq.in_flight();
    }
}

#[test]
fn releasing_a_shared_send_runs_owner_drop_outside_the_cq_lock() {
    let Fixture { pd, cq, mut qp, .. } = fixture();
    let mut memory = vec![0_u8; 64];
    let base = NonNull::new(memory.as_mut_ptr()).unwrap();
    let owner = CqTouchingOwner {
        cq: cq.clone(),
        _memory: memory,
    };
    // SAFETY: the memory is owned by the registration and only reachable
    // through the buffer.
    let buf = unsafe {
        RegisteredBuf::register_external([&pd], base, 64, AccessFlags::LOCAL_WRITE, owner)
    }
    .unwrap();

    let frozen = buf.freeze();
    qp.post_send_shared(&frozen, 1).unwrap();
    drop(frozen); // the in-flight clone is now the last handle
    fake::complete(&last_posted(), IBV_WC_SUCCESS);
    assert_eq!(poll_all(&cq).len(), 1, "the owner's drop did not deadlock");
}

/// An arbitrary raw completion: any status (biased towards success), opcode,
/// flags and garbage in every field.
fn arbitrary_wc() -> impl Strategy<Value = ibv_wc> {
    let status = prop_oneof![3 => Just(IBV_WC_SUCCESS), 1 => any::<u32>()];
    let opcode = prop_oneof![Just(IBV_WC_SEND), Just(IBV_WC_RECV), any::<u32>()];
    (
        (any::<u64>(), status, opcode, any::<u32>(), any::<u32>()),
        (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>()),
        (any::<u16>(), any::<u16>(), any::<u8>(), any::<u8>()),
    )
        .prop_map(
            |(
                (wr_id, status, opcode, vendor_err, byte_len),
                (imm, qp_num, src_qp, wc_flags),
                (pkey_index, slid, sl, dlid_path_bits),
            )| ibv_wc {
                wr_id,
                status,
                opcode,
                vendor_err,
                byte_len,
                imm: ibv_wc_imm { imm_data: imm },
                qp_num,
                src_qp,
                wc_flags,
                pkey_index,
                slid,
                sl,
                dlid_path_bits,
            },
        )
}

proptest! {
    /// Only the fields verbs defines for a UC completion's status, opcode and
    /// flags survive; everything else is zero.
    #[test]
    fn read_defined_keeps_exactly_the_defined_fields(wc in arbitrary_wc()) {
        // SAFETY: `wc` is fully initialised.
        let out = unsafe { read_defined(&raw const wc) };
        prop_assert_eq!((out.wr_id, out.status, out.qp_num), (wc.wr_id, wc.status, wc.qp_num));
        prop_assert_eq!(
            (out.src_qp, out.pkey_index, out.slid, out.sl, out.dlid_path_bits),
            (0, 0, 0, 0, 0)
        );
        // SAFETY: both union variants are a `u32`.
        let (imm_in, imm_out) = unsafe { (wc.imm.imm_data, out.imm.imm_data) };
        if wc.status == IBV_WC_SUCCESS {
            let imm_valid = wc.wc_flags & (IBV_WC_WITH_IMM | IBV_WC_WITH_INV) != 0;
            let is_recv = wc.opcode & IBV_WC_RECV != 0;
            prop_assert_eq!((out.opcode, out.wc_flags, out.vendor_err), (wc.opcode, wc.wc_flags, 0));
            prop_assert_eq!(out.byte_len, if is_recv { wc.byte_len } else { 0 });
            prop_assert_eq!(imm_out, if imm_valid { imm_in } else { 0 });
        } else {
            prop_assert_eq!(out.vendor_err, wc.vendor_err);
            prop_assert_eq!((out.opcode, out.byte_len, out.wc_flags, imm_out), (0, 0, 0, 0));
        }
    }
}

/// Measures tracked posting, including fake provider recording, without polling.
/// Run with `cargo test --release tracked_post_cost -- --ignored --nocapture`.
#[test]
#[ignore = "manual timing run"]
fn tracked_post_cost() {
    const DEPTH: usize = 16;
    const WARMUP: u32 = 512;
    const ROUNDS: u32 = 4096;
    let Fixture {
        ctx,
        pd,
        cq,
        mut qp,
    } = fixture();
    let others: Vec<_> = (0..7).map(|_| ctx.alloc_pd().unwrap()).collect();

    for domains in [1, 8] {
        // Put the target PD last to exercise the full registration search.
        let pds = others[..domains - 1].iter().chain([&pd]);
        let mut buffers: Vec<_> = (0..DEPTH)
            .map(|_| RegisteredBuf::alloc_in(pds.clone(), 4096).unwrap())
            .collect();
        let mut batch = SendBatch::with_capacity(DEPTH);

        for case in ["send", "recv", "batch"] {
            let mut elapsed = Duration::ZERO;
            for round in 0..WARMUP + ROUNDS {
                if case == "batch" {
                    for buf in buffers.drain(..) {
                        batch.push(buf, 0);
                    }
                }

                let start = Instant::now();
                match case {
                    "send" => {
                        for buf in buffers.drain(..) {
                            qp.post_send(buf, 0).unwrap();
                        }
                    }
                    "recv" => {
                        for buf in buffers.drain(..) {
                            qp.post_recv(buf, 0).unwrap();
                        }
                    }
                    _ => qp.post_send_batch(&mut batch).unwrap(),
                }
                let duration = start.elapsed();
                if round >= WARMUP {
                    elapsed += duration;
                }

                fake::complete_posted(IBV_WC_SUCCESS);
                cq.poll(DEPTH, |wc| buffers.push(one(wc))).unwrap();
                assert_eq!(buffers.len(), DEPTH);
            }

            let count = ROUNDS * u32::try_from(DEPTH).unwrap();
            let ns = elapsed.as_secs_f64() * 1e9 / f64::from(count);
            println!("{case} {domains} PDs: {ns:.2} ns/request");
        }
    }
}

/// Measures tracked polling with prequeued shared sends on the fake provider.
/// Run with `cargo test --release tracked_poll_cost -- --ignored --nocapture`.
#[test]
#[ignore = "manual timing run"]
fn tracked_poll_cost() {
    const DEPTH: usize = 64;
    const ROUNDS: usize = 4096;
    let ctx = fake::context();
    let pd = ctx.alloc_pd().unwrap();
    let cq = ctx.create_cq(u32::try_from(DEPTH).unwrap()).unwrap();
    let frozen = pd.alloc_buf(64).unwrap().freeze();

    for (batch, limit) in [(0, POLL_BATCH), (1, 1), (POLL_BATCH, POLL_BATCH)] {
        let polls = DEPTH / batch.max(1);
        let mut elapsed = Duration::ZERO;

        for _ in 0..ROUNDS {
            // Populate the tracker and provider outside the timed section.
            let mut tracker = cq.inner.lock();
            for tag in 0..polls * batch {
                let wr_id = tracker.insert(InFlight {
                    tag: tag as u64,
                    kind: WorkKind::Send,
                    qp_num: 1,
                    qp_id: 1,
                    held: SendParts::from(frozen.clone()).into(),
                });
                fake::push_completion(
                    &cq,
                    ibv_wc {
                        wr_id,
                        qp_num: 1,
                        status: IBV_WC_SUCCESS,
                        opcode: IBV_WC_SEND,
                        ..Default::default()
                    },
                );
            }
            drop(tracker);

            let mut total = 0;
            let start = Instant::now();
            for _ in 0..polls {
                total += cq
                    .poll(limit, |wc| {
                        black_box(wc.tag());
                    })
                    .unwrap();
            }
            elapsed += start.elapsed();
            assert_eq!(total, polls * batch);
        }

        let count = u32::try_from(ROUNDS * polls).unwrap();
        let ns = elapsed.as_secs_f64() * 1e9 / f64::from(count);
        println!("{batch} completions: {ns:.2} ns/poll");
    }
}
