//! Takes connections from the internet.
//!
//! Anybody can connect, so strangers get little: little time, little memory, and no more places than
//! there are. When those are full, the oldest stranger makes room. Nobody who knows the password is
//! kept out by others who only wait.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};
use tokio_rustls::LazyConfigAcceptor;
use tracing::{debug, warn};

use super::sign_in::network;
use super::{gate, Web};

/// What a connection asks for that wants to see the proof for a certificate, see RFC 8737.
pub(super) const PROOF: &[u8] = b"acme-tls/1";

const MAX_STRANGERS: usize = 200;
const MAX_STRANGERS_FROM_ONE: usize = 20;
/// A browser opens six at most. Whoever has more of them makes room first.
const USUAL_FROM_ONE: usize = 8;
/// Enough to load the page on a bad line: what it asks for first does not say yet who asks.
const STRANGER_STAYS: Duration = Duration::from_secs(180);
const FIRST_WORDS: Duration = Duration::from_secs(3);
const HANDSHAKE: Duration = Duration::from_secs(10);
const HEADERS: Duration = Duration::from_secs(60);
const MAX_HEADER_BYTES: usize = 32 * 1024;
const LAST_ANSWERS: Duration = Duration::from_secs(5);
const AFTER_A_FAILURE: Duration = Duration::from_secs(1);

const MAX_REDIRECTS: usize = 64;
const MAX_REDIRECTS_FROM_ONE: usize = 8;
const REDIRECT_TIMEOUT: Duration = Duration::from_secs(5);

struct Stranger {
    id: u64,
    from: IpAddr,
    leave: oneshot::Sender<()>,
}

/// The connections over which nobody has signed in.
pub(super) struct Strangers {
    all: Mutex<Vec<Stranger>>,
    last: AtomicU64,
    max: usize,
    max_from_one: usize,
}

impl Default for Strangers {
    fn default() -> Self {
        Self::at_most(MAX_STRANGERS, MAX_STRANGERS_FROM_ONE)
    }
}

/// Some get a large network of the sixth version, with thousands of the small ones. Addresses of the
/// fourth are rented in rows.
fn large_network(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            IpAddr::V4(Ipv4Addr::new(a, b, c, 0))
        }
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, 0, 0, 0, 0, 0))
        }
    }
}

/// One connection.
pub(super) struct Guest {
    strangers: Arc<Strangers>,
    id: u64,
}

impl Strangers {
    fn at_most(max: usize, max_from_one: usize) -> Self {
        Self {
            all: Mutex::default(),
            last: AtomicU64::default(),
            max,
            max_from_one,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Stranger>> {
        self.all.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Who makes room when all places are taken. They stand in the order in which they came.
    fn goes_first(all: &[Stranger]) -> usize {
        let mut counts: HashMap<IpAddr, usize> = HashMap::new();
        for one in all {
            *counts.entry(large_network(one.from)).or_default() += 1;
        }
        let most = counts.values().copied().max().unwrap_or_default();
        if most <= USUAL_FROM_ONE {
            return 0;
        }
        let is_it = |one: &Stranger| counts[&large_network(one.from)] == most;
        all.iter().position(is_it).unwrap_or_default()
    }

    fn enter(self: &Arc<Self>, from: IpAddr) -> (Guest, oneshot::Receiver<()>) {
        let id = self.last.fetch_add(1, Ordering::Relaxed);
        let from = network(from);
        let (leave, told) = oneshot::channel();
        let mut all = self.lock();
        let is_near = |one: &&Stranger| one.from == from;
        let goes = if all.iter().filter(is_near).count() >= self.max_from_one {
            all.iter().position(|one| one.from == from)
        } else {
            (all.len() >= self.max).then(|| Self::goes_first(&all))
        };
        if let Some(goes) = goes {
            let _ = all.remove(goes).leave.send(());
        }
        all.push(Stranger { id, from, leave });
        drop(all);
        let guest = Guest {
            strangers: Arc::clone(self),
            id,
        };
        (guest, told)
    }
}

impl Guest {
    /// Somebody who is signed in uses this connection. It takes no place any more.
    pub(super) fn is_known(&self) {
        self.strangers.lock().retain(|one| one.id != self.id);
    }

    fn is_stranger(&self) -> bool {
        self.strangers.lock().iter().any(|one| one.id == self.id)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.is_known();
    }
}

/// Runs until the door closes.
pub(super) async fn listen(
    web: Arc<Web>,
    app: Router,
    tcp: TcpListener,
    mut closing: watch::Receiver<bool>,
) {
    loop {
        let came = tokio::select! {
            _ = closing.wait_for(|closed| *closed) => return,
            came = tcp.accept() => came,
        };
        match came {
            Ok((tcp, peer)) => {
                let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
                let work = serve(Arc::clone(&web), app.clone(), tcp, peer, closing.clone());
                tokio::spawn(work);
            }
            // Mostly there are too many open files. At once it would fail again.
            Err(err) => {
                warn!("web: no connection can be taken: {err}");
                sleep(AFTER_A_FAILURE).await;
            }
        }
    }
}

async fn serve(
    web: Arc<Web>,
    app: Router,
    tcp: TcpStream,
    peer: SocketAddr,
    closing: watch::Receiver<bool>,
) {
    let (guest, told) = web.strangers().enter(peer.ip());
    let guest = Arc::new(guest);
    let leaves = async {
        let too_long = async {
            sleep(STRANGER_STAYS).await;
            if !guest.is_stranger() {
                std::future::pending::<()>().await;
            }
        };
        let has_to_go = async {
            if told.await.is_err() {
                // It is no stranger any more.
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = too_long => {},
            () = has_to_go => {},
        }
    };
    tokio::select! {
        () = leaves => {},
        done = talk(web, app, tcp, peer, Arc::clone(&guest), closing) => {
            if let Err(why) = done {
                debug!("web: a connection from {} ended: {why:#}", peer.ip());
            }
        }
    }
}

async fn talk(
    web: Arc<Web>,
    app: Router,
    tcp: TcpStream,
    peer: SocketAddr,
    guest: Arc<Guest>,
    mut closing: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    tcp.set_nodelay(true)?;
    let hello = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
    let hello = timeout(FIRST_WORDS, hello).await??;
    let wants = hello.client_hello().alpn();
    let wants_proof = wants.is_some_and(|mut all| all.any(|one| one == PROOF));
    let config = if wants_proof {
        web.proof()
    } else {
        web.certificate()
    };
    // Without a good certificate there is no answer. A browser would only show a warning that
    // teaches people to click it away.
    let Some(config) = config else {
        return Ok(());
    };
    let mut tls = timeout(HANDSHAKE, hello.into_stream(config)).await??;
    if wants_proof {
        // The certificate was the answer.
        return Ok(timeout(HANDSHAKE, tls.shutdown()).await??);
    }
    let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
        let (web, app, guest) = (Arc::clone(&web), app.clone(), Arc::clone(&guest));
        async move {
            let request = request.map(Body::new);
            Ok::<_, Infallible>(gate::answer(&web, &app, &guest, peer, request).await)
        }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS)
        .max_buf_size(MAX_HEADER_BYTES)
        .serve_connection(TokioIo::new(tls), service)
        .with_upgrades();
    tokio::pin!(connection);
    tokio::select! {
        done = connection.as_mut() => return Ok(done?),
        _ = closing.wait_for(|closed| *closed) => {}
    }
    connection.as_mut().graceful_shutdown();
    Ok(timeout(LAST_ANSWERS, connection).await??)
}

/// Sends whoever comes without encryption to the right address, and answers nothing else, except for
/// the proof that Let's Encrypt asks for.
pub(super) async fn redirect(web: Arc<Web>, tcp: TcpListener, mut closing: watch::Receiver<bool>) {
    // Nobody can keep Let's Encrypt out by waiting here.
    let strangers = Strangers::at_most(MAX_REDIRECTS, MAX_REDIRECTS_FROM_ONE);
    let strangers = Arc::new(strangers);
    loop {
        let came = tokio::select! {
            _ = closing.wait_for(|closed| *closed) => return,
            came = tcp.accept() => came,
        };
        let Ok((mut tcp, peer)) = came else {
            sleep(AFTER_A_FAILURE).await;
            continue;
        };
        let (guest, told) = strangers.enter(peer.ip());
        let web = Arc::clone(&web);
        tokio::spawn(async move {
            let _guest = guest;
            let work = async {
                let mut asked = [0; 2048];
                let length = tcp.read(&mut asked).await.unwrap_or_default();
                let asked = String::from_utf8_lossy(&asked[..length]);
                let path = asked
                    .strip_prefix("GET ")
                    .and_then(|rest| rest.split(' ').next());
                let (first, text) = match path.and_then(|path| web.word_for(path)) {
                    Some(word) => ("200 OK\r\nContent-Type: text/plain".to_string(), word),
                    None => {
                        let to = web.origin();
                        let first = format!("301 Moved Permanently\r\nLocation: {to}/");
                        (first, String::new())
                    }
                };
                let answer = format!(
                    "HTTP/1.1 {first}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
                    Connection: close\r\n\r\n{text}",
                    text.len()
                );
                tcp.write_all(answer.as_bytes()).await?;
                tcp.shutdown().await
            };
            tokio::select! {
                _ = timeout(REDIRECT_TIMEOUT, work) => {}
                _ = told => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(number: u32) -> IpAddr {
        IpAddr::V4(number.into())
    }

    #[test]
    fn the_oldest_stranger_makes_room_and_whoever_is_known_stays() {
        let all = Arc::new(Strangers::default());
        let (known, mut known_told) = all.enter(ip(1));
        known.is_known();
        assert!(!known.is_stranger());
        let mut others: Vec<_> = (0..MAX_STRANGERS as u32)
            .map(|at| all.enter(ip(100 + at)))
            .collect();
        assert!(others[0].1.try_recv().is_err());
        let _one_more = all.enter(ip(2));
        assert_eq!(others[0].1.try_recv(), Ok(()));
        assert!(others[1].1.try_recv().is_err());
        assert_ne!(known_told.try_recv(), Ok(()));
        assert_eq!(all.lock().len(), MAX_STRANGERS);
        drop(others);
        assert_eq!(all.lock().len(), 1);
    }

    #[test]
    fn a_flood_pushes_out_itself_and_not_the_others() {
        let all = Arc::new(Strangers::default());
        // A browser on a phone, with what it opens at once.
        let mut owner: Vec<_> = (0..6).map(|_| all.enter(ip(7))).collect();
        // One with a large network: every connection comes from another small one.
        let from = |at: usize| format!("2001:db8:1:{at:x}::1").parse().unwrap();
        let _flood: Vec<_> = (0..1000).map(|at| all.enter(from(at))).collect();
        assert!(owner.iter_mut().all(|one| one.1.try_recv().is_err()));
        assert_eq!(all.lock().len(), MAX_STRANGERS);

        // The same with rented addresses of the fourth version, and with a program on this computer.
        for from in [0x0505_0500_u32, 0x7f00_0000] {
            let all = Arc::new(Strangers::default());
            let mut owner: Vec<_> = (0..6).map(|_| all.enter(ip(7))).collect();
            let _flood: Vec<_> = (0..1000)
                .map(|at| {
                    all.enter(ip(
                        from + at % 250 * if from == 0x7f00_0000 { 999 } else { 1 }
                    ))
                })
                .collect();
            assert!(owner.iter_mut().all(|one| one.1.try_recv().is_err()));
        }

        // Many who each have one: nobody of them is more suspicious than the others.
        let all = Arc::new(Strangers::default());
        let mut first = all.enter(ip(1));
        let mut owner: Vec<_> = (0..6).map(|_| all.enter(ip(7))).collect();
        let _others: Vec<_> = (100..100 + MAX_STRANGERS as u32 - 6)
            .map(|at| all.enter(ip(at << 8)))
            .collect();
        assert_eq!(first.1.try_recv(), Ok(()));
        assert!(owner.iter_mut().all(|one| one.1.try_recv().is_err()));
    }

    #[test]
    fn one_network_cannot_take_all_places() {
        let all = Arc::new(Strangers::default());
        let (_other, mut other_told) = all.enter(ip(1));
        let of = |at: usize| format!("2001:db8::{at:x}").parse().unwrap();
        let mut near: Vec<_> = (0..MAX_STRANGERS_FROM_ONE + 2)
            .map(|at| all.enter(of(at)))
            .collect();
        let gone = near.iter_mut().filter_map(|one| one.1.try_recv().ok());
        assert_eq!(gone.count(), 2);
        assert!(other_told.try_recv().is_err());
        assert_eq!(all.lock().len(), MAX_STRANGERS_FROM_ONE + 1);
    }
}
