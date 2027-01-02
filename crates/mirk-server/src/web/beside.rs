//! When another web server has the ports 80 and 443, with websites or a control panel.
//!
//! The page then has a port of its own, and the proof for the certificate goes through that web
//! server: it gives out the files of a folder, so a file there shows who the server belongs to.

use std::collections::HashSet;
use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{sign_in, Failure, Name, Why};

/// Where Let's Encrypt looks (RFC 8555, 8.3).
pub(super) const WHERE: &str = ".well-known/acme-challenge";
/// What web servers give out when nobody has changed it.
const USUAL: [&str; 7] = [
    "/var/www/html",
    "/usr/share/nginx/html",
    "/var/www",
    "/srv/www/htdocs",
    "/srv/http",
    "/usr/local/apache/htdocs",
    "/usr/local/www/apache24/data",
];
const SETTINGS: [&str; 5] = [
    "/etc/nginx",
    "/etc/apache2",
    "/etc/httpd",
    "/etc/lighttpd",
    "/usr/local/nginx/conf",
];
const MAX_FILES: usize = 1000;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FOLDERS: usize = 200;
const PER_REQUEST: Duration = Duration::from_secs(5);
const IN_ALL: Duration = Duration::from_secs(40);
const MAX_HOPS: usize = 5;

/// An open folder. It stays the same one, whatever somebody puts at its place meanwhile: the folders
/// of websites can belong to anybody, and Mirk can be root.
struct Folder {
    at: PathBuf,
    real: PathBuf,
    #[cfg(target_os = "linux")]
    held: std::fs::File,
}

impl Folder {
    #[cfg(target_os = "linux")]
    fn open(path: &Path) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        // With the dot, nothing but a folder opens.
        let held = std::fs::File::open(path.join("."))?;
        let at = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
        let real = std::fs::read_link(&at)?;
        Ok(Self { at, real, held })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(path: &Path) -> std::io::Result<Self> {
        let real = path.canonicalize()?;
        Ok(Self {
            at: real.clone(),
            real,
        })
    }

    #[cfg(target_os = "linux")]
    fn open_to_all(&self) -> std::io::Result<()> {
        open_to_all(&self.held, 0o755)
    }

    #[cfg(not(target_os = "linux"))]
    fn open_to_all(&self) -> std::io::Result<()> {
        // On Windows a folder does not open like this, and has no mode.
        std::fs::File::open(&self.at).map_or(Ok(()), |held| open_to_all(&held, 0o755))
    }

    /// The folder `part` in this one, and whether it is new. Never one outside of `top`.
    fn inside(&self, part: &str, top: &Path) -> std::io::Result<(Self, bool)> {
        let at = self.at.join(part);
        let is_new = match std::fs::create_dir(&at) {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => false,
            Err(err) => return Err(err),
        };
        let inside = Self::open(&at)?;
        // It can be a link to somewhere else.
        if !inside.real.starts_with(top) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok((inside, is_new))
    }
}

/// Lets the web server read it, which often is another user. By its handle: with its name, whoever
/// owns the folder could put a link to another file in its place.
fn open_to_all(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (file, mode);
    Ok(())
}

/// A file that is gone again with this value, together with the folders that were made for it.
pub(super) struct Placed {
    /// From the folder of the web server down to the one with the file.
    folders: Vec<Folder>,
    /// What is new: in which of the folders, and how it is called.
    made: Vec<(usize, &'static str)>,
    file: Option<String>,
}

impl Drop for Placed {
    fn drop(&mut self) {
        if let (Some(file), Some(folder)) = (&self.file, self.folders.last()) {
            let _ = std::fs::remove_file(folder.at.join(file));
        }
        for (within, part) in self.made.iter().rev() {
            // Only when nobody else has put something there.
            let _ = std::fs::remove_dir(self.folders[*within].at.join(part));
        }
    }
}

/// Puts a file where the web server with this folder gives it out.
pub(super) fn place(folder: &Path, name: &str, text: &str) -> std::io::Result<Placed> {
    let folder = Folder::open(folder)?;
    let top = folder.real.clone();
    let mut placed = Placed {
        folders: vec![folder],
        made: Vec::new(),
        file: None,
    };
    for (within, part) in WHERE.split('/').enumerate() {
        let (inside, is_new) = placed.folders[within].inside(part, &top)?;
        if is_new {
            placed.made.push((within, part));
            inside.open_to_all()?;
        }
        placed.folders.push(inside);
    }
    let file = placed.folders[placed.folders.len() - 1].at.join(name);
    let mut new = std::fs::OpenOptions::new();
    let mut new = new.write(true).create_new(true).open(&file)?;
    placed.file = Some(name.to_string());
    new.write_all(text.as_bytes())?;
    open_to_all(&new, 0o644)?;
    Ok(placed)
}

/// The folders that the settings of a web server name.
fn named_in(text: &str) -> impl Iterator<Item = PathBuf> + '_ {
    text.lines().filter_map(|line| {
        let line = line.trim().trim_end_matches(';').trim_end();
        let (word, rest) = line.split_once(|c: char| c.is_whitespace() || c == '=')?;
        let words = ["root", "documentroot", "server.document-root"];
        let is_it = words.contains(&word.to_ascii_lowercase().as_str());
        let quotes = |c: char| c.is_whitespace() || matches!(c, '=' | '"' | '\'');
        let folder = Path::new(rest.trim_matches(quotes));
        let is_folder = folder.has_root() && folder.parent().is_some();
        (is_it && is_folder).then(|| folder.to_path_buf())
    })
}

fn read_settings(at: &Path, depth: usize, left: &mut usize, found: &mut Vec<PathBuf>) {
    let Ok(here) = at.canonicalize() else { return };
    for entry in std::fs::read_dir(at).into_iter().flatten().flatten() {
        if *left == 0 {
            return;
        }
        *left -= 1;
        let path = entry.path();
        // Through links: what is switched on is often a link to what there is.
        let Ok(about) = std::fs::metadata(&path) else {
            continue;
        };
        if about.is_dir() {
            // Links to the log files and the modules often lie here too, and there are many of them.
            let real = path.canonicalize().unwrap_or_default();
            if depth > 0 && (real.starts_with("/etc") || real.starts_with(&here)) {
                read_settings(&path, depth - 1, left, found);
            }
        } else if about.is_file() && about.len() <= MAX_FILE_BYTES {
            if let Ok(text) = std::fs::read(&path) {
                found.extend(named_in(&String::from_utf8_lossy(&text)));
            }
        }
    }
}

/// Every folder that could be the right one, the most likely first.
fn folders(known: Option<&Path>) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = known.map(Path::to_path_buf).into_iter().collect();
    all.extend(USUAL.map(PathBuf::from));
    let mut left = MAX_FILES;
    for at in SETTINGS {
        read_settings(Path::new(at), 5, &mut left, &mut all);
    }
    let mut seen = HashSet::new();
    all.retain(|folder| seen.insert(folder.clone()) && folder.is_dir());
    all.truncate(MAX_FOLDERS);
    all
}

/// What came of asking for the file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Given {
    Yes,
    No,
    /// Nobody answered at all.
    Nobody,
}

/// Looks at the file as Let's Encrypt does, from here. `near`: asks there in place of the address of
/// the name.
async fn is_given_out(
    http: &reqwest::Client,
    near: Option<SocketAddr>,
    name: &Name,
    file: &str,
    text: &str,
) -> Given {
    let host = name.host();
    let Ok(mut url) = reqwest::Url::parse(&format!("http://{host}/{WHERE}/{file}")) else {
        return Given::No;
    };
    for hop in 0..=MAX_HOPS {
        let mut to = url.clone();
        let near = near.filter(|_| url.host_str() == Some(host.as_str()));
        if let Some(near) = near {
            let _ = to.set_ip_host(near.ip());
            if to.scheme() == "http" && to.port().is_none() {
                let _ = to.set_port(Some(near.port()));
            }
        }
        let mut request = http.get(to);
        if near.is_some() {
            let port = url.port().map(|port| format!(":{port}"));
            request = request.header("host", host.clone() + &port.unwrap_or_default());
        }
        let mut answer = match request.send().await {
            Ok(answer) => answer,
            Err(_) if hop == 0 => return Given::Nobody,
            Err(_) => return Given::No,
        };
        if answer.status().is_redirection() {
            let goes = answer.headers().get("location");
            let goes = goes.and_then(|to| url.join(to.to_str().ok()?).ok());
            match goes {
                Some(goes) => url = goes,
                None => return Given::No,
            }
            continue;
        }
        let mut got = Vec::new();
        while let Ok(Some(part)) = answer.chunk().await {
            got.extend_from_slice(&part);
            if got.len() > text.len() + 2 {
                return Given::No;
            }
        }
        let is_it = String::from_utf8_lossy(&got).trim_end() == text;
        return if is_it { Given::Yes } else { Given::No };
    }
    Given::No
}

/// The folder whose files the web server gives out for `name`. `known` is the one from before.
/// `at` is where the web server answers, if not at `name`.
pub(super) async fn find(
    name: &Name,
    known: Option<PathBuf>,
    at: Option<SocketAddr>,
) -> Result<PathBuf, Failure> {
    let http = reqwest::Client::builder()
        .timeout(PER_REQUEST)
        .no_proxy()
        // It often sends everybody to https://. Let's Encrypt goes along and does not look at the
        // certificate there, which is the one that is missing.
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(true)
        .build()
        .map_err(|err| Failure::other(err.to_string()))?;
    let all = tokio::task::spawn_blocking(move || folders(known.as_deref()));
    let all = all.await.map_err(|err| Failure::other(err.to_string()))?;
    // All folders at the address that Let's Encrypt sees, and only then here: a web server can have
    // different websites at the two. Behind a router, a server cannot always reach itself from outside.
    let here = SocketAddr::from((Ipv4Addr::LOCALHOST, 80));
    let places = at.map_or_else(|| vec![None, Some(here)], |at| vec![Some(at)]);
    let look = async {
        for near in places {
            for folder in &all {
                let file = format!("mirk-{}", hex::encode(sign_in::random::<8>()?));
                let text = hex::encode(sign_in::random::<16>()?);
                let Ok(_placed) = place(folder, &file, &text) else {
                    continue;
                };
                match is_given_out(&http, near, name, &file, &text).await {
                    Given::Yes => return Ok(Some(folder.clone())),
                    Given::No => {}
                    Given::Nobody => break,
                }
            }
        }
        anyhow::Ok(None)
    };
    match tokio::time::timeout(IN_ALL, look).await {
        Ok(Ok(Some(folder))) => Ok(folder),
        Ok(Err(err)) => Err(err.into()),
        Ok(Ok(None)) | Err(_) => Err(Failure::new(
            Why::NoWay,
            "No folder was found whose files the web server on port 80 gives out.".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folders_of_web_servers_are_read_from_their_settings() {
        let text =
            "server {\n  listen 80;\n  root /srv/a;\n\troot   \"/srv/b c\" ;\n # root /no;\n\
            rooted /no;\n root html;\n root /;\n}\nDocumentRoot \"/home/x/public_html\"\n\
            documentroot /srv/d\nserver.document-root = \"/srv/e\"\nroot $where;\nroot";
        let found: Vec<_> = named_in(text).collect();
        let expected = [
            "/srv/a",
            "/srv/b c",
            "/home/x/public_html",
            "/srv/d",
            "/srv/e",
        ];
        assert_eq!(found, expected.map(PathBuf::from));
    }

    #[cfg(unix)]
    #[test]
    fn links_out_of_the_settings_lead_to_files_but_not_to_folders() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("mirk-settings-{}", uuid::Uuid::new_v4()));
        let (settings, logs, sites) = (root.join("nginx"), root.join("logs"), root.join("sites"));
        for folder in [&settings.join("on"), &logs, &sites] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(logs.join("access"), "root /srv/no;").unwrap();
        std::fs::write(sites.join("a"), "root /srv/a;").unwrap();
        symlink(&logs, settings.join("logs")).unwrap();
        symlink(sites.join("a"), settings.join("on/a")).unwrap();
        let (mut left, mut found) = (MAX_FILES, Vec::new());
        read_settings(&settings, 5, &mut left, &mut found);
        assert_eq!(found, [PathBuf::from("/srv/a")]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_and_its_folders_are_gone_afterwards() {
        let root = std::env::temp_dir().join(format!("mirk-beside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join(WHERE).join("a");
        let placed = place(&root, "a", "text").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "text");
        assert!(
            place(&root, "a", "other").is_err(),
            "nothing is written over"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "text");
        #[cfg(unix)]
        for (path, mode) in [
            (file.clone(), 0o644),
            (root.join(".well-known"), 0o755),
            (root.join(WHERE), 0o755),
        ] {
            use std::os::unix::fs::PermissionsExt;
            let about = std::fs::metadata(&path).unwrap().permissions();
            assert_eq!(about.mode() & 0o777, mode, "{}", path.display());
        }
        drop(placed);
        assert!(!root.join(".well-known").exists());

        // What was there before stays.
        std::fs::create_dir_all(root.join(WHERE)).unwrap();
        std::fs::write(root.join(WHERE).join("theirs"), "x").unwrap();
        drop(place(&root, "a", "text").unwrap());
        assert!(!file.exists() && root.join(WHERE).join("theirs").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_redirect_is_followed_with_the_right_name() {
        use axum::http::{header, HeaderMap, StatusCode, Uri};
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = tcp.local_addr().unwrap();
        let answer = move |headers: HeaderMap, uri: Uri| async move {
            let host = headers[header::HOST].to_str().unwrap().to_string();
            let goes = |to: String| (StatusCode::FOUND, [(header::LOCATION, to)], String::new());
            match (host.as_str(), uri.path()) {
                // To itself under another path, as some do with a slash.
                ("mirk.example.org", path) if path.ends_with("/a") => goes(format!("{path}/")),
                ("mirk.example.org", path) if path.ends_with("/a/") => (
                    StatusCode::OK,
                    [(header::LOCATION, String::new())],
                    "text\n".into(),
                ),
                // To another name: the one from before would only lead here again.
                ("mirk.example.org", path) if path.ends_with("/b") => {
                    goes(format!("http://{at}{path}"))
                }
                (host, path) if *host == at.to_string() && path.ends_with("/b") => (
                    StatusCode::OK,
                    [(header::LOCATION, String::new())],
                    "text".into(),
                ),
                (_, path) if path.ends_with("/round") => goes(path.to_string()),
                _ => (
                    StatusCode::OK,
                    [(header::LOCATION, String::new())],
                    "x".repeat(9000),
                ),
            }
        };
        tokio::spawn(async move { axum::serve(tcp, axum::Router::new().fallback(answer)).await });
        let http = reqwest::Client::builder().no_proxy();
        let http = http
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let name = Name::parse("mirk.example.org").unwrap();
        for (file, expected) in [
            ("a", Given::Yes),
            ("b", Given::Yes),
            ("round", Given::No),
            ("other", Given::No),
        ] {
            let given = is_given_out(&http, Some(at), &name, file, "text").await;
            assert!(given == expected, "{file}");
        }
        let nobody = is_given_out(
            &http,
            Some("127.0.0.1:1".parse().unwrap()),
            &name,
            "a",
            "text",
        );
        assert!(nobody.await == Given::Nobody);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_does_not_lead_elsewhere() {
        let root = std::env::temp_dir().join(format!("mirk-beside-{}", uuid::Uuid::new_v4()));
        let (site, other) = (root.join("site"), root.join("other"));
        std::fs::create_dir_all(&site).unwrap();
        std::fs::create_dir_all(other.join("acme-challenge")).unwrap();
        std::os::unix::fs::symlink(&other, site.join(".well-known")).unwrap();
        assert!(place(&site, "a", "text").is_err());
        assert!(!other.join("acme-challenge/a").exists());
        // Also one that leads to nothing yet.
        std::fs::remove_file(site.join(".well-known")).unwrap();
        std::os::unix::fs::symlink(root.join("new"), site.join(".well-known")).unwrap();
        assert!(place(&site, "a", "text").is_err());
        assert!(!root.join("new").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
