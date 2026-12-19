//! Only the selected AP and current car session can supply address hints.
//! A broadcast never authorizes a connection.
use super::{AppResult, CarManager, Duration, Instant, Ipv4Addr, Selection};
use std::time::SystemTime;
#[cfg(target_os = "linux")]
use tokio::net::UdpSocket;

const BEACON: &[u8] = b"CarlifeHost";
const LIFETIME: Duration = Duration::from_secs(15);
// Leave space for status and the last failure in the 1 KiB Web section.
const MAX_CANDIDATES: usize = 8;

pub(super) fn on_ap(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [192, 168, 50, 1 | 3..=254])
}

#[derive(serde::Serialize)]
pub(super) struct Candidate {
    ip: Ipv4Addr,
    id: String,
    #[serde(skip)]
    expires: Instant,
}

impl Selection {
    fn announce(&mut self, ip: Ipv4Addr, now: Instant) {
        self.candidates.retain(|peer| peer.expires > now);
        let expires = now + LIFETIME;
        if let Some(peer) = self.candidates.iter_mut().find(|p| p.ip == ip) {
            peer.expires = expires;
        } else if self.candidates.len() < MAX_CANDIDATES {
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("system clock after epoch");
            let id = format!("{ip}-{}", stamp.as_nanos());
            self.candidates.push(Candidate { ip, id, expires });
            self.candidates.sort_unstable_by_key(|peer| peer.ip);
        }
    }

    pub(super) fn active_candidates(&self, now: Instant) -> impl Iterator<Item = &Candidate> {
        self.candidates
            .iter()
            .filter(move |peer| peer.expires > now)
    }

    pub(super) fn confirm(&self, id: &str, now: Instant) -> AppResult<Ipv4Addr> {
        self.active_candidates(now)
            .find_map(|peer| (peer.id == id).then_some(peer.ip))
            .ok_or_else(|| "手机已过期，请重新查找".into())
    }
}

impl CarManager {
    pub(super) fn beacon(&self, ip: Ipv4Addr, packet: &[u8], now: Instant) {
        if packet != BEACON || !on_ap(ip) {
            return;
        }
        let mut source = self.video_source();
        if self.ready()
            && let Some(s) = &mut source.selection
        {
            s.announce(ip, now);
        }
    }

    #[cfg(target_os = "linux")]
    async fn listen(&self) -> std::io::Result<()> {
        let socket = bind(&self.config().iface)?;
        // One extra byte prevents truncated packets from matching a valid prefix.
        let mut packet = [0; BEACON.len() + 1];
        loop {
            let (len, from) = socket.recv_from(&mut packet).await?;
            if let std::net::SocketAddr::V4(peer) = from {
                self.beacon(*peer.ip(), &packet[..len], Instant::now());
            }
        }
    }

    pub(crate) async fn discover(&self) {
        #[cfg(target_os = "linux")]
        loop {
            if let Err(error) = self.listen().await {
                log::warn!("CarLife UDP 7999 on {} failed, retry in 5s: {error:#?}", self.config().iface);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        #[cfg(not(target_os = "linux"))]
        std::future::pending::<()>().await;
    }
}

#[cfg(target_os = "linux")]
fn bind(iface: &str) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    // Filter by interface before the port can queue its first broadcast.
    socket.bind_device(Some(iface.as_bytes()))?;
    socket.bind(&std::net::SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 7999).into())?;
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket.into())
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/discovery.rs"]
mod tests;
