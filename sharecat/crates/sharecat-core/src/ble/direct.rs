//! Bonded LE peers can have a working ATT bearer while Device1 only
//! exposes classic profiles. Use the kernel's encrypted fixed channel.
use super::DeviceInfo;
use anyhow::{Result, bail, ensure};
use bluer::{
    Address, AddressType,
    l2cap::{Security, SecurityLevel, SeqPacket, Socket, SocketAddr},
};
use std::time::Duration;

pub(super) struct Direct {
    socket: SeqPacket,
    status: u16,
    p2p: u16,
    mtu: usize,
}

fn word(v: &[u8]) -> u16 {
    u16::from_le_bytes([v[0], v[1]])
}

fn handles(data: &[u8], start: u16, end: u16) -> Result<(u16, u16)> {
    ensure!(
        data.len() >= 15 && data[0] == 7 && (data.len() - 1) % 7 == 0,
        "invalid MTA declarations"
    );
    let (mut status, mut p2p) = (None, None);
    for c in data[1..].chunks_exact(7) {
        let h = word(&c[3..]);
        ensure!(
            h > start && h <= end && h > word(c),
            "invalid characteristic handle"
        );
        match word(&c[5..]) {
            0x9954 if c[2] & 2 != 0 => status = Some(h),
            0x9953 if c[2] & 8 != 0 => p2p = Some(h),
            _ => {}
        }
    }
    match (status, p2p) {
        (Some(s), Some(p)) if s != p => Ok((s, p)),
        _ => bail!("missing MTA characteristics"),
    }
}

// ATT is bidirectional. HyperOS can discover services on the PC while
// servicing our request. This client socket exposes an empty attribute table.
fn peer_reply(packet: &[u8]) -> Option<Vec<u8>> {
    match *packet.first()? {
        0x02 if packet.len() == 3 => Some(vec![0x03, 5, 2]), // 517-byte receive MTU
        op @ (0x04 | 0x06 | 0x08 | 0x10) if packet.len() >= 5 => {
            Some(vec![1, op, packet[1], packet[2], 0x0a])
        } // attribute not found
        op @ (0x0a | 0x0c | 0x0e | 0x12 | 0x16 | 0x20) if packet.len() >= 3 => {
            Some(vec![1, op, packet[1], packet[2], 0x01])
        } // invalid handle
        0x1d => Some(vec![0x1e]),                            // indication confirmation
        _ => None,
    }
}

impl Direct {
    pub async fn open(addr: Address, kind: AddressType) -> Result<(Self, DeviceInfo)> {
        let socket = Socket::new_seq_packet()?;
        let mut local = SocketAddr::any_le();
        local.cid = 4;
        socket.bind(local)?;
        socket.set_security(Security {
            level: SecurityLevel::Medium,
            key_size: 0,
        })?;
        let mut remote = SocketAddr::new(addr, kind, 0);
        remote.cid = 4;
        let socket = socket.connect(remote).await?;
        // Tokio can report pre-connect writability before the LE link is up.
        // Keep this socket alive until the kernel actually has a peer.
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match socket.peer_addr() {
                    Ok(_) => return Ok::<(), std::io::Error>(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotConnected => {
                        tokio::time::sleep(Duration::from_millis(50)).await
                    }
                    Err(e) => return Err(e),
                }
            }
        })
        .await??;
        let mut link = Self {
            socket,
            status: 0,
            p2p: 0,
            mtu: 23,
        };
        let mtu = link.request(&[2, 5, 2]).await?;
        ensure!(mtu.len() == 2 && word(&mtu) >= 23, "invalid MTU");
        link.mtu = usize::from(word(&mtu)).min(517);
        let range = link
            .request(&[6, 1, 0, 255, 255, 0, 0x28, 0x55, 0x99])
            .await?;
        ensure!(range.len() >= 4, "missing service 9955");
        let chars = link
            .request(&[8, range[0], range[1], range[2], range[3], 3, 0x28])
            .await?;
        (link.status, link.p2p) = handles(&chars, word(&range), word(&range[2..]))?;
        let info = link.read().await?;
        Ok((link, info))
    }

    async fn request(&self, req: &[u8]) -> Result<Vec<u8>> {
        tokio::time::timeout(Duration::from_secs(6), async {
            ensure!(self.socket.send(req).await? == req.len(), "short ATT send");
            let mut buf = [0; 517];
            loop {
                let n = self.socket.recv(&mut buf).await?;
                ensure!(n > 0, "ATT disconnected");
                if let Some(reply) = peer_reply(&buf[..n]) {
                    log::debug!("answered concurrent ATT request {:02x}", buf[0]);
                    self.socket.send(&reply).await?;
                    continue;
                }
                match buf[0] {
                    0x1b | 0x23 | 0x52 | 0xd2 => continue,
                    1 if n == 5 && buf[1] == req[0] => {
                        bail!("ATT request {:02x} failed: {:02x}", req[0], buf[4])
                    }
                    op if op == req[0] + 1 => return Ok(buf[1..n].to_vec()),
                    op => bail!("unexpected ATT opcode {op:02x}"),
                }
            }
        })
        .await?
    }

    pub async fn read(&self) -> Result<DeviceInfo> {
        let [a, b] = self.status.to_le_bytes();
        let mut data = self.request(&[10, a, b]).await?;
        while data.len() < 512
            && !data.is_empty()
            && data.len() % (self.mtu - 1) == 0
            && serde_json::from_slice::<DeviceInfo>(&data).is_err()
        {
            let [lo, hi] = (data.len() as u16).to_le_bytes();
            let more = self.request(&[12, a, b, lo, hi]).await?;
            if more.is_empty() {
                break;
            }
            data.extend(more);
        }
        Ok(serde_json::from_slice(&data)?)
    }

    pub async fn write(&self, data: &[u8]) -> Result<()> {
        ensure!(data.len() <= 512, "MTA payload exceeds ATT attribute limit");
        let [a, b] = self.p2p.to_le_bytes();
        if data.len() + 3 <= self.mtu {
            let mut req = vec![0x12, a, b];
            req.extend(data);
            self.request(&req).await?;
        } else {
            for (i, chunk) in data.chunks(self.mtu - 5).enumerate() {
                let [lo, hi] = ((i * (self.mtu - 5)) as u16).to_le_bytes();
                let mut req = vec![0x16, a, b, lo, hi];
                req.extend(chunk);
                if self.request(&req).await? != req[1..] {
                    let _ = self.request(&[0x18, 0]).await;
                    bail!("ATT prepare echo mismatch");
                }
            }
            self.request(&[0x18, 1]).await?;
        }
        Ok(())
    }
}

#[test]
fn validates_mta_handles() {
    let d = [
        7, 0xb7, 0, 10, 0xb8, 0, 0x54, 0x99, 0xb9, 0, 10, 0xba, 0, 0x53, 0x99,
    ];
    assert_eq!(handles(&d, 0xb6, 0xffff).unwrap(), (0xb8, 0xba));
    assert!(handles(&d, 0xb6, 0xb9).is_err());
    assert!(handles(&d[..14], 0xb6, 0xffff).is_err());
}

#[test]
fn peer_discovery_is_not_a_response() {
    assert_eq!(
        peer_reply(&[6, 1, 0, 255, 255, 0, 40, 1, 24]),
        Some(vec![1, 6, 1, 0, 10])
    );
    assert_eq!(peer_reply(&[2, 0, 2]), Some(vec![3, 5, 2]));
    assert_eq!(peer_reply(&[0x1d, 1, 0]), Some(vec![0x1e]));
    for packet in [&[7, 0, 1][..], &[6], &[1, 6, 1, 0, 10], &[]] {
        assert!(peer_reply(packet).is_none());
    }
}
