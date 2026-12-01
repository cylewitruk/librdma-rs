//! Model-based property test of tracked buffer ownership.
//!
//! Random sequences of posts (single, shared, gather, scatter, batched),
//! injected provider failures, completions, polls, freezes and thaws run
//! against the fake provider and a simple model. After every step the CQs'
//! in-flight counts must match the model, and every completion must return
//! exactly the model's buffers. At the end everything is dropped in random
//! order, and every registration must be deregistered exactly once, after
//! the queues that could still reference it.

#![allow(
    clippy::unwrap_in_result,
    reason = "unwraps assert the test's own invariants; model mismatches use prop_assert"
)]

use std::collections::{HashMap, VecDeque};

use librdma_sys::{IBV_WC_SUCCESS, IBV_WC_WR_FLUSH_ERR};
use proptest::prelude::*;

use super::{
    BatchPostError, Completion, CompletionQueue, QpConfig, QueuePair, RecvBatch, RecvParts,
    SendBatch, SendParts, WorkKind,
};
use crate::fake;
use crate::{Context, FrozenBuf, ProtectionDomain, RegisteredBuf};

/// Buffers in the pool.
const BUFS: usize = 6;

/// Queue pair `i`: (PD index, send CQ index, receive CQ index, max SGEs).
const QPS: [(usize, usize, usize, u32); 2] = [(0, 0, 0, 2), (1, 0, 1, 1)];

#[derive(Clone, Debug)]
enum Op {
    /// Send `bufs`; those selected by `shared` are sent from their frozen
    /// handle. One owned part posts with `post_send`, one shared part with
    /// `post_send_shared`, more with `post_send_gather`.
    Send {
        qp: usize,
        bufs: Vec<usize>,
        shared: u8,
    },
    /// Receive into `bufs` (`post_recv` or `post_recv_scatter`).
    Recv {
        qp: usize,
        bufs: Vec<usize>,
    },
    /// Post one request per item, owned buffers only.
    Batch {
        qp: usize,
        recv: bool,
        items: Vec<Vec<usize>>,
    },
    /// Make the next post of a direction fail at chain index `at`.
    Inject {
        recv: bool,
        at: usize,
        hide: bool,
    },
    /// Complete a posted request the provider accepted.
    Complete {
        pick: usize,
        ok: bool,
    },
    Poll {
        cq: usize,
        max: usize,
    },
    Freeze {
        buf: usize,
    },
    Thaw {
        buf: usize,
    },
    /// Destroy a queue pair mid-run: its in-flight buffers are released and
    /// its queued completions are skipped by later polls.
    DestroyQp {
        qp: usize,
    },
}

fn op() -> impl Strategy<Value = Op> {
    let bufs = |max| proptest::collection::vec(0..BUFS, 1..=max);
    prop_oneof![
        3 => (0..2_usize, bufs(3), any::<u8>()).prop_map(|(qp, bufs, shared)| Op::Send { qp, bufs, shared }),
        3 => (0..2_usize, bufs(2)).prop_map(|(qp, bufs)| Op::Recv { qp, bufs }),
        2 => (0..2_usize, any::<bool>(), proptest::collection::vec(bufs(2), 1..=3))
            .prop_map(|(qp, recv, items)| Op::Batch { qp, recv, items }),
        1 => (any::<bool>(), 0..3_usize, any::<bool>()).prop_map(|(recv, at, hide)| Op::Inject { recv, at, hide }),
        4 => (any::<usize>(), any::<bool>()).prop_map(|(pick, ok)| Op::Complete { pick, ok }),
        3 => (0..2_usize, 0..4_usize).prop_map(|(cq, max)| Op::Poll { cq, max }),
        1 => (0..BUFS).prop_map(|buf| Op::Freeze { buf }),
        1 => (0..BUFS).prop_map(|buf| Op::Thaw { buf }),
        1 => (0..2_usize).prop_map(|qp| Op::DestroyQp { qp }),
    ]
}

/// A request the crate tracks, per the model.
#[derive(Debug)]
struct Request {
    tag: u64,
    qp: usize,
    kind: WorkKind,
    owned: Vec<usize>,
    shared: Vec<usize>,
    /// Index in `fake::posted()`, if the provider accepted it; `None` if it
    /// is stuck after an unidentified rejection.
    recorded: Option<usize>,
    completed: bool,
}

impl Request {
    fn cq(&self) -> usize {
        let (_, send_cq, recv_cq, _) = QPS[self.qp];
        match self.kind {
            WorkKind::Send => send_cq,
            WorkKind::Recv => recv_cq,
        }
    }
}

/// The real objects and the model.
struct World {
    ctx: Context,
    pds: [ProtectionDomain; 2],
    cqs: [CompletionQueue; 2],
    /// `None` once destroyed mid-run.
    qps: [Option<QueuePair>; 2],
    qp_ptrs: [usize; 2],
    /// For each QP destroyed mid-run: its address and the MRs of requests
    /// it had outstanding, which must be released after it.
    destroyed_with: Vec<(usize, Vec<usize>)>,
    /// Test-held owned buffers, by id.
    free: Vec<Option<RegisteredBuf>>,
    /// Test-held frozen handles, by id.
    frozen: Vec<Option<FrozenBuf>>,
    /// Bit `i`: registered with PD `i`.
    buf_pds: Vec<u8>,
    /// Each buffer's memory regions, as (MR, PD) addresses.
    buf_mrs: Vec<Vec<(usize, usize)>>,
    by_addr: HashMap<u64, usize>,
    /// Unpolled shared sends per frozen buffer.
    shared_outstanding: Vec<usize>,
    requests: Vec<Request>,
    /// Tags of completed requests per CQ, in completion order, with status.
    queues: [VecDeque<(u64, bool)>; 2],
    /// Pending injected failure per direction (send, recv): (at, hide).
    injected: [Option<(usize, bool)>; 2],
    next_tag: u64,
    recorded: usize,
}

impl World {
    fn new(buf_pds: &[u8], lens: &[usize]) -> Self {
        fake::reset();
        let ctx = fake::context();
        let pds = [ctx.alloc_pd().unwrap(), ctx.alloc_pd().unwrap()];
        let cqs = [ctx.create_cq(64).unwrap(), ctx.create_cq(64).unwrap()];
        let qps = QPS.map(|(pd, send_cq, recv_cq, sge)| {
            let config = QpConfig {
                max_send_sge: sge,
                max_recv_sge: sge,
                ..QpConfig::default()
            };
            pds[pd]
                .create_qp(&cqs[send_cq], &cqs[recv_cq], &config)
                .unwrap()
        });
        let mut free = Vec::new();
        let mut by_addr = HashMap::new();
        let mut buf_mrs = Vec::new();
        for (id, (&mask, &len)) in buf_pds.iter().zip(lens).enumerate() {
            let in_pds = (0..2).filter(|i| mask & (1 << i) != 0).map(|i| &pds[i]);
            let buf = RegisteredBuf::alloc_in(in_pds, len).unwrap();
            by_addr.insert(buf.addr(), id);
            buf_mrs.push(
                buf.regions()
                    .iter()
                    .map(|mr| (mr.as_ptr() as usize, mr.pd().as_ptr() as usize))
                    .collect(),
            );
            free.push(Some(buf));
        }
        Self {
            ctx,
            pds,
            cqs,
            qp_ptrs: qps.each_ref().map(|qp| qp.as_ptr() as usize),
            qps: qps.map(Some),
            destroyed_with: Vec::new(),
            free,
            frozen: (0..BUFS).map(|_| None).collect(),
            buf_pds: buf_pds.to_vec(),
            buf_mrs,
            by_addr,
            shared_outstanding: vec![0; BUFS],
            requests: Vec::new(),
            queues: [VecDeque::new(), VecDeque::new()],
            injected: [None, None],
            next_tag: 0,
            recorded: 0,
        }
    }

    fn tag(&mut self) -> u64 {
        self.next_tag += 1;
        self.next_tag
    }

    /// Whether the crate's validation accepts `parts` buffers on `qp`.
    fn valid(&self, qp: usize, parts: &[usize]) -> bool {
        let (pd, _, _, sge) = QPS[qp];
        parts.len() <= sge as usize && parts.iter().all(|&id| self.buf_pds[id] & (1 << pd) != 0)
    }

    /// Takes owned buffers out of the pool, or `None` (leaving the pool
    /// untouched) if any is unavailable or repeated.
    fn take_owned(&mut self, ids: &[usize]) -> Option<Vec<RegisteredBuf>> {
        let mut seen = 0_u8;
        for &id in ids {
            if self.free[id].is_none() || seen & (1 << id) != 0 {
                return None;
            }
            seen |= 1 << id;
        }
        Some(
            ids.iter()
                .map(|&id| self.free[id].take().unwrap())
                .collect(),
        )
    }

    fn give_back(&mut self, bufs: impl IntoIterator<Item = RegisteredBuf>) {
        for buf in bufs {
            let id = self.by_addr[&buf.addr()];
            assert!(self.free[id].is_none());
            self.free[id] = Some(buf);
        }
    }

    /// Predicts a provider call posting `n` valid requests: how many it
    /// records and whether the rejection (if any) is identified.
    fn provider_outcome(&mut self, recv: bool, n: usize) -> (usize, Option<bool>) {
        match self.injected[usize::from(recv)] {
            Some((at, hide)) if at < n => {
                self.injected[usize::from(recv)] = None;
                (at, Some(hide && n > 1))
            }
            _ => (n, None),
        }
    }

    /// Records the model of `n` submitted requests, given the provider's
    /// outcome; returns how many the crate reports posted (`None` if
    /// unknown).
    fn track(
        &mut self,
        submitted: Vec<(u64, WorkKind, Vec<usize>, Vec<usize>)>,
        qp: usize,
        accepted: usize,
        hidden: Option<bool>,
    ) -> Option<usize> {
        let keep = if hidden == Some(true) {
            submitted.len()
        } else {
            accepted
        };
        for (i, (tag, kind, owned, shared)) in submitted.into_iter().enumerate().take(keep) {
            let recorded = (i < accepted).then(|| {
                self.recorded += 1;
                self.recorded - 1
            });
            for &id in &shared {
                self.shared_outstanding[id] += 1;
            }
            self.requests.push(Request {
                tag,
                qp,
                kind,
                owned,
                shared,
                recorded,
                completed: false,
            });
        }
        (hidden != Some(true)).then_some(accepted)
    }

    fn apply(&mut self, op: Op) -> Result<(), TestCaseError> {
        match op {
            Op::Send { qp, bufs, shared } => self.send(qp, &bufs, shared)?,
            Op::Recv { qp, bufs } => self.recv(qp, &bufs)?,
            Op::Batch { qp, recv, items } => self.batch(qp, recv, &items)?,
            Op::Inject { recv, at, hide } => {
                let slot = &mut self.injected[usize::from(recv)];
                if slot.is_none() {
                    *slot = Some((at, hide));
                    let verb = if recv {
                        "ibv_post_recv"
                    } else {
                        "ibv_post_send"
                    };
                    if hide {
                        fake::fail_next_hidden_at(verb, at);
                    } else {
                        fake::fail_next_at(verb, at);
                    }
                }
            }
            Op::Complete { pick, ok } => {
                let open: Vec<usize> = (0..self.requests.len())
                    .filter(|&i| self.requests[i].recorded.is_some() && !self.requests[i].completed)
                    .collect();
                if !open.is_empty() {
                    let request = &mut self.requests[open[pick % open.len()]];
                    request.completed = true;
                    let posted = &fake::posted()[request.recorded.unwrap()];
                    let status = if ok {
                        IBV_WC_SUCCESS
                    } else {
                        IBV_WC_WR_FLUSH_ERR
                    };
                    fake::complete(posted, status);
                    let cq = request.cq();
                    self.queues[cq].push_back((request.tag, ok));
                }
            }
            Op::Poll { cq, max } => self.poll(cq, max)?,
            Op::DestroyQp { qp } => {
                if let Some(queue_pair) = self.qps[qp].take() {
                    let (gone, kept): (Vec<Request>, Vec<Request>) = self
                        .requests
                        .drain(..)
                        .partition(|request| request.qp == qp);
                    self.requests = kept;
                    let mrs = gone
                        .iter()
                        .flat_map(|request| request.owned.iter().chain(&request.shared))
                        .flat_map(|&id| self.buf_mrs[id].iter().map(|&(mr, _)| mr))
                        .collect();
                    self.destroyed_with.push((self.qp_ptrs[qp], mrs));
                    for request in gone {
                        for &id in &request.shared {
                            self.shared_outstanding[id] -= 1;
                        }
                        for queue in &mut self.queues {
                            queue.retain(|&(tag, _)| tag != request.tag);
                        }
                    }
                    drop(queue_pair);
                }
            }
            Op::Freeze { buf } => {
                if let Some(owned) = self.free[buf].take() {
                    self.frozen[buf] = Some(owned.freeze());
                }
            }
            Op::Thaw { buf } => {
                if let Some(frozen) = self.frozen[buf].take() {
                    match frozen.try_thaw() {
                        Ok(owned) => {
                            prop_assert_eq!(self.shared_outstanding[buf], 0);
                            self.free[buf] = Some(owned);
                        }
                        Err(frozen) => {
                            prop_assert!(self.shared_outstanding[buf] > 0);
                            self.frozen[buf] = Some(frozen);
                        }
                    }
                }
            }
        }
        self.check()
    }

    fn send(&mut self, qp: usize, bufs: &[usize], shared: u8) -> Result<(), TestCaseError> {
        if self.qps[qp].is_none() {
            return Ok(());
        }
        let is_shared = |i: usize| shared & (1 << i) != 0;
        let owned_ids: Vec<usize> = (0..bufs.len())
            .filter(|&i| !is_shared(i))
            .map(|i| bufs[i])
            .collect();
        let shared_ids: Vec<usize> = (0..bufs.len())
            .filter(|&i| is_shared(i))
            .map(|i| bufs[i])
            .collect();
        if shared_ids.iter().any(|&id| self.frozen[id].is_none()) {
            return Ok(());
        }
        let Some(mut owned) = self.take_owned(&owned_ids) else {
            return Ok(());
        };
        let valid = self.valid(qp, bufs);
        let (accepted, hidden) = if valid {
            self.provider_outcome(false, 1)
        } else {
            (0, None)
        };
        let posted = valid && accepted == 1;
        let tag = self.tag();
        self.track(
            vec![(tag, WorkKind::Send, owned_ids.clone(), shared_ids.clone())],
            qp,
            accepted,
            hidden,
        );

        if bufs.len() == 1 && owned.len() == 1 {
            let result = self.qps[qp]
                .as_mut()
                .unwrap()
                .post_send(owned.pop().unwrap(), tag);
            prop_assert_eq!(result.is_ok(), posted);
            if let Err(err) = result {
                self.give_back([err.into_inner()]);
            }
        } else if bufs.len() == 1 {
            let frozen = self.frozen[shared_ids[0]].clone().unwrap();
            prop_assert_eq!(
                self.qps[qp]
                    .as_mut()
                    .unwrap()
                    .post_send_shared(&frozen, tag)
                    .is_ok(),
                posted
            );
        } else {
            let mut parts = SendParts::new();
            let mut owned = owned.into_iter();
            for (i, &id) in bufs.iter().enumerate() {
                if is_shared(i) {
                    parts.push(self.frozen[id].clone().unwrap()).unwrap();
                } else {
                    parts.push(owned.next().unwrap()).unwrap();
                }
            }
            let result = self.qps[qp].as_mut().unwrap().post_send_gather(parts, tag);
            prop_assert_eq!(result.is_ok(), posted);
            if let Err(err) = result {
                let returned = err.into_inner().into_iter().filter_map(|part| match part {
                    super::SendPart::Owned(buf) => Some(buf),
                    super::SendPart::Shared(_) => None,
                });
                self.give_back(returned);
            }
        }
        Ok(())
    }

    fn recv(&mut self, qp: usize, bufs: &[usize]) -> Result<(), TestCaseError> {
        if self.qps[qp].is_none() {
            return Ok(());
        }
        let Some(owned) = self.take_owned(bufs) else {
            return Ok(());
        };
        let valid = self.valid(qp, bufs);
        let (accepted, hidden) = if valid {
            self.provider_outcome(true, 1)
        } else {
            (0, None)
        };
        let posted = valid && accepted == 1;
        let tag = self.tag();
        self.track(
            vec![(tag, WorkKind::Recv, bufs.to_vec(), Vec::new())],
            qp,
            accepted,
            hidden,
        );

        if owned.len() == 1 {
            let result = self.qps[qp]
                .as_mut()
                .unwrap()
                .post_recv(owned.into_iter().next().unwrap(), tag);
            prop_assert_eq!(result.is_ok(), posted);
            if let Err(err) = result {
                self.give_back([err.into_inner()]);
            }
        } else {
            let mut parts = RecvParts::new();
            for buf in owned {
                parts.push(buf).unwrap();
            }
            let result = self.qps[qp].as_mut().unwrap().post_recv_scatter(parts, tag);
            prop_assert_eq!(result.is_ok(), posted);
            if let Err(err) = result {
                self.give_back(err.into_inner());
            }
        }
        Ok(())
    }

    fn batch(&mut self, qp: usize, recv: bool, items: &[Vec<usize>]) -> Result<(), TestCaseError> {
        if self.qps[qp].is_none() {
            return Ok(());
        }
        let all: Vec<usize> = items.iter().flatten().copied().collect();
        let Some(owned) = self.take_owned(&all) else {
            return Ok(());
        };
        let kind = if recv { WorkKind::Recv } else { WorkKind::Send };
        let valid = items.iter().all(|item| self.valid(qp, item));
        let (accepted, hidden) = if valid {
            self.provider_outcome(recv, items.len())
        } else {
            (0, None)
        };
        let submitted: Vec<_> = items
            .iter()
            .map(|item| (self.tag(), kind, item.clone(), Vec::new()))
            .collect();
        let tags: Vec<u64> = submitted.iter().map(|request| request.0).collect();
        let expected = if valid {
            self.track(submitted, qp, accepted, hidden)
        } else {
            Some(0)
        };
        let fully_posted = valid && accepted == items.len();

        let mut owned = owned.into_iter();
        let returned: Vec<RegisteredBuf> = if recv {
            let mut batch = RecvBatch::new();
            for (item, &tag) in items.iter().zip(&tags) {
                let mut parts = RecvParts::new();
                for _ in item {
                    parts.push(owned.next().unwrap()).unwrap();
                }
                batch.push(parts, tag);
            }
            let result = self.qps[qp].as_mut().unwrap().post_recv_batch(&mut batch);
            check_batch(result, fully_posted, expected)?;
            batch.drain().flat_map(|(parts, _)| parts).collect()
        } else {
            let mut batch = SendBatch::new();
            for (item, &tag) in items.iter().zip(&tags) {
                let mut parts = SendParts::new();
                for _ in item {
                    parts.push(owned.next().unwrap()).unwrap();
                }
                batch.push(parts, tag);
            }
            let result = self.qps[qp].as_mut().unwrap().post_send_batch(&mut batch);
            check_batch(result, fully_posted, expected)?;
            batch
                .drain()
                .flat_map(|(parts, _)| parts)
                .filter_map(|part| match part {
                    super::SendPart::Owned(buf) => Some(buf),
                    super::SendPart::Shared(_) => None,
                })
                .collect()
        };
        self.give_back(returned);
        Ok(())
    }

    fn poll(&mut self, cq: usize, max: usize) -> Result<(), TestCaseError> {
        let mut completions: Vec<Completion> = Vec::new();
        self.cqs[cq]
            .poll(max, |completion| completions.push(completion))
            .unwrap();
        prop_assert_eq!(completions.len(), max.min(self.queues[cq].len()));
        for completion in completions {
            let (tag, ok) = self.queues[cq].pop_front().unwrap();
            prop_assert_eq!(completion.tag(), tag);
            prop_assert_eq!(completion.status().is_success(), ok);
            let index = self
                .requests
                .iter()
                .position(|request| request.tag == tag)
                .unwrap();
            let request = self.requests.remove(index);
            prop_assert_eq!(completion.kind(), request.kind);
            for &id in &request.shared {
                self.shared_outstanding[id] -= 1;
            }
            let returned: Vec<RegisteredBuf> = completion.into_buffers().into_iter().collect();
            let ids: Vec<usize> = returned
                .iter()
                .map(|buf| self.by_addr[&buf.addr()])
                .collect();
            prop_assert_eq!(ids, request.owned);
            self.give_back(returned);
        }
        Ok(())
    }

    fn check(&self) -> Result<(), TestCaseError> {
        for (cq, queue) in self.cqs.iter().enumerate() {
            let expected = self
                .requests
                .iter()
                .filter(|request| request.cq() == cq)
                .count();
            prop_assert_eq!(queue.in_flight(), expected, "in-flight count of CQ {}", cq);
        }
        prop_assert_eq!(fake::posted().len(), self.recorded);
        Ok(())
    }

    /// Drops everything in the order given by `keys` and checks teardown.
    fn teardown(self, keys: &[u64]) -> Result<(), TestCaseError> {
        let mrs: Vec<(usize, usize)> = self.buf_mrs.iter().flatten().copied().collect();
        let qp_ptrs = self.qp_ptrs;
        let cq_ptrs = self.cqs.each_ref().map(|cq| cq.as_ptr() as usize);
        // Each request still tracked: (its QP, its buffers' MRs).
        let mut outstanding: Vec<(usize, Vec<usize>)> = self
            .requests
            .iter()
            .map(|request| {
                let ids = request.owned.iter().chain(&request.shared);
                let mrs = ids
                    .flat_map(|&id| self.buf_mrs[id].iter().map(|&(mr, _)| mr))
                    .collect();
                (qp_ptrs[request.qp], mrs)
            })
            .collect();
        outstanding.extend(self.destroyed_with.iter().cloned());
        let Self {
            ctx,
            pds,
            cqs,
            qps,
            free,
            frozen,
            ..
        } = self;
        let mut objects: Vec<Option<Object>> = Vec::new();
        objects.extend(free.into_iter().flatten().map(|buf| Some(Object::Buf(buf))));
        objects.extend(
            frozen
                .into_iter()
                .flatten()
                .map(|buf| Some(Object::Frozen(buf))),
        );
        objects.extend(qps.into_iter().flatten().map(|qp| Some(Object::Qp(qp))));
        objects.extend(cqs.map(|cq| Some(Object::Cq(cq))));
        objects.extend(pds.map(|pd| Some(Object::Pd(pd))));
        objects.push(Some(Object::Ctx(ctx)));

        let mut order: Vec<(u64, usize)> = keys.iter().copied().zip(0..objects.len()).collect();
        order.sort_unstable();
        for (_, index) in order {
            drop(objects[index].take());
        }

        let log = fake::event_log();
        let at = |verb: &str, ptr: usize| {
            let mut hits = log
                .iter()
                .enumerate()
                .filter(|(_, event)| event.0 == verb && event.1 == ptr);
            let first = hits.next().map(|(i, _)| i);
            (first, hits.count())
        };
        prop_assert_eq!(
            log.len(),
            mrs.len() + 2 + 2 + 2 + 1,
            "teardown calls: {:?}",
            log
        );
        prop_assert_eq!(log.last().map(|&(verb, _)| verb), Some("ibv_close_device"));
        for &(mr, pd) in &mrs {
            let (dereg, again) = at("ibv_dereg_mr", mr);
            prop_assert_eq!(again, 0, "MR {:#x} deregistered twice", mr);
            prop_assert!(dereg.is_some(), "MR {:#x} never deregistered", mr);
            prop_assert!(dereg < at("ibv_dealloc_pd", pd).0, "MR outlived its PD");
        }
        for (qp, &(_, send_cq, recv_cq, _)) in QPS.iter().enumerate() {
            let destroyed = at("ibv_destroy_qp", qp_ptrs[qp]).0;
            prop_assert!(destroyed.is_some());
            for cq in [send_cq, recv_cq] {
                prop_assert!(
                    destroyed < at("ibv_destroy_cq", cq_ptrs[cq]).0,
                    "CQ {} before QP {}",
                    cq,
                    qp
                );
            }
        }
        // Buffers still in flight are released once their QP is destroyed.
        for (qp, request_mrs) in &outstanding {
            for &mr in request_mrs {
                let dereg = at("ibv_dereg_mr", mr).0;
                prop_assert!(
                    at("ibv_destroy_qp", *qp).0 < dereg,
                    "in-flight MR released before its QP"
                );
            }
        }
        Ok(())
    }
}

/// Something dropped during teardown.
#[allow(dead_code, reason = "held only to be dropped")]
enum Object {
    Buf(RegisteredBuf),
    Frozen(FrozenBuf),
    Qp(QueuePair),
    Cq(CompletionQueue),
    Pd(ProtectionDomain),
    Ctx(Context),
}

fn check_batch(
    result: Result<(), BatchPostError>,
    fully_posted: bool,
    expected: Option<usize>,
) -> Result<(), TestCaseError> {
    match result {
        Ok(()) => prop_assert!(fully_posted),
        Err(err) => {
            prop_assert!(!fully_posted);
            prop_assert_eq!(err.posted(), expected);
        }
    }
    Ok(())
}

proptest! {
    // Miri is ~1000x slower; a few cases still check every unsafe path.
    #![proptest_config(ProptestConfig::with_cases(if cfg!(miri) { 4 } else { 512 }))]

    #[test]
    fn tracked_ownership_matches_the_model(
        buf_pds in proptest::collection::vec(1..=3_u8, BUFS),
        lens in proptest::collection::vec(1..512_usize, BUFS),
        ops in proptest::collection::vec(op(), 0..60),
        keys in proptest::collection::vec(any::<u64>(), 2 * BUFS + 7),
    ) {
        let mut world = World::new(&buf_pds, &lens);
        for op in ops {
            world.apply(op)?;
        }
        world.teardown(&keys)?;
    }
}
