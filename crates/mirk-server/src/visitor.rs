//! Who opens the page on this computer.
//!
//! The page that Mirk serves has the token in it, and with the token anybody can work with the files
//! of its user. On a computer with one person that is them. A server also runs websites and services,
//! each as a user of its own, and they can ask `127.0.0.1` too. Linux says whose connection it is, so
//! they get the page without the token. Through ssh it is the user who signed in.

use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;

/// Whether the one at the other end may have the token.
pub(crate) async fn may_have_token(peer: SocketAddr, headers: &HeaderMap) -> bool {
    let is_service = std::env::var_os("MIRK_SERVICE").is_some();
    let dest = headers.get("sec-fetch-dest");
    let is_page = dest.is_some_and(|dest| dest == "script");
    decide(is_one_of_ours(peer).await, is_service, is_page)
}

/// As a service, Mirk runs next to programs that it knows nothing about. There it has to be sure,
/// and a browser has to ask: some programs fetch any address that a stranger gives them.
fn decide(is_ours: Option<bool>, is_service: bool, is_page: bool) -> bool {
    match is_ours {
        Some(is_ours) => is_ours && (is_page || !is_service),
        None => !is_service,
    }
}

/// `None` when nobody can say, as on other systems than Linux.
async fn is_one_of_ours(peer: SocketAddr) -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let about_me = tokio::fs::read_to_string("/proc/self/status").await.ok()?;
    let me = own_user(&about_me)?;
    let ours = ours(me, |name| std::env::var(name).ok());
    // A list that changes while it is read can lack a line.
    for _ in 0..3 {
        let mut owners = Vec::new();
        for list in ["/proc/net/tcp", "/proc/net/tcp6"] {
            if let Ok(list) = tokio::fs::read_to_string(list).await {
                owners.extend(owners_of(&list, peer));
            }
        }
        if !owners.is_empty() {
            return Some(owners.iter().all(|owner| ours.contains(owner)));
        }
    }
    None
}

/// The user that Mirk runs as, in `/proc/self/status`.
fn own_user(status: &str) -> Option<u32> {
    let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Root can read the file with the token anyway, and whoever started Mirk with sudo is root too.
fn ours(me: u32, set_to: impl Fn(&str) -> Option<String>) -> Vec<u32> {
    let mut ours = vec![me, 0];
    if me == 0 {
        let others = ["SUDO_UID", "MIRK_PAGE_FOR"].map(set_to);
        ours.extend(
            others
                .into_iter()
                .flatten()
                .filter_map(|id| id.parse::<u32>().ok()),
        );
    }
    ours
}

/// The users whose connections start at this address, in one of the lists of Linux.
fn owners_of(list: &str, peer: SocketAddr) -> Vec<u32> {
    let port = format!("{:04X}", peer.port());
    let hosts = match peer.ip() {
        // A program can also come from here with the long form of the same address.
        IpAddr::V4(ip) => [in_hex(&ip.octets()), in_hex(&ip.to_ipv6_mapped().octets())],
        IpAddr::V6(ip) => [in_hex(&ip.octets()), String::new()],
    };
    let owner_in = |line: &str| {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let (host, from) = parts.get(1)?.split_once(':')?;
        let (_, to) = parts.get(2)?.split_once(':')?;
        // Whoever only waits for others there is not connected to anybody.
        let is_it = from == port && to != "0000" && hosts.iter().any(|one| one == host);
        is_it.then(|| parts.get(7)?.parse().ok())?
    };
    list.lines().skip(1).filter_map(owner_in).collect()
}

/// As Linux writes an address: in groups of four bytes, each one a number of this computer.
fn in_hex(bytes: &[u8]) -> String {
    let groups = bytes.chunks_exact(4).map(|group| {
        let group = [group[0], group[1], group[2], group[3]];
        format!("{:08X}", u32::from_ne_bytes(group))
    });
    groups.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_endian = "little")]
    #[test]
    fn the_owner_of_a_connection_is_found_in_both_lists() {
        let list = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1CFC 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 121 1 0 100 0 0 10 0
   1: 0100007F:1CFC 0100007F:9C40 01 00000000:00000000 00:00000000 00000000     0        0 122 1 0 20 4 30 10 -1
   2: 0100007F:9C40 0100007F:1CFC 01 00000000:00000000 00:00000000 00000000  1000        0 123 1 0 20 4 30 10 -1
   3: 0100007F:9C41 00000000:0000 0A 00000000:00000000 00:00000000 00000000    33        0 124 1 0 20 4 30 10 -1
";
        let peer = |text: &str| text.parse().unwrap();
        assert_eq!(owners_of(list, peer("127.0.0.1:40000")), [1000]);
        assert!(owners_of(list, peer("127.0.0.1:40001")).is_empty());
        assert!(owners_of(list, peer("127.0.0.2:40000")).is_empty());
        assert!(owners_of("", peer("127.0.0.1:40000")).is_empty());
        let long = "  sl  local_address
   0: 0000000000000000FFFF00000100007F:9C40 0000000000000000FFFF00000100007F:1CFC 01 00000000:00000000 00:00000000 00000000    33        0 1 1 0 20 4 30 10 -1
   1: 00000000000000000000000001000000:9C42 00000000000000000000000001000000:1CFC 01 00000000:00000000 00:00000000 00000000    34        0 1 1 0 20 4 30 10 -1
";
        assert_eq!(owners_of(long, peer("127.0.0.1:40000")), [33]);
        assert_eq!(owners_of(long, peer("[::1]:40002")), [34]);
    }

    #[test]
    fn a_service_gives_the_token_only_to_a_browser_of_its_user() {
        for (is_ours, is_service, is_page, may) in [
            (Some(true), true, true, true),
            (Some(true), true, false, false),
            (Some(false), true, true, false),
            (None, true, true, false),
            (Some(true), false, false, true),
            (Some(false), false, true, false),
            (None, false, false, true),
        ] {
            assert_eq!(
                decide(is_ours, is_service, is_page),
                may,
                "{is_ours:?} {is_service} {is_page}"
            );
        }
    }

    #[test]
    fn whoever_is_root_through_sudo_is_known() {
        let set = |name: &str| (name == "SUDO_UID").then(|| "1000".to_string());
        assert_eq!(ours(0, set), [0, 0, 1000]);
        assert_eq!(ours(1001, set), [1001, 0], "`sudo -u` is no way to root");
        assert_eq!(ours(0, |_| Some("x".into())), [0, 0]);
        let status = "Name:\tmirk\nUid:\t1000\t1001\t1000\t1000\nGid:\t5\t5\t5\t5\n";
        assert_eq!(own_user(status), Some(1001));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn this_program_knows_its_own_connection() {
        for at in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(here) = tokio::net::TcpListener::bind(at).await else {
                continue;
            };
            let there = tokio::net::TcpStream::connect(here.local_addr().unwrap());
            let (there, here) = tokio::join!(there, here.accept());
            let peer = there.as_ref().unwrap().local_addr().unwrap();
            assert_eq!(here.unwrap().1, peer);
            assert_eq!(is_one_of_ours(peer).await, Some(true), "{at}");
        }
        assert_eq!(is_one_of_ours("127.0.0.9:9".parse().unwrap()).await, None);
    }
}
