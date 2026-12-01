//! Two-host hardware probe: checks behaviour the unit tests cannot, against
//! Apple's provider over a real Thunderbolt RDMA link. Every received payload
//! is verified byte for byte.
//!
//! Scenarios, each on its own freshly connected UC queue pair:
//!
//! 1. Message sizes from one 4 KiB frame to the 16,773,120-byte maximum.
//! 2. Gather/scatter: a two-part send into a two-part receive (skipped
//!    if the provider rejects two-entry queue pairs).
//! 3. Posting on one thread while another thread polls.
//! 4. TN3205's frame-count rule: a 16 KiB send into a 32 KiB receive
//!    (reported, not asserted).
//! 5. Traffic on a connected queue pair after memory regions on its
//!    protection domain were deregistered.
//!
//! ```text
//! host A: cargo run --release --example probe -- <device> server 0.0.0.0:18516
//! host B: cargo run --release --example probe -- <device> client <host A>:18516
//! ```
//!
//! `<device>` is an RDMA device name (`uc_pingpong list` prints them). The
//! port must have an IPv4-mapped GID. Exits non-zero if any scenario failed.

#![allow(clippy::cast_precision_loss, reason = "rates are only reported")]

#[allow(dead_code, reason = "shared between examples; each uses a subset")]
mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, process};

use librdma_rs::{DeviceList, QpConfig, RecvParts, RegisteredBuf, SendParts};

use crate::common::{BoxResult, Link, Session, fill, holds, wait, wait_ok};

const TIMEOUT: Duration = Duration::from_secs(10);
const FRAME: usize = 4096;
/// TN3205's maximum message size (4095 frames).
const MAX_MESSAGE: usize = 4095 * FRAME;

fn main() -> BoxResult<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let devices = DeviceList::new()?;
    let [device, role @ ("server" | "client"), addr] =
        args.iter().map(String::as_str).collect::<Vec<_>>()[..]
    else {
        eprintln!("usage: probe <device> (server|client) <addr>");
        process::exit(2);
    };
    let device = devices
        .find(device)
        .ok_or_else(|| format!("no RDMA device named {device}"))?;
    let mut session = Session::open(&device, role == "server", addr)?;

    let scenarios: [(&str, Scenario); 5] = [
        ("message sizes", sizes),
        ("gather/scatter", gather_scatter),
        ("concurrent posting and polling", concurrent),
        ("frame-count mismatch", frame_mismatch),
        ("deregistration while connected", dereg_while_connected),
    ];
    let mut failed = 0;
    for (name, scenario) in scenarios {
        println!("== {name}");
        let result = scenario(&mut session);
        if let Err(error) = &result {
            println!("  FAILED: {error}");
            failed += 1;
        }
        // Both sides finish a scenario before the next one starts.
        let (_, peer_ok) = session.agree(result.is_ok())?;
        if !peer_ok {
            println!("  (peer reported a failure)");
        }
    }
    println!("== {failed} scenario(s) failed on this side");
    if failed > 0 {
        process::exit(1);
    }
    Ok(())
}

/// A probe step, run in lockstep on both hosts.
type Scenario = fn(&mut Session) -> BoxResult<()>;

fn one(completion: librdma_rs::Completion) -> BoxResult<RegisteredBuf> {
    completion
        .into_buffers()
        .into_one()
        .map_err(|_| "expected one buffer".into())
}

/// Wide queues, so a maximum-size message (4095 frames) fits.
fn wide() -> QpConfig {
    QpConfig {
        max_send_wr: 4095,
        max_recv_wr: 4095,
        ..QpConfig::default()
    }
}

/// Ping-pong at each size: the client sends, the server checks the payload
/// and answers with its own, which the client checks. Receive buffers are
/// zeroed before reuse, so a missing delivery cannot pass as stale data.
/// Reported times exclude the checking.
fn sizes(session: &mut Session) -> BoxResult<()> {
    let cases: [(usize, u32); 5] = [
        (FRAME, 1000),
        (2 * FRAME, 1000),
        (16 * FRAME, 500),
        (256 * FRAME, 50),
        (MAX_MESSAGE, 5),
    ];
    let (outgoing, incoming) = if session.server { (2, 1) } else { (1, 2) };
    for (size, iters) in cases {
        let Link {
            pd,
            mut qp,
            send_cq,
            recv_cq,
        } = session
            .connect(&wide(), 16)?
            .ok_or("queue pair creation failed")?;
        let mut send = pd.alloc_buf(size)?;
        fill(&mut send, outgoing);
        qp.post_recv(pd.alloc_buf(size)?, 0)?;
        session.barrier()?;

        let start = Instant::now();
        let mut checking = Duration::ZERO;
        for i in 0..iters {
            let tag = u64::from(i);
            if !session.server {
                qp.post_send(send, tag)?;
                send = one(wait_ok(&send_cq, TIMEOUT)?)?;
            }
            let received = wait_ok(&recv_cq, TIMEOUT)?;
            let len = received.byte_len();
            let mut buf = one(received)?;
            let check = Instant::now();
            if len != size || !holds(&buf, incoming) {
                return Err(format!("{size} B message {i}: payload mismatch ({len} B)").into());
            }
            buf.fill(0);
            checking += check.elapsed();
            if i + 1 < iters {
                qp.post_recv(buf, tag)?;
            }
            if session.server {
                qp.post_send(send, tag)?;
                send = one(wait_ok(&send_cq, TIMEOUT)?)?;
            }
        }
        let elapsed = start.elapsed().saturating_sub(checking).as_secs_f64();
        let iters = f64::from(iters);
        println!(
            "  {size:>9} B: {iters:>4} round trips, {:>9.2} us each, {:>5.2} GB/s each way, payloads verified",
            elapsed * 1e6 / iters,
            iters * size as f64 / elapsed / 1e9,
        );
        session.barrier()?;
    }
    Ok(())
}

/// A two-part gather send (4 KiB + 8 KiB) into a two-part scatter receive.
fn gather_scatter(session: &mut Session) -> BoxResult<()> {
    let config = QpConfig {
        max_send_sge: 2,
        max_recv_sge: 2,
        ..QpConfig::default()
    };
    let Some(Link {
        pd,
        mut qp,
        send_cq,
        recv_cq,
    }) = session.connect(&config, 16)?
    else {
        println!("  two-SGE queue pairs are not supported; skipped");
        return Ok(());
    };
    let cap = qp.capabilities()?;
    println!(
        "  granted: {} send SGEs, {} receive SGEs",
        cap.max_send_sge, cap.max_recv_sge
    );
    if session.server {
        let mut parts = RecvParts::new();
        parts.push(pd.alloc_buf(FRAME)?).map_err(|_| "parts full")?;
        parts
            .push(pd.alloc_buf(2 * FRAME)?)
            .map_err(|_| "parts full")?;
        qp.post_recv_scatter(parts, 1)?;
        session.barrier()?;
        let received = wait_ok(&recv_cq, TIMEOUT)?;
        if received.byte_len() != 3 * FRAME {
            return Err(
                format!("received {} B, expected {}", received.byte_len(), 3 * FRAME).into(),
            );
        }
        let bufs: Vec<_> = received.into_buffers().into_iter().collect();
        if !(holds(&bufs[0], 1) && holds(&bufs[1], 2)) {
            return Err("scattered payload mismatch".into());
        }
        println!("  gathered 4 KiB + 8 KiB arrived scattered into 4 KiB + 8 KiB, verified");
    } else {
        let mut header = pd.alloc_buf(FRAME)?;
        let mut payload = pd.alloc_buf(2 * FRAME)?;
        fill(&mut header, 1);
        fill(&mut payload, 2);
        let mut parts = SendParts::new();
        parts.push(header).map_err(|_| "parts full")?;
        parts.push(payload).map_err(|_| "parts full")?;
        session.barrier()?;
        qp.post_send_gather(parts, 1)?;
        wait_ok(&send_cq, TIMEOUT)?;
        println!("  sent a 4 KiB + 8 KiB gather");
    }
    Ok(())
}

/// The client streams messages; on both sides one thread posts while another
/// polls, handing buffers back over a channel.
#[allow(clippy::too_many_lines, reason = "one scenario, both roles")]
fn concurrent(session: &mut Session) -> BoxResult<()> {
    const MESSAGES: u64 = 20_000;
    const WINDOW: usize = 64;
    let Link {
        pd,
        mut qp,
        send_cq,
        recv_cq,
    } = session
        .connect(
            &QpConfig {
                max_send_wr: 256,
                max_recv_wr: 256,
                ..QpConfig::default()
            },
            256,
        )?
        .ok_or("queue pair creation failed")?;
    let cq = if session.server { recv_cq } else { send_cq };
    let (tx, rx) = mpsc::channel::<BoxResult<(u64, RegisteredBuf)>>();
    let stop = Arc::new(AtomicBool::new(false));
    let poller = {
        let stop = Arc::clone(&stop);
        let server = session.server;
        thread::spawn(move || {
            let mut expected = 0;
            while !stop.load(Ordering::Relaxed) {
                let mut batch = Vec::new();
                if let Err(error) = cq.poll(32, |completion| batch.push(completion)) {
                    let _ = tx.send(Err(error.into()));
                    return;
                }
                for completion in batch {
                    let result = (|| {
                        if !completion.status().is_success() {
                            return Err(format!("completion failed: {completion:?}").into());
                        }
                        let tag = completion.tag();
                        let buf = one(completion)?;
                        if server {
                            // UC delivers in order; the payload carries the sequence number.
                            if tag != 0
                                || !holds(&buf[8..], expected)
                                || buf[..8] != expected.to_le_bytes()
                            {
                                return Err(format!("message {expected}: payload mismatch").into());
                            }
                            expected += 1;
                        }
                        Ok((tag, buf))
                    })();
                    if tx.send(result).is_err() {
                        return;
                    }
                }
            }
        })
    };

    let start = Instant::now();
    let deadline = start + Duration::from_secs(60);
    let outcome = (|| -> BoxResult<()> {
        if session.server {
            for _ in 0..WINDOW {
                qp.post_recv(pd.alloc_buf(FRAME)?, 0)?;
            }
            session.barrier()?;
            for received in 0..MESSAGES {
                let (_, buf) =
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
                if received + (WINDOW as u64) < MESSAGES {
                    qp.post_recv(buf, 0)?;
                }
            }
        } else {
            let mut free: Vec<RegisteredBuf> = (0..WINDOW)
                .map(|_| pd.alloc_buf(FRAME))
                .collect::<Result<_, _>>()?;
            session.barrier()?;
            let mut sent = 0;
            let mut completed = 0;
            while completed < MESSAGES {
                while sent < MESSAGES {
                    let Some(mut buf) = free.pop() else { break };
                    buf[..8].copy_from_slice(&sent.to_le_bytes());
                    fill(&mut buf[8..], sent);
                    qp.post_send(buf, sent)?;
                    sent += 1;
                }
                let (_, buf) =
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
                free.push(buf);
                completed += 1;
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    poller.join().map_err(|_| "poller panicked")?;
    outcome?;
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "  {MESSAGES} x 4 KiB with a {WINDOW}-deep window: {:.2} s, {:.0} msg/s, {:.2} GB/s, posting and polling on separate threads",
        elapsed,
        MESSAGES as f64 / elapsed,
        MESSAGES as f64 * FRAME as f64 / elapsed / 1e9,
    );
    Ok(())
}

/// TN3205: a receive must span the same number of frames as its send.
fn frame_mismatch(session: &mut Session) -> BoxResult<()> {
    let Link {
        pd,
        mut qp,
        send_cq,
        recv_cq,
    } = session
        .connect(&QpConfig::default(), 16)?
        .ok_or("queue pair creation failed")?;
    let short = Duration::from_secs(3);
    if session.server {
        qp.post_recv(pd.alloc_buf(8 * FRAME)?, 1)?;
        session.barrier()?;
        match wait(&recv_cq, short) {
            Ok(completion) => println!(
                "  32 KiB receive of a 16 KiB send: {} ({} B)",
                completion.status(),
                completion.byte_len()
            ),
            Err(error) => println!("  32 KiB receive of a 16 KiB send: no completion ({error})"),
        }
    } else {
        let mut buf = pd.alloc_buf(4 * FRAME)?;
        fill(&mut buf, 7);
        session.barrier()?;
        qp.post_send(buf, 1)?;
        match wait(&send_cq, short) {
            Ok(completion) => println!(
                "  16 KiB send into a 32 KiB receive: {}",
                completion.status()
            ),
            Err(error) => println!("  16 KiB send into a 32 KiB receive: no completion ({error})"),
        }
    }
    Ok(())
}

/// One verified send before and one after deregistering memory regions on
/// the link's protection domain (which breaks INIT of later queue pairs on
/// that domain).
fn dereg_while_connected(session: &mut Session) -> BoxResult<()> {
    let Link {
        pd,
        mut qp,
        send_cq,
        recv_cq,
    } = session
        .connect(&QpConfig::default(), 16)?
        .ok_or("queue pair creation failed")?;
    for (round, seed) in [("before", 11), ("after", 12)] {
        if seed == 12 {
            for _ in 0..4 {
                drop(pd.alloc_buf(FRAME)?);
            }
        }
        if session.server {
            qp.post_recv(pd.alloc_buf(FRAME)?, 0)?;
            session.barrier()?;
            let completion = wait_ok(&recv_cq, TIMEOUT)?;
            if !holds(&one(completion)?, seed) {
                return Err(format!("payload {round} deregistration corrupted").into());
            }
        } else {
            let mut buf = pd.alloc_buf(FRAME)?;
            fill(&mut buf, seed);
            session.barrier()?;
            qp.post_send(buf, 0)?;
            wait_ok(&send_cq, TIMEOUT)?;
        }
        println!("  send {round} deregistering 4 regions: ok");
    }
    Ok(())
}
