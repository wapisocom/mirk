//! One Mirk window per user: a second start brings the first window forward and ends.
//!
//! The first instance holds a lock on `studio.lock` for as long as it runs; Windows releases it even
//! after a crash. `studio.port` says how to reach it.

use crate::{local_request, running_mirk, stop_other_mirk, APP_VERSION};
use std::fs::{File, OpenOptions, TryLockError};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const WINDOW_TITLE: &str = "Mirk Studio";
/// Finds the window of the first Mirk; its title changes while it is open.
pub const WINDOW_CLASS: &str = "MirkStudioWindow";

/// As long as a first start may take on a busy computer.
const PATIENCE: Duration = Duration::from_secs(90);
/// How long an older Mirk gets to quit by itself.
const QUIT_PATIENCE: Duration = Duration::from_secs(12);
/// Written instead of a port when the window uses the service of another program (`mirkd`), which
/// cannot reach the window.
const NO_PORT: &str = "none";

/// Held by the first instance until it ends.
pub struct Instance {
    _lock: File,
    port_file: PathBuf,
}

impl Instance {
    /// Tells later starts where to ask for the window.
    pub fn announce(&self, port: Option<u16>) {
        let text = port.map_or_else(|| NO_PORT.to_string(), |port| port.to_string());
        let _ = std::fs::write(&self.port_file, text);
    }

    /// Called when quitting begins: from now on nobody can be sent to this window.
    pub fn withdraw(&self) {
        let _ = std::fs::remove_file(&self.port_file);
    }
}

pub enum Start {
    /// This is the only Mirk. `None` when the lock could not be used; Mirk then starts anyway.
    First(Option<Instance>),
    /// The first window came forward; nothing is left to do.
    HandedOver,
    /// The first one neither answers nor ends.
    Stuck,
}

#[derive(Debug, PartialEq, Eq)]
enum Contact {
    NotYet,
    Port(u16),
    WindowOnly,
}

fn read_contact(port_file: &Path) -> Contact {
    match std::fs::read_to_string(port_file) {
        Ok(text) if text.trim() == NO_PORT => Contact::WindowOnly,
        Ok(text) => text.trim().parse().map_or(Contact::NotYet, Contact::Port),
        Err(_) => Contact::NotYet,
    }
}

/// Takes the lock if it is free.
fn try_claim(data_dir: &Path) -> std::io::Result<Option<Instance>> {
    std::fs::create_dir_all(data_dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("studio.lock"))?;
    match lock.try_lock() {
        Ok(()) => {
            let instance = Instance {
                _lock: lock,
                port_file: data_dir.join("studio.port"),
            };
            // May be left over from a crash.
            instance.withdraw();
            Ok(Some(instance))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Becomes the first instance or hands over to it. `token` is asked for only when it is needed.
pub fn start(data_dir: &Path, token: impl Fn() -> Option<String>) -> Start {
    let begin = Instant::now();
    let mut asked_to_quit: Option<Instant> = None;
    let mut is_quitting = false;
    let mut was_stopped = false;
    loop {
        match try_claim(data_dir) {
            Ok(Some(instance)) => return Start::First(Some(instance)),
            Ok(None) => {}
            Err(err) => {
                let _ = crate::write_studio_log(&format!("no lock for a single window: {err}"));
                return Start::First(None);
            }
        }
        match read_contact(&data_dir.join("studio.port")) {
            Contact::Port(port) => {
                let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
                match running_mirk(&addr) {
                    Some(mirk) if mirk.version.as_deref() == Some(APP_VERSION) => {
                        // Only the program the person just started may pass the foreground on.
                        let _ = winsafe::AllowSetForegroundWindow(None);
                        if token().is_some_and(|token| activate(&addr, &token, "open") == Some(204))
                        {
                            return Start::HandedOver;
                        }
                    }
                    // Another release: this one takes its place.
                    Some(mirk) if !was_stopped => {
                        asked_to_quit.get_or_insert_with(Instant::now);
                        if !is_quitting {
                            match token().map(|token| activate(&addr, &token, "quit")) {
                                Some(Some(204)) => {
                                    is_quitting = true;
                                    // Its time to end the work begins now.
                                    asked_to_quit = Some(Instant::now());
                                }
                                // The answer got lost, and it may be working: ask again.
                                Some(None) => {}
                                // It does not know how to quit.
                                Some(Some(_)) | None => was_stopped = true,
                            }
                        }
                        was_stopped |= asked_to_quit.is_some_and(|t| t.elapsed() > QUIT_PATIENCE);
                        if was_stopped {
                            stop_other_mirk(&mirk);
                        }
                    }
                    Some(_) => {}
                    None => {}
                }
            }
            Contact::WindowOnly => {
                if bring_window_forward() {
                    return Start::HandedOver;
                }
            }
            Contact::NotYet => {}
        }
        if begin.elapsed() > PATIENCE {
            return Start::Stuck;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The status of the answer; 204 means that the window does it. `None`: no answer came.
fn activate(addr: &SocketAddr, token: &str, action: &str) -> Option<u16> {
    let body = serde_json::json!({ "action": action }).to_string();
    local_request(addr, "POST", "/api/v1/desktop/activate", Some(token), &body)
        .map(|(status, _)| status)
}

fn bring_window_forward() -> bool {
    let Ok(Some(window)) =
        winsafe::HWND::FindWindow(Some(winsafe::AtomStr::from_str(WINDOW_CLASS)), None)
    else {
        return false;
    };
    let how = if window.IsIconic() {
        winsafe::co::SW::RESTORE
    } else {
        winsafe::co::SW::SHOW
    };
    window.ShowWindow(how);
    window.SetForegroundWindow()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mirk-single-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Answers like a Mirk of `version` until `requests` calls came in, and returns them.
    fn fake_mirk(
        version: &'static str,
        requests: usize,
    ) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while seen.len() < requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0; 2048];
                let mut text = String::new();
                while !text.contains("\r\n\r\n")
                    || (text.starts_with("POST") && !text.ends_with('}'))
                {
                    let n = stream.read(&mut buf).unwrap();
                    text.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                let reply = if text.starts_with("GET /health ") {
                    format!(
                        "HTTP/1.0 200 OK\r\n\r\n{{\"status\":\"ok\",\"version\":\"{version}\"}}"
                    )
                } else {
                    "HTTP/1.0 204 No Content\r\n\r\n".to_string()
                };
                stream.write_all(reply.as_bytes()).unwrap();
                seen.push(text);
            }
            seen
        });
        (port, seen)
    }

    #[test]
    fn only_one_can_be_first_and_the_place_is_free_again_afterwards() {
        let dir = temp_dir("lock");
        let first = try_claim(&dir).unwrap().unwrap();
        assert!(try_claim(&dir).unwrap().is_none());
        assert_eq!(read_contact(&first.port_file), Contact::NotYet);
        first.announce(Some(7421));
        assert_eq!(read_contact(&first.port_file), Contact::Port(7421));
        first.announce(None);
        assert_eq!(read_contact(&first.port_file), Contact::WindowOnly);
        let port_file = first.port_file.clone();
        drop(first);
        let next = try_claim(&dir).unwrap().unwrap();
        assert_eq!(read_contact(&port_file), Contact::NotYet, "left over");
        drop(next);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_second_start_asks_the_first_one_for_its_window() {
        let dir = temp_dir("second");
        let first = try_claim(&dir).unwrap().unwrap();
        let (port, seen) = fake_mirk(APP_VERSION, 2);
        first.announce(Some(port));
        let start = start(&dir, || Some("secret-token".to_string()));
        assert!(matches!(start, Start::HandedOver));
        let seen = seen.join().unwrap();
        assert!(seen[1].starts_with("POST /api/v1/desktop/activate "));
        assert!(seen[1].contains("Authorization: Bearer secret-token\r\n"));
        assert!(seen[1].ends_with(r#"{"action":"open"}"#));
        drop(first);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_release_asks_the_old_one_to_quit_and_takes_over() {
        let dir = temp_dir("update");
        let first = try_claim(&dir).unwrap().unwrap();
        let (port, seen) = fake_mirk("0.0.1", 2);
        first.announce(Some(port));
        let old = std::thread::spawn(move || {
            let seen = seen.join().unwrap();
            first.withdraw();
            drop(first);
            seen
        });
        let start = start(&dir, || Some("secret-token".to_string()));
        assert!(matches!(start, Start::First(Some(_))));
        assert!(old.join().unwrap()[1].ends_with(r#"{"action":"quit"}"#));
        drop(start);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
