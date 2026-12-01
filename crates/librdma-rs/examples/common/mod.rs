//! Two-host setup shared by the examples: a TCP side channel to exchange
//! queue pair details, and helpers to connect UC queue pairs over it.

use std::error::Error;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use librdma_rs::{
    Completion, CompletionQueue, Context, Device, Gid, GlobalRoute, InitAttr, ProtectionDomain,
    QpConfig, QueuePair, RtrAttr,
};

pub type BoxResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub const PORT: u8 = 1;

/// One side of a two-host run: the device, its addressing and the side
/// channel to the peer.
pub struct Session {
    pub ctx: Context,
    pub server: bool,
    lid: u16,
    gid_index: u8,
    gid: Gid,
    stream: TcpStream,
    next_psn: u32,
}

/// A connected UC queue pair, its completion queues and its own protection
/// domain (see [`Session::connect`]).
pub struct Link {
    pub pd: ProtectionDomain,
    pub qp: QueuePair,
    pub send_cq: CompletionQueue,
    pub recv_cq: CompletionQueue,
}

impl Session {
    /// Opens `device` and connects the side channel: as the server, listens
    /// on `addr`; as the client, connects to it.
    pub fn open(device: &Device<'_>, server: bool, addr: &str) -> BoxResult<Self> {
        let ctx = device.open()?;
        let lid = ctx.query_port(PORT)?.lid;
        let (gid_index, gid) = ctx
            .query_gids(PORT)?
            .into_iter()
            .find(|(_, gid)| gid.to_ipv4_mapped().is_some())
            .ok_or("no IPv4-mapped GID: assign an IPv4 address to the Thunderbolt interface")?;
        let stream = if server {
            TcpListener::bind(addr)?.accept()?.0
        } else {
            TcpStream::connect(addr)?
        };
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(Self {
            ctx,
            server,
            lid,
            gid_index: u8::try_from(gid_index)?,
            gid,
            stream,
            next_psn: if server { 0x5000 } else { 0xc000 },
        })
    }

    /// Exchanges one flag with the peer; returns both sides' flags.
    pub fn agree(&mut self, ok: bool) -> BoxResult<(bool, bool)> {
        self.stream.write_all(&[u8::from(ok)])?;
        let mut peer = [0];
        self.stream.read_exact(&mut peer)?;
        Ok((ok, peer[0] != 0))
    }

    /// Waits until the peer reaches the same point.
    pub fn barrier(&mut self) -> BoxResult<()> {
        self.agree(true).map(drop)
    }

    /// Creates a UC queue pair with `config`, exchanges its details with the
    /// peer and brings it to RTS. Returns `None` (on both sides) if either
    /// side could not create it.
    ///
    /// Each link gets a fresh protection domain: Apple's provider fails
    /// `ibv_modify_qp` to INIT with `EFAULT` on a PD that has had two or
    /// more memory regions deregistered.
    pub fn connect(&mut self, config: &QpConfig, cq_entries: u32) -> BoxResult<Option<Link>> {
        let created = (|| -> BoxResult<Link> {
            let pd = self.ctx.alloc_pd()?;
            let send_cq = self.ctx.create_cq(cq_entries)?;
            let recv_cq = self.ctx.create_cq(cq_entries)?;
            let qp = pd.create_qp(&send_cq, &recv_cq, config)?;
            Ok(Link {
                pd,
                qp,
                send_cq,
                recv_cq,
            })
        })();
        if let Err(error) = &created {
            println!("  queue pair creation failed: {error}");
        }
        let (local_ok, peer_ok) = self.agree(created.is_ok())?;
        if !(local_ok && peer_ok) {
            return Ok(None);
        }
        let mut link = created?;
        link.qp.init(&InitAttr::default())?;

        let psn = self.next_psn;
        self.next_psn += 0x100;
        let mut local = [0_u8; 26];
        local[0..4].copy_from_slice(&link.qp.qp_num().to_be_bytes());
        local[4..8].copy_from_slice(&psn.to_be_bytes());
        local[8..10].copy_from_slice(&self.lid.to_be_bytes());
        local[10..].copy_from_slice(self.gid.as_bytes());
        self.stream.write_all(&local)?;
        let mut remote = [0_u8; 26];
        self.stream.read_exact(&mut remote)?;

        let mut rtr = RtrAttr::new(
            u32::from_be_bytes(remote[0..4].try_into()?),
            u32::from_be_bytes(remote[4..8].try_into()?),
        );
        rtr.dlid = u16::from_be_bytes(remote[8..10].try_into()?);
        rtr.global = Some(GlobalRoute {
            dgid: Gid::from_bytes(remote[10..].try_into()?),
            sgid_index: self.gid_index,
            hop_limit: 1,
            flow_label: 0,
            traffic_class: 0,
        });
        link.qp.ready_to_receive(&rtr)?;
        link.qp.ready_to_send(psn)?;
        Ok(Some(link))
    }
}

/// Busy-polls `cq` for one completion, failing after `timeout`.
pub fn wait(cq: &CompletionQueue, timeout: Duration) -> BoxResult<Completion> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut polled = None;
        cq.poll(1, |completion| polled = Some(completion))?;
        if let Some(completion) = polled {
            return Ok(completion);
        }
        if Instant::now() > deadline {
            return Err("timed out waiting for a completion".into());
        }
    }
}

/// As [`wait`], but fails unless the completion succeeded.
pub fn wait_ok(cq: &CompletionQueue, timeout: Duration) -> BoxResult<Completion> {
    let completion = wait(cq, timeout)?;
    if !completion.status().is_success() {
        return Err(format!("work completion failed: {completion:?}").into());
    }
    Ok(completion)
}

/// The byte at `index` of the pattern for `seed`.
fn pattern(seed: u64, index: usize) -> u8 {
    let mixed = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seed.wrapping_mul(31);
    mixed.to_le_bytes()[7]
}

/// Fills `bytes` with the pattern for `seed`.
pub fn fill(bytes: &mut [u8], seed: u64) {
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = pattern(seed, index);
    }
}

/// Whether `bytes` hold the pattern for `seed`.
pub fn holds(bytes: &[u8], seed: u64) -> bool {
    bytes
        .iter()
        .enumerate()
        .all(|(index, &byte)| byte == pattern(seed, index))
}
