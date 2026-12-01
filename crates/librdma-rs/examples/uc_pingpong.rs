//! UC send/receive ping-pong between two Macs over Thunderbolt RDMA, with a
//! TCP side channel to exchange queue pair details.
//!
//! ```text
//! host A: cargo run --release --example uc_pingpong -- <device> server 0.0.0.0:18515
//! host B: cargo run --release --example uc_pingpong -- <device> client <host A>:18515
//! ```
//!
//! `<device>` is an RDMA device name (run with `list` to print them). The
//! port must have an IPv4-mapped GID, i.e. the Thunderbolt interface needs
//! an IPv4 address.

#[allow(dead_code, reason = "shared between examples; each uses a subset")]
mod common;

use std::time::{Duration, Instant};
use std::{env, process};

use librdma_rs::{DeviceList, QpConfig};

use crate::common::{BoxResult, Session, wait_ok};

const MSG_LEN: usize = 4096;
const DEFAULT_ITERS: u32 = 1000;
const TIMEOUT: Duration = Duration::from_secs(10);

fn main() -> BoxResult<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let devices = DeviceList::new()?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["list"] => {
            for device in &devices {
                println!("{}", device.name().to_string_lossy());
            }
            Ok(())
        }
        [device, role @ ("server" | "client"), addr, ..] => {
            let iters = args.get(3).map_or(Ok(DEFAULT_ITERS), |n| n.parse())?;
            let device = devices
                .find(device)
                .ok_or_else(|| format!("no RDMA device named {device}"))?;
            run(Session::open(&device, role == "server", addr)?, iters)
        }
        _ => {
            eprintln!("usage: uc_pingpong list | <device> (server|client) <addr> [iterations]");
            process::exit(2);
        }
    }
}

fn run(mut session: Session, iters: u32) -> BoxResult<()> {
    let link = session
        .connect(&QpConfig::default(), 64)?
        .ok_or("queue pair creation failed")?;
    let mut qp = link.qp;
    let pd = link.pd;

    let mut send_buf = pd.alloc_buf(MSG_LEN)?;
    send_buf.fill(if session.server { b'S' } else { b'C' });
    qp.post_recv(pd.alloc_buf(MSG_LEN)?, 0)?;
    println!("connected: qp {}", qp.qp_num());
    // Both sides have a receive posted and are in RTS.
    session.barrier()?;

    let one = |completion: librdma_rs::Completion| {
        completion
            .into_buffers()
            .into_one()
            .map_err(|_| "expected one buffer")
    };
    let start = Instant::now();
    for i in 0..iters {
        let tag = u64::from(i);
        if session.server {
            let recv = one(wait_ok(&link.recv_cq, TIMEOUT)?)?;
            qp.post_recv(recv, tag)?;
            qp.post_send(send_buf, tag)?;
            send_buf = one(wait_ok(&link.send_cq, TIMEOUT)?)?;
        } else {
            qp.post_send(send_buf, tag)?;
            send_buf = one(wait_ok(&link.send_cq, TIMEOUT)?)?;
            let recv = one(wait_ok(&link.recv_cq, TIMEOUT)?)?;
            qp.post_recv(recv, tag)?;
        }
    }
    let elapsed = start.elapsed();
    println!(
        "{iters} round trips of {MSG_LEN} B in {elapsed:?} ({:.2} us/round trip)",
        elapsed.as_secs_f64() * 1e6 / f64::from(iters.max(1))
    );
    Ok(())
}
