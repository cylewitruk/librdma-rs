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

use std::error::Error;
use std::io::{self, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;
use std::{env, process};

use librdma_rs::{
    CompletionQueue, DeviceList, Gid, GlobalRoute, InitAttr, QpConfig, RegisteredBuf, RtrAttr,
};

const PORT: u8 = 1;
const MSG_LEN: usize = 4096;
const DEFAULT_ITERS: u32 = 1000;

/// What each side tells the other.
struct Endpoint {
    qp_num: u32,
    psn: u32,
    lid: u16,
    gid: Gid,
}

impl Endpoint {
    const LEN: usize = 4 + 4 + 2 + 16;

    fn exchange(&self, stream: &mut TcpStream) -> io::Result<Self> {
        let mut out = [0; Self::LEN];
        out[0..4].copy_from_slice(&self.qp_num.to_be_bytes());
        out[4..8].copy_from_slice(&self.psn.to_be_bytes());
        out[8..10].copy_from_slice(&self.lid.to_be_bytes());
        out[10..].copy_from_slice(self.gid.as_bytes());
        stream.write_all(&out)?;

        Ok(Self {
            qp_num: u32::from_be_bytes(read_array(stream)?),
            psn: u32::from_be_bytes(read_array(stream)?),
            lid: u16::from_be_bytes(read_array(stream)?),
            gid: Gid::from_bytes(read_array(stream)?),
        })
    }
}

fn read_array<const N: usize>(stream: &mut TcpStream) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

fn main() -> Result<(), Box<dyn Error>> {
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
            let stream = if role == "server" {
                TcpListener::bind(addr)?.accept()?.0
            } else {
                TcpStream::connect(addr)?
            };
            run(&device, role == "server", stream, iters)
        }
        _ => {
            eprintln!("usage: uc_pingpong list | <device> (server|client) <addr> [iterations]");
            process::exit(2);
        }
    }
}

fn run(
    device: &librdma_rs::Device<'_>,
    server: bool,
    mut stream: TcpStream,
    iters: u32,
) -> Result<(), Box<dyn Error>> {
    let ctx = device.open()?;
    let port = ctx.query_port(PORT)?;
    let (gid_index, gid) = ctx
        .query_gids(PORT)?
        .into_iter()
        .find(|(_, gid)| gid.to_ipv4_mapped().is_some())
        .ok_or("no IPv4-mapped GID: assign an IPv4 address to the Thunderbolt interface")?;

    let pd = ctx.alloc_pd()?;
    let send_cq = ctx.create_cq(64)?;
    let recv_cq = ctx.create_cq(64)?;
    let mut qp = pd.create_qp(&send_cq, &recv_cq, &QpConfig::default())?;
    qp.init(&InitAttr::default())?;

    let mut send_buf = pd.alloc_buf(MSG_LEN)?;
    send_buf.fill(if server { b'S' } else { b'C' });
    qp.post_recv(pd.alloc_buf(MSG_LEN)?, 0)?;

    let local = Endpoint {
        qp_num: qp.qp_num(),
        psn: if server { 0x51 } else { 0xc1 },
        lid: port.lid,
        gid,
    };
    let remote = local.exchange(&mut stream)?;
    let mut rtr = RtrAttr::new(remote.qp_num, remote.psn);
    rtr.dlid = remote.lid;
    rtr.global = Some(GlobalRoute {
        dgid: remote.gid,
        sgid_index: u8::try_from(gid_index)?,
        hop_limit: 1,
        flow_label: 0,
        traffic_class: 0,
    });
    qp.ready_to_receive(&rtr)?;
    qp.ready_to_send(local.psn)?;
    println!(
        "local {gid} qp {} <-> remote {} qp {}",
        local.qp_num, remote.gid, remote.qp_num
    );

    // Both sides have a receive posted and are in RTS.
    stream.write_all(&[0])?;
    stream.read_exact(&mut [0])?;

    let start = Instant::now();
    for i in 0..iters {
        let tag = u64::from(i);
        if server {
            let recv = wait(&recv_cq)?;
            qp.post_recv(recv, tag)?;
            qp.post_send(send_buf, tag)?;
            send_buf = wait(&send_cq)?;
        } else {
            qp.post_send(send_buf, tag)?;
            send_buf = wait(&send_cq)?;
            let recv = wait(&recv_cq)?;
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

/// Busy-polls `cq` for one successful completion and returns its buffer.
fn wait(cq: &CompletionQueue) -> Result<RegisteredBuf, Box<dyn Error>> {
    loop {
        let mut polled = None;
        cq.poll(1, |completion| polled = Some(completion))?;
        if let Some(completion) = polled {
            if !completion.status().is_success() {
                return Err(format!("work completion failed: {completion:?}").into());
            }
            return completion
                .into_buffers()
                .into_one()
                .map_err(|_| "expected one buffer".into());
        }
    }
}
