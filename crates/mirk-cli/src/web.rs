//! `mirk web`: opens the page of Mirk at the address of a server, locked with a password.
//!
//! Mirk itself does the work (`mirk_server::web`). This asks the person, opens the firewall of the
//! server, and says in plain words what is left to do when something is in the way.

use std::fs::File;
use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use mirk_server::auth::read_client_token;
use mirk_server::web::{self, Do, Done, Failure, Name, On, Report, Why};
use reqwest::StatusCode;

use crate::service::{from_elsewhere, is_taken, set_to, Service};
use crate::session_client::{build_near_client, describe_send_error, endpoint, read_json};

#[derive(Debug, Subcommand)]
pub enum WebAction {
    /// Open the page of Mirk to the internet. It gets an address with https:// and a password
    On {
        /// The address or the domain of this server (default: Mirk looks for it)
        address: Option<String>,
        /// The port of the page (default: 443, or 8443 when a web server has that one)
        #[arg(long)]
        port: Option<u16>,
        /// Do not ask: this is my server, and I agree to the terms of Let's Encrypt
        #[arg(long)]
        agree: bool,
        /// Another source of certificates, for tests
        #[arg(long, hide = true)]
        directory: Option<String>,
    },
    /// Show whether the page is open, and who is signed in
    Status,
    /// Make a new password. Everybody has to sign in again
    Password,
    /// Close the page. Mirk goes on, and is opened through ssh again
    Off,
}

/// Mirk waits for three minutes at most.
const PATIENCE: Duration = Duration::from_secs(240);
/// Let's Encrypt wants an hour of peace after five failures.
const MAX_TRIES: usize = 4;
/// What the page gets when a web server has 443.
const OTHER_PORTS: [u16; 2] = [8443, 7443];

pub async fn run(action: WebAction) -> Result<()> {
    let service = Service::here()?;
    match action {
        WebAction::On {
            address,
            port,
            agree,
            directory,
        } => {
            let mirk = Mirk::ready(&service).await?;
            on(&service, &mirk, address, port, agree, directory).await
        }
        WebAction::Status => {
            let report = Mirk::running(&service)?.report().await?;
            for line in words_of(&report, now(), service.how_to_call()) {
                println!("{line}");
            }
            if report.is_on {
                service.tell_if_it_ends();
            }
            Ok(())
        }
        WebAction::Password => {
            let me = service.how_to_call();
            // Before the one from before is gone.
            if !std::io::stdout().is_terminal() {
                bail!("The password is only shown in a terminal. Nothing was changed.\nThrough ssh, use: ssh -t <server> {me} web password");
            }
            let done = Mirk::running(&service)?.change(&Do::Password).await??;
            match done.address {
                Some(address) => tell_password(&address, done.password.as_deref(), me),
                None => {
                    tell_password("(closed)", done.password.as_deref(), me);
                    println!("The page is closed. Open it with: {me} web on");
                }
            }
            Ok(())
        }
        WebAction::Off => off(&service).await,
    }
}

async fn off(service: &Service) -> Result<()> {
    let mirk = Mirk::running(service)?;
    let report = mirk.report().await?;
    mirk.change(&Do::Off).await??;
    println!("The page is closed, and everybody is signed out. Mirk goes on.");
    if let Some(address) = report.address {
        if let Some(firewall) = Firewall::here() {
            let port = port_in(&address);
            let name = firewall.name();
            println!(
                "The firewall ({name}) stays as it is, also where it was opened for port {port}."
            );
        }
        let me = service.how_to_call();
        println!("`{me} web on` opens it again with the same password.");
    }
    Ok(())
}

/// Closes the page of a service that is about to go. Its address, if it was open.
pub async fn close_page(at: SocketAddr) -> Option<String> {
    let address = page_at(at).await?.address;
    let done = Mirk::at(at).ok()?.change(&Do::Off).await;
    done.ok()?.ok()?;
    address
}

/// What the service on this computer says about its page.
pub async fn page_at(at: SocketAddr) -> Option<Report> {
    let report = Mirk::at(at).ok()?.report().await.ok()?;
    Some(report).filter(|report| report.is_on)
}

/// The Mirk that runs as the service.
struct Mirk {
    at: SocketAddr,
    http: reqwest::Client,
}

/// What a request for a change gets: what was done, or why not.
type Changed = Result<Done, Failed>;

/// In words for the person who asked.
#[derive(Debug)]
struct Failed(Failure);

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0.detail)
    }
}

impl std::error::Error for Failed {}

impl Mirk {
    fn at(at: SocketAddr) -> Result<Self> {
        let token = read_client_token().context("Mirk has no key yet. Is this its user?")?;
        let http = build_near_client(&token)?;
        Ok(Self { at, http })
    }

    fn running(service: &Service) -> Result<Self> {
        Self::at(service.runs_at()?)
    }

    /// Sets the service up if there is none. One from before an update starts again.
    async fn ready(service: &Service) -> Result<Self> {
        let mirk = Self::at(service.make_ready().await?)?;
        let asked = mirk.http.get(mirk.url()?).send().await;
        let asked = asked.map_err(|err| describe_send_error(err, &mirk.server()))?;
        if asked.status() == StatusCode::NOT_FOUND {
            println!("The Mirk that runs here is older. It starts again now, and answers that are being written end.");
            service.restart().await?;
        }
        Ok(mirk)
    }

    fn server(&self) -> String {
        format!("http://{}", self.at)
    }

    fn url(&self) -> Result<reqwest::Url> {
        endpoint(&self.server(), &["api", "v1", "web"])
    }

    async fn report(&self) -> Result<Report> {
        let asked = self.http.get(self.url()?).send().await;
        let asked = asked.map_err(|err| describe_send_error(err, &self.server()))?;
        if asked.status() == StatusCode::NOT_FOUND {
            bail!("The Mirk that runs here is older than this command. Run `mirk service restart` first.");
        }
        Ok(serde_json::from_value(read_json(asked).await?)?)
    }

    async fn change(&self, what: &Do) -> Result<Changed> {
        let request = self.http.post(self.url()?).timeout(PATIENCE).json(what);
        let answer = request.send().await;
        let answer = answer.map_err(|err| describe_send_error(err, &self.server()))?;
        if answer.status() != StatusCode::CONFLICT {
            return Ok(Ok(serde_json::from_value(read_json(answer).await?)?));
        }
        let text = answer.text().await?;
        match serde_json::from_str(&text) {
            Ok(failure) => Ok(Err(Failed(failure))),
            // It is no service, and the answer says so.
            Err(_) => {
                let told: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                bail!(
                    "{}",
                    told["error"].as_str().unwrap_or("Mirk did not do it.")
                )
            }
        }
    }
}

// ---- opening ----

/// The terminal itself: with `curl … | bash` the input is the script.
struct Terminal {
    read: BufReader<File>,
    write: File,
}

impl Terminal {
    fn open() -> Option<Self> {
        let write = File::options()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()?;
        let read = BufReader::new(write.try_clone().ok()?);
        Some(Self { read, write })
    }

    /// Throws away what was typed before the question. It was no answer to it.
    fn forget_typed(&self) {
        #[cfg(target_os = "linux")]
        {
            use std::io::Read;
            use std::os::unix::fs::OpenOptionsExt;
            /// Takes what is there and does not wait for more.
            const O_NONBLOCK: i32 = 0o4000;
            let waiting = File::options()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open("/dev/tty");
            if let Ok(mut waiting) = waiting {
                let mut part = [0; 4096];
                while waiting.read(&mut part).is_ok_and(|length| length > 0) {}
            }
        }
    }

    /// `None` when the terminal is gone.
    fn ask(&mut self, text: &str) -> Option<String> {
        self.forget_typed();
        write!(self.write, "{text}").ok()?;
        self.write.flush().ok()?;
        let mut line = String::new();
        let length = self.read.read_line(&mut line).ok()?;
        (length > 0).then(|| line.trim().to_ascii_lowercase())
    }

    fn agrees(&mut self, text: &str) -> bool {
        let mut answer = self.ask(text);
        for _ in 0..3 {
            match answer.as_deref() {
                Some("y" | "yes") => return true,
                Some("") => {
                    let text = "Nothing is open yet. Type y to agree, or n to stop: ";
                    answer = self.ask(text);
                }
                _ => return false,
            }
        }
        false
    }
}

/// What is known about the server before anything is done.
struct Plan {
    name: Name,
    port: u16,
    /// Who has port 443, if it is somebody else.
    other: Option<String>,
    /// Port 80 is free or belongs to Mirk. Then it sends people on who type no https://.
    with_80: bool,
    firewall: Option<Firewall>,
    is_root: bool,
    /// How this person calls Mirk.
    me: &'static str,
}

impl Plan {
    /// The port over which Let's Encrypt looks.
    fn proof_port(&self) -> u16 {
        if self.port == 443 {
            443
        } else {
            80
        }
    }

    fn address(&self) -> String {
        match self.port {
            443 => format!("https://{}", self.name.host()),
            port => format!("https://{}:{port}", self.name.host()),
        }
    }

    fn ports(&self) -> Vec<u16> {
        let needs_80 = self.with_80 || self.proof_port() == 80;
        let all = [Some(self.port), needs_80.then_some(80)];
        all.into_iter().flatten().collect()
    }

    fn question(&self, terms: &str) -> String {
        let mut text = format!(
            "\nThis opens Mirk to the internet: {}\n{}\n\n",
            self.address(),
            if self.is_root {
                "Whoever has the password controls this whole server."
            } else {
                "Whoever has the password can do on this server what you can do."
            }
        );
        if let Some(other) = &self.other {
            let port = self.port;
            text +=
                &format!("  - {other} has port 443 here and keeps it. Mirk gets port {port}.\n");
        }
        if let (Some(firewall), true) = (&self.firewall, self.is_root) {
            let ports: Vec<_> = self.ports().iter().map(u16::to_string).collect();
            let (name, ports) = (firewall.name(), ports.join(" and "));
            text += &format!("  - The firewall of this server ({name}) is opened for {ports}.\n");
        }
        text += "  - A free certificate from Let's Encrypt secures the connection. With it, the\n";
        text += "    address appears in public lists, and strangers will try passwords there.\n";
        text += &format!("    Its terms: {terms}\n\n");
        text + "This is my server, and I agree. Type y, then Enter: "
    }
}

async fn on(
    service: &Service,
    mirk: &Mirk,
    address: Option<String>,
    port: Option<u16>,
    agree: bool,
    directory: Option<String>,
) -> Result<()> {
    let me = service.how_to_call();
    let report = mirk.report().await?;
    // Also when it is closed: it opens again where it was.
    let stored = report.address.as_deref();
    let stored = stored.and_then(|at| Some((name_in(at).ok()?, port_in(at))));
    let typed = address.as_deref().map(Name::parse).transpose()?;
    let name = match (typed, &stored) {
        (Some(typed), _) => typed,
        (None, Some((before @ Name::Dns(_), _))) => before.clone(),
        (None, Some((before @ Name::Ip(ip), _))) if is_own(*ip) => before.clone(),
        // A server of a cloud can have another address after a pause.
        (None, Some((before, _))) => {
            match find_address(mirk, me).await {
                Ok(found) => {
                    if found != *before {
                        println!("The page is at {before}. This server goes out to the internet as {found}.");
                        println!("To keep the page where it is: {me} web on {before}");
                        if agree && report.is_on {
                            bail!("To move it: {me} web on {found}");
                        }
                    }
                    found
                }
                Err(_) if report.is_on => before.clone(),
                Err(err) => return Err(err),
            }
        }
        (None, None) => find_address(mirk, me).await?,
    };
    if !name.is_public() && directory.is_none() {
        bail!("{}", no_address(&name.to_string(), mirk.at, me));
    }
    let before = stored.as_ref().filter(|_| report.is_on);
    let is_same =
        before.is_some_and(|(had, at)| *had == name && port.is_none_or(|port| port == *at));
    if let (true, true, Some(address)) = (is_same, report.is_open, &report.address) {
        if report.trouble.is_none() {
            println!("Mirk is open already:\n\n    {address}\n");
            println!("The password is the one from before. For a new one: {me} web password");
            return Ok(());
        }
        println!(
            "The page is open, but its certificate could not be renewed. Mirk tries it again now."
        );
    }

    let is_other = report.listens != Some(443) && is_port_taken(443);
    let other = is_other.then(|| who_has(443));
    if let (Some(443), Some(other)) = (port, &other) {
        bail!("{other} has port 443 here. Leave `--port` away, then Mirk takes another one.");
    }
    let kept_port = stored.map(|(_, at)| at);
    let kept_port = kept_port.filter(|port| *port != 443 || other.is_none());
    let wants = match port.or(kept_port) {
        Some(port) => port,
        None if other.is_none() => 443,
        None => {
            let is_ours = |port: &u16| report.listens == Some(*port);
            let mut all = OTHER_PORTS.into_iter();
            let free = all.find(|port| is_ours(port) || !is_port_taken(*port));
            free.with_context(|| format!("The ports 443, 8443 and 7443 are all in use. Name a free one: {me} web on --port 9443"))?
        }
    };
    let mut plan = Plan {
        name,
        port: wants,
        other,
        with_80: report.has_80 || !is_port_taken(80),
        firewall: Firewall::here(),
        is_root: service.is_root(),
        me,
    };

    let terms = web::terms(directory.as_deref()).await;
    let terms = terms.map_err(|why| anyhow!("{}", explained(&why, &plan, mirk.at)))?;
    let mut terminal = Terminal::open();
    if !agree {
        let Some(terminal) = &mut terminal else {
            bail!("Nobody can answer here. Read the terms of Let's Encrypt at {terms}, then run `{me} web on --agree`.");
        };
        if !terminal.agrees(&plan.question(&terms)) {
            bail!("Nothing was changed. To do it later: {me} web on");
        }
    }
    if let Some(firewall) = &plan.firewall {
        firewall.open(&plan.ports(), plan.is_root);
    }

    println!("Getting the certificate. This can take two minutes ...");
    let ask = Do::On(On {
        name: plan.name.to_string(),
        // Without one, Mirk takes the next when 443 turns out to be in use.
        port: port.or((plan.port != 443).then_some(plan.port)),
        agreed_to: terms,
        directory,
    });
    for left in (0..MAX_TRIES).rev() {
        let failure = match mirk.change(&ask).await? {
            Ok(done) => {
                let address = done.address.unwrap_or_else(|| plan.address());
                let real = port_in(&address);
                if real != plan.port {
                    println!(
                        "Port {} is in use here, so the page has port {real}.",
                        plan.port
                    );
                    plan.port = real;
                    if let Some(firewall) = &plan.firewall {
                        firewall.open(&plan.ports(), plan.is_root);
                    }
                }
                tell_ready(&address, done.password.as_deref(), &plan);
                return Ok(());
            }
            Err(Failed(failure)) => failure,
        };
        let text = explained(&failure, &plan, mirk.at);
        let can_wait = matches!(failure.why, Why::Unreachable | Why::NoName) && left > 0;
        let Some(terminal) = terminal.as_mut().filter(|_| can_wait) else {
            bail!("{text}\n{}", stays(report.is_open));
        };
        println!("\n{text}");
        if terminal.ask("Press Enter when that is done. To stop, type n: ") != Some(String::new()) {
            bail!("{}", stays(report.is_open));
        }
        println!("Trying again ...");
    }
    unreachable!("the last try ends it")
}

fn stays(was_open: bool) -> &'static str {
    if was_open {
        "The page stays as it was."
    } else {
        "The page stays closed."
    }
}

fn name_in(address: &str) -> Result<Name> {
    let url = reqwest::Url::parse(address)?;
    Name::parse(url.host_str().unwrap_or_default())
}

fn port_in(address: &str) -> u16 {
    let url = reqwest::Url::parse(address).ok();
    url.and_then(|url| url.port()).unwrap_or(443)
}

/// Whether this computer itself has the address. In most clouds it does not know it.
fn is_own(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

/// Which address of this computer goes out to the internet.
fn own_address(to: &str) -> Option<IpAddr> {
    let any = if to.starts_with('[') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    // Nothing is sent: only the way there is looked up.
    let socket = UdpSocket::bind(any).ok()?;
    socket.connect(to).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// The address at which others reach this server.
async fn find_address(mirk: &Mirk, me: &str) -> Result<Name> {
    let own = own_address("1.1.1.1:53");
    if let Some(own) = own.map(Name::Ip).filter(Name::is_public) {
        return Ok(own);
    }
    // The address that the person came to. In most clouds it is one inside.
    let ssh = set_to("SSH_CONNECTION").unwrap_or_default();
    let came_to = ssh
        .split_whitespace()
        .nth(2)
        .and_then(|at| Name::parse(at).ok());
    if let Some(came_to) = came_to.filter(Name::is_public) {
        return Ok(came_to);
    }
    if let Some(seen) = seen_from_outside().await.filter(Name::is_public) {
        return Ok(seen);
    }
    let sixth = own_address("[2606:4700:4700::1111]:53").map(Name::Ip);
    if let Some(sixth) = sixth.filter(Name::is_public) {
        return Ok(sixth);
    }
    let own = own.map_or_else(|| "none".to_string(), |own| own.to_string());
    bail!("{}", no_address(&own, mirk.at, me))
}

/// In a cloud, a server does not know its own address on the internet. Somebody outside does.
async fn seen_from_outside() -> Option<Name> {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(8));
    let asked = http.build().ok()?.get("https://1.1.1.1/cdn-cgi/trace");
    let text = asked.send().await.ok()?.text().await.ok()?;
    let ip = text.lines().find_map(|line| line.strip_prefix("ip="))?;
    Some(Name::Ip(ip.trim().parse().ok()?))
}

fn no_address(own: &str, at: SocketAddr, me: &str) -> String {
    format!(
        "This server has no address on the internet (its own: {own}).\nIf it has one that Mirk does not see, or a domain: {me} web on <address>\nOtherwise open Mirk through ssh:\n{}",
        from_elsewhere(at, set_to)
    )
}

fn is_port_taken(port: u16) -> bool {
    let near = is_taken(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    // Some only listen at the address of the server.
    near || own_address("1.1.1.1:53").is_some_and(|ip| is_taken(SocketAddr::from((ip, port))))
}

fn said_by(program: &str, args: &[&str]) -> Option<String> {
    let said = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&said.stdout).into_owned();
    said.status.success().then_some(text)
}

/// The program that has this port, in words that start a sentence.
fn who_has(port: u16) -> String {
    let filter = format!("sport = :{port}");
    let said = said_by("ss", &["-Hltnp", &filter]).unwrap_or_default();
    let name = program_in(&said);
    name.map_or_else(|| "Another program".to_string(), |name| name.to_string())
}

/// In `users:(("nginx",pid=1,fd=6))`. Without root, `ss` leaves that out.
fn program_in(said: &str) -> Option<&str> {
    let name = said.split("((\"").nth(1)?.split('"').next()?;
    Some(name).filter(|name| !name.is_empty())
}

// ---- the firewall of the server ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Firewall {
    Ufw,
    Firewalld,
}

impl Firewall {
    fn here() -> Option<Self> {
        let ufw = std::fs::read_to_string("/etc/ufw/ufw.conf").unwrap_or_default();
        if ufw.lines().any(|line| line.trim() == "ENABLED=yes") {
            return Some(Self::Ufw);
        }
        let is_on = said_by("systemctl", &["is-active", "firewalld"]).is_some();
        is_on.then_some(Self::Firewalld)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ufw => "ufw",
            Self::Firewalld => "firewalld",
        }
    }

    fn commands(self, ports: &[u16]) -> Vec<Vec<String>> {
        let words = |text: String| text.split(' ').map(str::to_string).collect();
        let of = |port: &u16| match self {
            Self::Ufw => vec![words(format!("ufw allow {port}/tcp"))],
            // Once for now, and once for after the next start.
            Self::Firewalld => vec![
                words(format!("firewall-cmd --add-port={port}/tcp")),
                words(format!("firewall-cmd --permanent --add-port={port}/tcp")),
            ],
        };
        ports.iter().flat_map(of).collect()
    }

    /// It only adds: whoever is connected stays.
    fn open(self, ports: &[u16], is_root: bool) {
        let commands = self.commands(ports);
        if !is_root {
            println!(
                "\nThis server has a firewall ({}). Open it once, if that is not done yet:",
                self.name()
            );
            for command in commands {
                println!("    sudo {}", command.join(" "));
            }
            println!();
            return;
        }
        for command in commands {
            let args: Vec<&str> = command[1..].iter().map(String::as_str).collect();
            if said_by(&command[0], &args).is_none() {
                println!("This did not work: {}", command.join(" "));
            }
        }
    }
}

// ---- words ----

/// What is in the way, and what to do about it.
fn explained(failure: &Failure, plan: &Plan, at: SocketAddr) -> String {
    let (name, port, proof) = (&plan.name, plan.port, plan.proof_port());
    let (me, sudo) = (plan.me, if plan.is_root { "" } else { "sudo " });
    match failure.why {
        Why::Permission => format!(
            "Only an administrator may open port {proof}. Allow it once with this, then run `{me} web on` again:\n\n    echo net.ipv4.ip_unprivileged_port_start=80 | sudo tee /etc/sysctl.d/60-mirk-web.conf && sudo sysctl -p /etc/sysctl.d/60-mirk-web.conf\n\nAfter that, every account on this server may open the ports from 80 on. If others work here too, set Mirk up as root instead."
        ),
        Why::Taken => format!(
            "Port {port} is in use by {}. Name a free one: {me} web on --port 9443",
            who_has(port)
        ),
        Why::NoWay => {
            let (who, ports) = match &plan.other {
                Some(other) => (other.as_str(), "ports 443 and 80"),
                None => ("Another program", "port 80"),
            };
            let no_right = if plan.is_root {
                ""
            } else {
                "\nPerhaps you may not write into the folder of that website. An administrator can allow it once. With the usual folder:\n    sudo install -d -o $(id -un) /var/www/html/.well-known/acme-challenge"
            };
            format!(
                "{who} has the {ports} here. Mirk needs port 80 for the certificate, or a folder whose files are given out at http://{}/, and found none.{no_right}\nIf no website runs here, end that program: {sudo}systemctl disable --now <its service>\nThen: {me} web on\nOtherwise open Mirk through ssh:\n{}",
                name.host(),
                from_elsewhere(at, set_to)
            )
        }
        Why::NoName => format!(
            "The domain {name} does not lead to this server yet. At the company where you have it, set an A record for it with the address of this server. It can take some minutes until everybody knows it.\n(Let's Encrypt says: {})",
            failure.detail
        ),
        Why::Unreachable => unreachable_text(proof, name, maker().as_deref(), &failure.detail),
        Why::SomeoneElse => format!(
            "Something else answers at {name}, not this server. Is the address right? If not: {me} web on <address>\nLet's Encrypt says: {}",
            failure.detail
        ),
        Why::Limited => {
            let wait = failure.again_at.map(|at| until(at, now()));
            let wait = wait.unwrap_or_else(|| "later".into());
            format!("There were too many certificates for {name}. Let's Encrypt gives the next one {wait}. Please leave the folder ~/.mirk/web as it is.\nIt says: {}", failure.detail)
        }
        Why::NoInternet => format!(
            "Let's Encrypt cannot be reached from this server. Is it allowed to open https:// addresses?\n({})",
            failure.detail
        ),
        Why::Clock => format!(
            "The clock of this server seems to be wrong. Look with `timedatectl`, and set it with `{sudo}timedatectl set-ntp true`.\n({})",
            failure.detail
        ),
        Why::Address => no_address(&name.to_string(), at, me),
        Why::Other => format!("It did not work: {}", failure.detail),
    }
}

/// Who made this computer, when it is one of a cloud.
fn maker() -> Option<String> {
    std::fs::read_to_string("/sys/class/dmi/id/sys_vendor").ok()
}

fn unreachable_text(port: u16, name: &Name, maker: Option<&str>, detail: &str) -> String {
    let detail = format!("(Let's Encrypt says: {detail})");
    if maker.is_some_and(|maker| maker.contains("Amazon")) {
        return format!("One step is left, on the website of AWS:\n  EC2 > Instances > your server > Security > its security group > Edit inbound rules.\n  Add two rules, then save:\n    HTTPS   Anywhere-IPv4\n    HTTP    Anywhere-IPv4\n{detail}");
    }
    format!("{name} cannot be reached on port {port} from the internet.\nOpen the ports 443 and 80 (TCP) for everybody: in the firewall on the website of your provider, and in the one of the server if it has one.\nAt home, let the router pass them on to this computer.\n{detail}")
}

fn now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs() as i64)
}

/// `in 3 hours`, and how long ago without the first word.
fn until(at: i64, now: i64) -> String {
    format!("in {}", span(at - now))
}

fn span(seconds: i64) -> String {
    let (count, what) = match seconds.max(0) {
        s if s < 90 => return "a minute".into(),
        s if s < 90 * 60 => ((s + 30) / 60, "minutes"),
        s if s < 36 * 3600 => ((s + 1800) / 3600, "hours"),
        s => ((s + 43200) / 86400, "days"),
    };
    format!("{count} {what}")
}

/// A password does not belong into the log of a program that sets up servers.
fn tell_password(address: &str, password: Option<&str>, me: &str) {
    println!("    {address}");
    match password {
        Some(password) if std::io::stdout().is_terminal() => {
            println!("    Password: {password}\n");
            println!("Save it now. Mirk shows it only this once.");
        }
        Some(_) => println!(
            "\nThe password is only shown in a terminal. Get one there with: {me} web password"
        ),
        None => println!("\nThe password is the one from before. For a new one: {me} web password"),
    }
}

fn tell_ready(address: &str, password: Option<&str>, plan: &Plan) {
    let (me, port) = (plan.me, plan.port);
    println!("\nMirk is open.");
    println!("  New password : {me} web password");
    println!("  Who is in    : {me} web status");
    println!("  Close it     : {me} web off");
    if port != 443 {
        println!("  If it does not open, allow port {port} (TCP) in the firewall of this server and in the one on the website of your provider.");
        // Common next to cPanel. It lets in what its list names.
        if Path::new("/etc/csf/csf.conf").exists() && !Path::new("/etc/csf/csf.disable").exists() {
            println!("  This server has the firewall CSF: add {port} to TCP_IN and TCP6_IN in /etc/csf/csf.conf, then run: csf -r");
        }
    }
    println!("\nOpen this on any computer or phone:\n");
    tell_password(address, password, me);
}

fn words_of(report: &Report, now: i64, me: &str) -> Vec<String> {
    let address = report.address.as_deref().unwrap_or_default();
    if !report.is_on {
        return vec![format!("The page is closed. Open it with: {me} web on")];
    }
    let mut lines = vec![if report.is_open {
        format!("The page is open: {address}")
    } else {
        format!("The page should be open at {address}, but it is not.")
    }];
    if let Some(trouble) = &report.trouble {
        let left = report.until.filter(|at| *at > now);
        let port = port_in(address);
        lines.push(match (trouble.why, left) {
            (Why::Taken, _) => format!("Another program has port {port}: {}", who_has(port)),
            (Why::Permission, _) => {
                format!("Mirk may not open a port that it needs: {}", trouble.detail)
            }
            (_, Some(at)) => format!(
                "Its certificate cannot be renewed, and ends {}: {}",
                until(at, now),
                trouble.detail
            ),
            (_, None) => format!("It has no certificate: {}", trouble.detail),
        });
        lines.push(format!(
            "Mirk tries again by itself. To see what to do: {me} web on"
        ));
    }
    if report.devices.is_empty() {
        lines.push("Nobody is signed in.".into());
        return lines;
    }
    lines.push("Signed in:".into());
    let mut devices: Vec<_> = report.devices.iter().collect();
    devices.sort_by_key(|device| -device.used);
    for device in devices {
        let (name, from, used) = (&device.name, &device.from, span(now - device.used));
        lines.push(format!("  {name:<22} {from:<16} last used {used} ago"));
    }
    lines.push(format!("To sign everybody out: {me} web password"));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use mirk_server::web::Device;

    fn plan(port: u16, other: Option<&str>, firewall: Option<Firewall>, is_root: bool) -> Plan {
        Plan {
            name: Name::parse("203.0.113.7").unwrap(),
            port,
            other: other.map(str::to_string),
            with_80: other.is_none(),
            firewall,
            is_root,
            me: "mirk",
        }
    }

    #[test]
    fn the_question_says_what_will_happen() {
        let text = plan(443, None, Some(Firewall::Ufw), true).question("https://example.org/t");
        assert!(text.contains("https://203.0.113.7\n"), "{text}");
        assert!(text.contains("controls this whole server"));
        assert!(text.contains("(ufw) is opened for 443 and 80."));
        assert!(text.contains("https://example.org/t"));
        assert!(!text.contains("keeps it"));
        let text = plan(8443, Some("httpd"), Some(Firewall::Ufw), false).question("t");
        assert!(text.contains("https://203.0.113.7:8443\n"), "{text}");
        assert!(text.contains("httpd has port 443 here and keeps it. Mirk gets port 8443."));
        assert!(!text.contains("is opened for"), "only root can do that");
        assert!(text.contains("what you can do"));

        // 443 is free, and the person wants another port.
        let mut free = plan(9443, None, Some(Firewall::Ufw), true);
        assert!(!free.question("t").contains("keeps it"));
        assert_eq!((free.ports(), free.proof_port()), (vec![9443, 80], 80));
        // A web server has port 80 only. Its websites are none of our business.
        free.port = 443;
        free.with_80 = false;
        assert_eq!((free.ports(), free.proof_port()), (vec![443], 443));
    }

    #[test]
    fn whoever_is_in_the_way_is_told_about() {
        let at: SocketAddr = "127.0.0.1:7420".parse().unwrap();
        let failure = |why| Failure {
            why,
            detail: "told why".into(),
            again_at: Some(now() + 7200),
        };
        let plain = plan(443, None, None, true);
        let beside = plan(8443, Some("nginx"), None, true);
        let told = |why, plan: &Plan| explained(&failure(why), plan, at);
        assert!(told(Why::Permission, &plain).contains("ip_unprivileged_port_start=80"));
        assert!(told(Why::NoWay, &beside).contains("nginx has the ports 443 and 80 here"));
        assert!(told(Why::Limited, &plain).contains("the next one in 2 hours"));
        for why in [
            Why::SomeoneElse,
            Why::Limited,
            Why::NoInternet,
            Why::Clock,
            Why::Other,
        ] {
            assert!(told(why, &plain).contains("told why"), "{why:?}");
        }
        let name = &plain.name;
        let text = unreachable_text(443, name, Some("Amazon EC2\n"), "Timeout");
        assert!(text.contains("security group") && text.contains("Timeout"));
        let text = unreachable_text(80, name, Some("Hetzner"), "Timeout");
        assert!(text.contains("on port 80 from the internet"), "{text}");
        assert!(told(Why::NoName, &plain).contains("A record"));
        let text = told(Why::NoWay, &plan(9443, None, None, true));
        assert!(
            text.contains("Another program has the port 80 here"),
            "{text}"
        );
    }

    #[test]
    fn the_program_on_a_port_is_named() {
        let said = "LISTEN 0 511 0.0.0.0:443 0.0.0.0:* users:((\"nginx\",pid=9,fd=6),(\"nginx\",pid=8,fd=6))";
        assert_eq!(program_in(said), Some("nginx"));
        assert_eq!(program_in("LISTEN 0 511 0.0.0.0:443 0.0.0.0:*"), None);
        assert_eq!(program_in(""), None);
    }

    #[test]
    fn a_firewall_is_opened_for_now_and_for_later() {
        let of = |firewall: Firewall| -> Vec<String> {
            let all = firewall.commands(&[8443, 80]);
            all.iter().map(|command| command.join(" ")).collect()
        };
        assert_eq!(
            of(Firewall::Ufw),
            ["ufw allow 8443/tcp", "ufw allow 80/tcp"]
        );
        let firewalld = of(Firewall::Firewalld);
        assert_eq!(firewalld.len(), 4);
        assert!(firewalld.contains(&"firewall-cmd --permanent --add-port=8443/tcp".to_string()));
    }

    #[test]
    fn an_address_gives_its_name_and_its_port() {
        for (address, name, port) in [
            ("https://203.0.113.7", "203.0.113.7", 443),
            ("https://203.0.113.7:8443", "203.0.113.7", 8443),
            ("https://[2001:db8::7]:8443", "2001:db8::7", 8443),
            ("https://mirk.example.org", "mirk.example.org", 443),
        ] {
            assert_eq!(name_in(address).unwrap().to_string(), name);
            assert_eq!(port_in(address), port);
        }
    }

    #[test]
    fn the_status_says_who_is_in_and_what_is_wrong() {
        let mut report = Report {
            is_on: false,
            is_open: false,
            address: None,
            listens: None,
            has_80: false,
            until: None,
            trouble: None,
            tell: false,
            devices: Vec::new(),
        };
        assert!(words_of(&report, 0, "mirk")[0].contains("closed"));
        report.is_on = true;
        report.is_open = true;
        report.address = Some("https://203.0.113.7".into());
        report.until = Some(200_000);
        report.devices = vec![Device {
            name: "Safari on iPhone".into(),
            from: "198.51.100.9".into(),
            began: 0,
            used: 100_000 - 7200,
        }];
        let text = words_of(&report, 100_000, "sudo mirk").join("\n");
        assert!(text.contains("The page is open: https://203.0.113.7"));
        assert!(text.contains("Safari on iPhone") && text.contains("last used 2 hours ago"));
        report.trouble = Some(Failure {
            why: Why::Unreachable,
            detail: "told why".into(),
            again_at: None,
        });
        let text = words_of(&report, 100_000, "sudo mirk").join("\n");
        assert!(text.contains("ends in 28 hours: told why"), "{text}");
        assert!(text.contains("what to do: sudo mirk web on"), "{text}");
        report.is_open = false;
        report.until = Some(5);
        let text = words_of(&report, 100_000, "sudo mirk").join("\n");
        assert!(text.contains("but it is not") && text.contains("no certificate"));
        report.trouble.as_mut().unwrap().why = Why::Taken;
        let text = words_of(&report, 100_000, "mirk").join("\n");
        assert!(
            text.contains("has port 443") && !text.contains("certificate"),
            "{text}"
        );
    }

    #[test]
    fn times_are_said_in_words() {
        for (seconds, words) in [
            (-5, "a minute"),
            (60, "a minute"),
            (600, "10 minutes"),
            (5400, "2 hours"),
            (11 * 3600, "11 hours"),
            (21 * 3600, "21 hours"),
            (3 * 86400, "3 days"),
        ] {
            assert_eq!(span(seconds), words);
        }
    }
}
