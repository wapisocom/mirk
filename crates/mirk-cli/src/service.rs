//! Mirk on a Linux server: `mirk service` lets systemd run it, so that it goes on after you sign
//! out and starts with the computer. Also says how to open it from the computer you sit at.
//!
//! What goes into the unit file is decided by plain functions, so it is tested on every system.

use crate::session_client::is_mirk_running;
use anyhow::{bail, Context, Result};
use clap::Subcommand;
use mirk_server::{default_user_db_path, validate_bind, DaemonMode};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Subcommand)]
pub enum ServiceAction {
    /// Run Mirk in the background now and every time this computer starts. If it runs already, it
    /// starts again, and answers that are being written end
    Install {
        /// Where it listens (default: 127.0.0.1:7420, or what it was set up with before)
        #[arg(long, env = "MIRK_BIND")]
        bind: Option<SocketAddr>,
    },
    /// Say whether Mirk runs in the background and how to open it
    Status,
    /// Start it again, for example after an update. Answers that are being written end
    Restart,
    /// Stop it and no longer start it with this computer. Your chats stay
    Remove,
}

pub async fn run(action: ServiceAction) -> Result<()> {
    let service = Service::here()?;
    match action {
        ServiceAction::Install { bind } => service.install(bind, true).await,
        ServiceAction::Status => service.status().await,
        ServiceAction::Restart => service.restart().await,
        ServiceAction::Remove => service.remove().await,
    }
}

const UNIT: &str = "mirk.service";
/// The first line of every unit file that Mirk wrote. Another one is never changed.
const MARK: &str = "# Written by `mirk service install`.";
const USUAL_ADDRESS: &str = "127.0.0.1:7420";
/// What the service takes over from the terminal. systemd starts programs with almost nothing set.
/// No keys: everybody on the computer can ask systemd for these.
const TAKEN_OVER: [&str; 21] = [
    "PATH",
    "LANG",
    "LC_ALL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "MIRK_ALLOWED_ROOTS",
    "MIRK_AUTO_INSTALL",
    "MIRK_DB_PATH",
    PAGE_FOR,
    "MIRK_USAGE_CHECKS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];
/// Where the installer puts root's Mirk.
const FOR_ALL: &str = "/usr/local/bin/mirk";
/// The user who set up the service of the whole computer with sudo. They open its page through ssh
/// under their own name, not as root.
const PAGE_FOR: &str = "MIRK_PAGE_FOR";
/// Everybody has these, so nobody is told about them.
const USUAL: [&str; 6] = ["PATH", "LANG", "LC_ALL", "HOME", "MIRK_SERVICE", PAGE_FOR];

/// The service of the person who asks. Root has one of the whole computer, everybody else their own.
pub struct Service {
    uid: u32,
    home: PathBuf,
    file: PathBuf,
}

impl Service {
    pub fn here() -> Result<Self> {
        if !cfg!(target_os = "linux") {
            bail!("`mirk service` is for Linux computers with systemd. Here, start Mirk with `mirk` or `mirk daemon`.");
        }
        if !Path::new("/run/systemd/system").is_dir() {
            bail!("This Linux does not run systemd, so Mirk cannot set up a service. `mirk daemon` runs until it is ended; start it with what starts services here.");
        }
        let about_me = std::fs::read_to_string("/proc/self/status")?;
        let uid = effective_uid(&about_me).context("Cannot find out who you are")?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let home = home.filter(|home| home.is_absolute());
        let home = home.context("HOME is not set to a folder")?;
        let file = if uid == 0 {
            Path::new("/etc/systemd/system").join(UNIT)
        } else {
            home.join(".config/systemd/user").join(UNIT)
        };
        Ok(Self { uid, home, file })
    }

    pub fn is_root(&self) -> bool {
        self.uid == 0
    }

    /// What this person types in front of a command.
    pub fn how_to_call(&self) -> &'static str {
        if !self.is_root() || through_sudo().is_none() {
            return "mirk";
        }
        // On RHEL and its relatives, sudo does not look into the folder where root's Mirk is.
        let Ok(program) = std::env::current_exe() else {
            return "sudo mirk";
        };
        let folders = std::env::var_os("PATH").unwrap_or_default();
        let is_found =
            std::env::split_paths(&folders).any(|at| is_same(&at.join("mirk"), &program));
        if is_found || program != Path::new(FOR_ALL) {
            "sudo mirk"
        } else {
            "sudo /usr/local/bin/mirk"
        }
    }

    /// Without root it can end together with the last sign-in.
    pub fn tell_if_it_ends(&self) {
        if !self.is_root() && !self.stays_after_sign_out() {
            println!("It ends when you sign out. To change that, run this once:");
            println!("    sudo loginctl enable-linger {}", self.name());
        }
    }

    /// The unit file as Mirk wrote it, `None` when there is none.
    fn written(&self) -> Result<Option<String>> {
        let file = self.file.display();
        match std::fs::read_to_string(&self.file) {
            Ok(text) if text.starts_with(MARK) => Ok(Some(text)),
            Ok(_) => bail!("{file} was not written by Mirk, so Mirk leaves it alone."),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("Cannot read {file}")),
        }
    }

    fn needs_written(&self) -> Result<String> {
        if let Some(text) = self.written()? {
            return Ok(text);
        }
        if let Some(whose) = self.somebody_elses() {
            bail!("{whose}");
        }
        bail!("Mirk is not set up as a service. Set it up with `mirk service install`.")
    }

    /// Mirk runs here already, for root and not for this person, or the other way round with `sudo`.
    /// Says how to get to it.
    fn somebody_elses(&self) -> Option<String> {
        let set_up_in = |file: &Path| {
            let text = std::fs::read_to_string(file).ok()?;
            text.starts_with(MARK).then_some(text)
        };
        if !self.is_root() {
            let file = Path::new("/etc/systemd/system").join(UNIT);
            let program = program_in(&set_up_in(&file)?)?;
            let program = program.display();
            return Some(format!("Mirk runs as root here. Call it with `sudo`, for example: sudo {program} web status"));
        }
        let who = through_sudo()?;
        let all = std::fs::read_to_string("/etc/passwd").ok()?;
        let file = home_in(&all, &who)?.join(".config/systemd/user").join(UNIT);
        set_up_in(&file).map(|_| format!("Mirk runs in the background here already, as {who}. To use that one, leave `sudo` away, for example: mirk web on\nTo use one of root instead, run `mirk service remove` as {who} first, without sudo."))
    }

    /// This program, if the service may start it.
    fn program(&self) -> Result<PathBuf> {
        let program = std::env::current_exe().context("Cannot find the program itself")?;
        if self.is_root() && owner_of(&program).is_some_and(|owner| owner != 0) {
            if let Some(who) = through_sudo() {
                bail!("Run this without sudo. With it, Mirk would run as root, with root's chats and sign-ins instead of those of {who}.");
            }
            let program = program.display();
            bail!("{program} belongs to another user, who could change what runs as root. Install Mirk as root first.");
        }
        Ok(program)
    }

    fn write(&self, text: &str) -> Result<()> {
        let folder = self.file.parent().context("The unit file has no folder")?;
        std::fs::create_dir_all(folder)
            .with_context(|| format!("Cannot create {}", folder.display()))?;
        let new = self.file.with_extension("service.new");
        std::fs::write(&new, text)
            .and_then(|()| std::fs::rename(&new, &self.file))
            .with_context(|| format!("Cannot write {}", self.file.display()))
    }

    /// Nobody else may listen there. One that is just ending gets a moment.
    async fn needs_free(&self, bind: SocketAddr) -> Result<()> {
        let started = Instant::now();
        while is_taken(bind) {
            if started.elapsed() < Duration::from_secs(4) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            if is_mirk_running(&format!("http://{bind}")).await {
                if let Some(whose) = self.somebody_elses() {
                    bail!("{whose}");
                }
                bail!("Mirk already runs at {bind}. If you started it by hand, end it with `pkill -x mirk` and run this again. If it belongs to somebody else, choose another address: `mirk service install --bind 127.0.0.1:7430`.");
            }
            bail!("{bind} is in use by another program. Choose another address, for example `mirk service install --bind 127.0.0.1:7430`.");
        }
        Ok(())
    }

    /// Where the service runs, without changing anything.
    pub fn runs_at(&self) -> Result<SocketAddr> {
        let text = self.needs_written()?;
        if !self.is_running() {
            bail!("Mirk is set up as a service, but it does not run. Start it with `mirk service restart`.");
        }
        address_in(&text).context("The unit file names no address")
    }

    /// The same, and if it does not run yet, it does afterwards.
    pub async fn make_ready(&self) -> Result<SocketAddr> {
        if self.written()?.is_none() {
            self.install(None, false).await?;
        } else {
            if !self.is_running() {
                self.restart().await?;
            }
            self.tell_if_it_ends();
        }
        self.runs_at()
    }

    /// `tells`: says how to open Mirk. Not when something better follows.
    async fn install(&self, bind: Option<SocketAddr>, tells: bool) -> Result<()> {
        let program = self.program()?;
        let before = self.written()?;
        let had = before.as_deref().and_then(address_in);
        let bind = match bind.or(had) {
            Some(bind) => bind,
            None => USUAL_ADDRESS.parse()?,
        };
        validate_bind(DaemonMode::Local, bind)?;
        if bind.port() == 0 {
            bail!("Name a port, for example `--bind {USUAL_ADDRESS}`.");
        }
        let was_running = self.is_running();
        if !(was_running && had == Some(bind)) {
            self.needs_free(bind).await?;
        }

        let kept = before.as_deref().map(settings_in).unwrap_or_default();
        let now = |name: &str| {
            let name = if name == PAGE_FOR { "SUDO_UID" } else { name };
            std::env::var(name).ok()
        };
        let (mut settings, left_out) = settings(now, &kept);
        if self.is_root() {
            settings.push(("HOME".into(), self.home.display().to_string()));
        }
        // Tells Mirk how it is started, for what it says to the person.
        settings.push(("MIRK_SERVICE".into(), "1".into()));
        let text = unit_file(&program, bind, &settings, self.is_root())?;
        self.write(&text)?;

        // Before the rest: it also starts what runs the services of somebody who is not signed in.
        let stays = self.is_root() || self.stay_after_sign_out();
        if let Err(err) = self.reload().await {
            if before.is_none() {
                let _ = std::fs::remove_file(&self.file);
            }
            return Err(err);
        }
        if was_running {
            println!("Mirk starts again now. Answers that are being written end.");
        }
        self.systemctl(&["enable", UNIT])?;
        self.start_again(bind).await?;

        if stays {
            println!("Mirk runs in the background and starts with this computer.");
        } else {
            println!("Mirk runs in the background, but only while you are signed in.");
            println!("To let it go on after that and start with this computer, run this once:");
            println!("    sudo loginctl enable-linger {}", self.name());
        }
        if tells && self.is_root() && through_sudo().is_some() {
            println!("It runs as root, with root's chats and sign-ins. To use your own, run `sudo mirk service remove` and then `mirk service install`.");
        }
        if tells {
            self.tell(bind, &text).await;
        }
        for name in left_out {
            let scope = if self.is_root() { "" } else { "--user " };
            println!("{name} holds a password, and everybody here could read it in the service. Mirk left it out.");
            println!("To set it all the same: systemctl {scope}edit mirk");
        }
        Ok(())
    }

    async fn status(&self) -> Result<()> {
        let text = self.needs_written()?;
        let bind = address_in(&text).context("The unit file names no address")?;
        if !self.is_running() {
            bail!("Mirk is set up as a service, but it does not run. Start it with `mirk service restart`.");
        }
        if !is_mirk_running(&format!("http://{bind}")).await {
            bail!("Mirk runs as a service, but it does not answer at {bind}. Start it again with `mirk service restart`.");
        }
        println!("Mirk runs in the background.");
        self.tell_if_it_ends();
        self.tell(bind, &text).await;
        Ok(())
    }

    pub async fn restart(&self) -> Result<()> {
        let text = self.needs_written()?;
        let bind = address_in(&text).context("The unit file names no address")?;
        let program = self.program()?;
        if !self.is_running() {
            self.needs_free(bind).await?;
        }
        // An update can lie in another folder than the program before.
        let old = program_in(&text).context("The unit file names no program")?;
        if !is_same(&old, &program) {
            let line = start_line(&program, bind)?;
            let lines = text.lines().map(|old| {
                let is_start = old.starts_with("ExecStart=");
                if is_start {
                    line.as_str()
                } else {
                    old
                }
            });
            self.write(&(lines.collect::<Vec<_>>().join("\n") + "\n"))?;
            self.reload().await?;
            let (old, new) = (old.display(), program.display());
            println!("The service now uses {new} (before: {old}).");
        }
        self.start_again(bind).await?;
        println!("Mirk was started again.");
        Ok(())
    }

    async fn start_again(&self, bind: SocketAddr) -> Result<()> {
        // After several starts in a row systemd refuses another one.
        let _ = self.systemctl(&["reset-failed", UNIT]);
        self.systemctl(&["restart", UNIT])?;
        self.wait_until_it_answers(bind).await
    }

    async fn remove(&self) -> Result<()> {
        let Some(text) = self.written()? else {
            println!("Mirk is not set up as a service.");
            return Ok(());
        };
        // Otherwise it would open to the internet again when somebody sets Mirk up the next time.
        let page = match address_in(&text) {
            Some(bind) => crate::web::close_page(bind).await,
            None => None,
        };
        self.systemctl(&["disable", "--now", UNIT])?;
        std::fs::remove_file(&self.file)
            .with_context(|| format!("Cannot remove {}", self.file.display()))?;
        self.systemctl(&["daemon-reload"])?;
        println!("Mirk no longer runs in the background. Your chats are still there.");
        if let Some(address) = page {
            println!("The page at {address} is closed too.");
        }
        Ok(())
    }

    async fn tell(&self, bind: SocketAddr, unit: &str) {
        let me = self.how_to_call();
        println!("  Address   : http://{bind}");
        print!("{}", from_elsewhere(bind, set_to));
        match crate::web::page_at(bind).await {
            Some(page) => {
                let address = page.address.unwrap_or_default();
                println!(
                    "  Or        : in any browser and on the phone, with the password: {address}"
                );
                println!(
                    "              (who is in there: {me} web status, to close it: {me} web off)"
                );
            }
            None => println!(
                "  Or        : in any browser and on the phone, with a password: {me} web on"
            ),
        }
        for (name, value) in settings_in(unit) {
            if !USUAL.contains(&name.as_str()) {
                println!("  Set       : {name}={value}");
            }
        }
        println!("  Log       : journalctl {} mirk -f", self.log_option());
        println!("  Update    : install the new version, then `{me} service restart`");
        println!("  Undo      : {me} service remove");
    }

    /// `--user -u` finds nothing where the log is not kept on the disk, as on RHEL.
    fn log_option(&self) -> &'static str {
        if self.is_root() {
            "-u"
        } else {
            "--user-unit"
        }
    }

    /// Lets the services of this person run while they are not signed in. Some computers want an
    /// administrator for that.
    fn stay_after_sign_out(&self) -> bool {
        if !self.stays_after_sign_out() {
            let mut ask = Command::new("loginctl");
            // Without the name it would be the one who signed in, which is somebody else after `su`.
            // Nobody answers a question for a password here.
            let uid = self.uid.to_string();
            ask.args(["--no-ask-password", "enable-linger", &uid]);
            let _ = ask.stdin(Stdio::null()).output();
        }
        self.stays_after_sign_out()
    }

    fn stays_after_sign_out(&self) -> bool {
        let uid = self.uid.to_string();
        let mut ask = Command::new("loginctl");
        ask.args(["show-user", &uid, "--property=Linger"]);
        let said = ask.stdin(Stdio::null()).output();
        said.is_ok_and(|said| String::from_utf8_lossy(&said.stdout).trim() == "Linger=yes")
    }

    fn name(&self) -> String {
        let said = Command::new("id").arg("-un").output().ok();
        let name = said.map(|said| String::from_utf8_lossy(&said.stdout).trim().to_string());
        name.filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.uid.to_string())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("systemctl");
        if !self.is_root() {
            command.arg("--user");
            // Not set in every kind of sign-in, and after `su` still that of the person before.
            // Without the right one systemctl finds nobody to ask.
            command.env("XDG_RUNTIME_DIR", format!("/run/user/{}", self.uid));
            command.env_remove("DBUS_SESSION_BUS_ADDRESS");
        }
        command.args(args).stdin(Stdio::null());
        command
    }

    fn systemctl(&self, args: &[&str]) -> Result<String> {
        let said = self.command(args).output();
        let said = said.context("Cannot run systemctl")?;
        if !said.status.success() {
            let why = String::from_utf8_lossy(&said.stderr).trim().to_string();
            bail!("`systemctl {}` failed: {why}", args.join(" "));
        }
        Ok(String::from_utf8_lossy(&said.stdout).into_owned())
    }

    fn is_running(&self) -> bool {
        self.systemctl(&["is-active", "--quiet", UNIT]).is_ok()
    }

    /// What runs the services of a person needs a moment when they have just been allowed to stay.
    async fn reload(&self) -> Result<()> {
        let started = Instant::now();
        loop {
            match self.systemctl(&["daemon-reload"]) {
                Err(_) if started.elapsed() < Duration::from_secs(10) => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                Err(err) if !self.is_root() => {
                    let name = self.name();
                    return Err(err).with_context(|| format!("systemd runs no services for you yet. Allow it once with `sudo loginctl enable-linger {name}`, then run this again"));
                }
                answer => return answer.map(drop),
            }
        }
    }

    /// A large list of chats can take a while to open after an update.
    async fn wait_until_it_answers(&self, bind: SocketAddr) -> Result<()> {
        let url = format!("http://{bind}");
        let started = Instant::now();
        let ended = loop {
            let fields = ["show", UNIT, "--property=ActiveState,SubState"];
            let state = self.systemctl(&fields)?;
            if has_ended(&state) {
                break true;
            }
            if is_mirk_running(&url).await {
                // Was it this one? Another Mirk at the same address makes it end at once.
                tokio::time::sleep(Duration::from_millis(500)).await;
                if has_ended(&self.systemctl(&fields)?) {
                    break true;
                }
                return Ok(());
            }
            if started.elapsed() > Duration::from_secs(120) {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        };
        let mut log = Command::new("journalctl");
        log.args([
            self.log_option(),
            UNIT,
            "-n",
            "12",
            "--no-pager",
            "-o",
            "cat",
        ]);
        if let Ok(said) = log.stdin(Stdio::null()).output() {
            eprint!("{}", String::from_utf8_lossy(&said.stdout));
        }
        if ended && self.is_root() {
            bail!("Mirk did not start as a service. To see why, run `mirk daemon --bind {bind}`. If that works and this computer uses SELinux, the program has to be in /usr/local/bin.");
        }
        if ended {
            bail!("Mirk did not start as a service. To see why, run `mirk daemon --bind {bind}`.");
        }
        bail!("Mirk was started, but it does not answer at {bind} yet. Look again with `mirk service status`.")
    }
}

/// Who used `sudo` for this, unless it was root.
fn through_sudo() -> Option<String> {
    set_to("SUDO_USER").filter(|who| who != "root")
}

/// The folder of a user, from `/etc/passwd`: `name:x:1000:1000:words:/home/name:/bin/bash`.
fn home_in(all: &str, who: &str) -> Option<PathBuf> {
    let fields = all.lines().map(|line| line.split(':').collect::<Vec<_>>());
    let of_them = fields.into_iter().find(|fields| fields[0] == who)?;
    of_them.get(5).map(PathBuf::from)
}

/// The address of the person's own service when Mirk answers there with this database. A second
/// Mirk with the same chats would end what the service is doing.
pub async fn where_it_runs(db: Option<&Path>) -> Option<SocketAddr> {
    let unit = Service::here().ok()?.written().ok()??;
    if !has_same_chats(&unit, db, &default_user_db_path()) {
        return None;
    }
    let bind = address_in(&unit)?;
    is_mirk_running(&format!("http://{bind}"))
        .await
        .then_some(bind)
}

fn has_same_chats(unit: &str, db: Option<&Path>, usual: &Path) -> bool {
    let mut named = settings_in(unit).into_iter();
    let named = named.find_map(|(name, value)| (name == "MIRK_DB_PATH").then_some(value));
    let of_service = named.map_or_else(|| usual.to_path_buf(), PathBuf::from);
    is_same(&of_service, db.unwrap_or(usual))
}

fn is_same(one: &Path, other: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    real(one) == real(other)
}

/// What the service starts with, and the names of what was left out because of a password in it. What
/// is not set in this terminal stays as it was. Set to nothing, it goes.
fn settings(
    now: impl Fn(&str) -> Option<String>,
    before: &[(String, String)],
) -> (Vec<(String, String)>, Vec<&'static str>) {
    let (mut settings, mut left_out) = (Vec::new(), Vec::new());
    for name in TAKEN_OVER {
        let had = before.iter().find(|(had, _)| had == name);
        let had = had.map(|(_, value)| value.clone());
        let value = match now(name) {
            None => had,
            Some(value) if value.trim().is_empty() => None,
            Some(value) if holds_password(name, &value) => {
                left_out.push(name);
                None
            }
            Some(value) => Some(match name {
                // A short one, as in a command over ssh, must not hide the tools from before.
                "PATH" => joined(&value, had.as_deref().unwrap_or_default()),
                // The service starts in another folder than this one.
                "MIRK_DB_PATH" | "CLAUDE_CONFIG_DIR" | "CODEX_HOME" => {
                    let full = std::path::absolute(&value).ok();
                    full.map_or(value, |path| path.display().to_string())
                }
                _ => value,
            }),
        };
        settings.extend(value.map(|value| (name.to_string(), value)));
    }
    (settings, left_out)
}

/// `http://name:password@server`
fn holds_password(name: &str, value: &str) -> bool {
    let server = value.split_once("://").map_or(value, |(_, rest)| rest);
    let server = server.split('/').next().unwrap_or_default();
    name.to_ascii_lowercase().ends_with("_proxy") && server.contains('@')
}

/// The folders of both lists, each one once.
fn joined(first: &str, second: &str) -> String {
    let mut folders: Vec<&str> = Vec::new();
    for folder in first.split(':').chain(second.split(':')) {
        if !folder.is_empty() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders.join(":")
}

/// The line that starts `program`.
fn start_line(program: &Path, bind: SocketAddr) -> Result<String> {
    let path = program.to_str().filter(|path| {
        // Older versions of systemd read these in the name of a program in their own way.
        path.starts_with('/') && !path.contains(['$', '%', '"', '\'', '\\']) && is_plain(path)
    });
    let path = path.with_context(|| {
        let path = program.display();
        format!("systemd cannot start a program from {path}. Move it to a folder with a simple name, for example /usr/local/bin.")
    })?;
    Ok(format!("ExecStart=\"{path}\" daemon --bind {bind}"))
}

/// The text of the unit file.
fn unit_file(
    program: &Path,
    bind: SocketAddr,
    settings: &[(String, String)],
    is_root: bool,
) -> Result<String> {
    let start = start_line(program, bind)?;
    let mut text = format!(
        "{MARK}\n# `mirk service remove` takes it away again.\n\n[Unit]\nDescription=Mirk\n"
    );
    if is_root {
        text += "After=network-online.target\nWants=network-online.target\n";
    }
    // A Mirk that cannot start, for example with a broken database, does not try for ever.
    text += "StartLimitIntervalSec=300\nStartLimitBurst=5\n\n[Service]\n";
    text += &start;
    text += "\n";
    if is_root {
        text += "User=root\n";
    }
    text += "WorkingDirectory=~\n";
    for (name, value) in settings.iter().filter(|(_, value)| is_plain(value)) {
        let value = value.replace('\\', r"\\").replace('"', "\\\"");
        text += &format!("Environment=\"{name}={}\"\n", value.replace('%', "%%"));
    }
    text += "Restart=on-failure\nRestartSec=5\n";
    // One build that needs too much memory must not end Mirk with all its chats.
    text += "OOMPolicy=continue\n";
    // Otherwise every thread keeps memory of its own, which is a lot on a small server. Without
    // quotes: it is no setting of the person.
    text += "Environment=MALLOC_ARENA_MAX=2\n";
    // The usual 1024 would be used up by a few programs that only connect and say nothing.
    text += "LimitNOFILE=65536:524288\n";
    // Mirk gives the answers that are being written ten seconds to end.
    text += "TimeoutStopSec=30\n\n[Install]\n";
    text += if is_root {
        "WantedBy=multi-user.target\n"
    } else {
        "WantedBy=default.target\n"
    };
    Ok(text)
}

fn is_plain(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

/// The settings in a unit file of Mirk.
fn settings_in(unit: &str) -> Vec<(String, String)> {
    let lines = unit.lines().filter_map(|line| {
        let line = line.strip_prefix("Environment=\"")?.strip_suffix('"')?;
        let (name, value) = line.split_once('=')?;
        let (mut plain, mut signs) = (String::new(), value.chars());
        while let Some(sign) = signs.next() {
            // `\\`, `\"` and `%%` stand for the second sign.
            plain.extend(if matches!(sign, '\\' | '%') {
                signs.next()
            } else {
                Some(sign)
            });
        }
        Some((name.to_string(), plain))
    });
    lines.collect()
}

/// The program in a unit file of Mirk.
fn program_in(unit: &str) -> Option<PathBuf> {
    let start = unit
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart=\""))?;
    start.split_once('"').map(|(path, _)| PathBuf::from(path))
}

/// The address in a unit file of Mirk.
fn address_in(unit: &str) -> Option<SocketAddr> {
    let start = unit.lines().find(|line| line.starts_with("ExecStart="))?;
    start.rsplit_once(" --bind ")?.1.trim().parse().ok()
}

/// The user a program works as, from `/proc/self/status`: `Uid:  real  effective  saved  files`.
fn effective_uid(status: &str) -> Option<u32> {
    let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Has the program ended although it should run? It is then tried again, or given up.
fn has_ended(state: &str) -> bool {
    state
        .lines()
        .any(|line| matches!(line.trim(), "ActiveState=failed" | "SubState=auto-restart"))
}

#[cfg(unix)]
fn owner_of(file: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(file).ok().map(|about| about.uid())
}

#[cfg(not(unix))]
fn owner_of(_file: &Path) -> Option<u32> {
    None
}

pub fn is_taken(bind: SocketAddr) -> bool {
    TcpStream::connect_timeout(&bind, Duration::from_millis(180)).is_ok()
}

pub fn set_to(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Can a browser open here? On a server without a screen `xdg-open` may take over the terminal
/// with a text browser, which cannot show Mirk.
pub fn has_screen(get: impl Fn(&str) -> Option<String>) -> bool {
    let shown = ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME"];
    !cfg!(target_os = "linux") || shown.iter().any(|name| get(name).is_some())
}

/// Does the person probably sit at another computer?
pub fn is_elsewhere(get: impl Fn(&str) -> Option<String>) -> bool {
    get("SSH_CONNECTION").is_some() || !has_screen(get)
}

/// An address that only counts inside a network.
fn is_private(address: &str) -> bool {
    match address.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            let is_shared = a == 100 && (64..128).contains(&b);
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || is_shared
        }
        Ok(IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
        Err(_) => false,
    }
}

/// How to open Mirk from the computer the person sits at. Mirk itself only talks to its own
/// computer, so ssh carries the page over. A Mirk may run there too: the port is another one.
pub fn from_elsewhere(bind: SocketAddr, get: impl Fn(&str) -> Option<String>) -> String {
    let who = ["SUDO_USER", "USER", "LOGNAME"];
    let who = who.iter().find_map(|name| get(name));
    let who = who.unwrap_or_else(|| "you".into());
    let ssh = get("SSH_CONNECTION").unwrap_or_default();
    let ssh: Vec<&str> = ssh.split_whitespace().collect();
    let (server, port) = match ssh[..] {
        // Somebody from outside reached an address inside, as in most clouds: it is another one there.
        [person, _, server, _] if is_private(server) && !is_private(person) => {
            ("<this-server>", "")
        }
        [_, _, server, port] => (server, port),
        _ => ("<this-server>", ""),
    };
    let port = match port {
        "" | "22" => String::new(),
        port => format!("-p {port} "),
    };
    let own = bind.port().checked_add(1).unwrap_or(7421);
    format!(
        "  Open it   : on the computer you sit at, run\n                ssh {port}-L {own}:{bind} {who}@{server}\n              (your usual ssh command with the -L part added) and, while it is\n              connected, go to http://localhost:{own}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    fn lines(text: &str) -> Vec<&str> {
        text.lines().collect()
    }

    #[test]
    fn the_unit_file_says_who_what_and_when() {
        let settings = [
            (
                "PATH".to_string(),
                "/home/ali/my tools:/usr/bin".to_string(),
            ),
            ("LANG".to_string(), "C.UTF-8".to_string()),
        ];
        let program = Path::new("/home/ali/.local/bin/mirk");
        let own = unit_file(program, at("127.0.0.1:7420"), &settings, false).unwrap();
        assert!(own.starts_with(MARK));
        assert_eq!(program_in(&own).as_deref(), Some(program));
        assert_eq!(settings_in(&own), settings);
        for line in [
            "ExecStart=\"/home/ali/.local/bin/mirk\" daemon --bind 127.0.0.1:7420",
            "Environment=\"PATH=/home/ali/my tools:/usr/bin\"",
            "Environment=\"LANG=C.UTF-8\"",
            "WorkingDirectory=~",
            "OOMPolicy=continue",
            "LimitNOFILE=65536:524288",
            "Environment=MALLOC_ARENA_MAX=2",
            "WantedBy=default.target",
        ] {
            assert!(lines(&own).contains(&line), "{line}\n{own}");
        }
        assert!(!own.contains("User=") && !own.contains("network-online"));

        let program = Path::new("/usr/local/bin/mirk");
        let all = unit_file(program, at("127.0.0.1:7420"), &settings, true).unwrap();
        for line in [
            "User=root",
            "WantedBy=multi-user.target",
            "After=network-online.target",
        ] {
            assert!(lines(&all).contains(&line), "{line}\n{all}");
        }
    }

    #[test]
    fn the_folder_of_a_user_is_found() {
        let all = "root:x:0:0:root:/root:/bin/bash\n\nbroken\nali:x:1000:1000:Ali,,,:/home/ali:/bin/bash\n";
        assert_eq!(home_in(all, "ali"), Some("/home/ali".into()));
        assert_eq!(home_in(all, "al"), None);
        assert_eq!(home_in(all, "broken"), None);
    }

    #[test]
    fn nothing_in_a_setting_can_add_to_the_unit_file() {
        let setting = |value: &str| {
            let settings = [("PATH".to_string(), value.to_string())];
            let program = Path::new("/usr/local/bin/mirk");
            unit_file(program, at("127.0.0.1:7420"), &settings, false).unwrap()
        };
        let text = setting(r#"/a%b:/c"d:/e\f:/g$h"#);
        let line = r#"Environment="PATH=/a%%b:/c\"d:/e\\f:/g$h""#;
        assert!(lines(&text).contains(&line), "{text}");
        let read = settings_in(&text);
        assert_eq!(read[0].1, r#"/a%b:/c"d:/e\f:/g$h"#, "read back as it was");
        let text = setting("/a\nExecStartPre=/bin/evil");
        assert!(!text.contains("evil") && !text.contains("PATH="), "{text}");
    }

    #[test]
    fn a_program_that_systemd_cannot_start_is_refused() {
        for path in [
            "mirk",
            "/home/a%b/mirk",
            "/home/$x/mirk",
            "/home/a\"b/mirk",
            "/home/a\nb/mirk",
        ] {
            let made = unit_file(Path::new(path), at("127.0.0.1:7420"), &[], false);
            assert!(made.is_err(), "{path}");
        }
        let spaced = Path::new("/home/Ali Veli/çok güzel/mirk");
        assert!(unit_file(spaced, at("127.0.0.1:7420"), &[], false).is_ok());
    }

    #[test]
    fn a_second_setup_keeps_what_this_terminal_does_not_set() {
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        let before = [
            pair("PATH", "/home/ali/.nvm/bin:/usr/bin"),
            pair("MIRK_DB_PATH", "/data/mirk.db"),
            pair("MIRK_ALLOWED_ROOTS", "/srv"),
            pair("HTTPS_PROXY", "http://proxy:3128"),
            pair("HOME", "/home/ali"),
        ];
        let now = |name: &str| match name {
            "PATH" => Some("/usr/local/bin:/usr/bin".to_string()),
            "MIRK_ALLOWED_ROOTS" => Some("/srv:/data/web".to_string()),
            "HTTPS_PROXY" => Some(String::new()),
            "http_proxy" => Some("http://ali:secret@proxy:3128/".to_string()),
            _ => None,
        };
        let (made, left_out) = settings(now, &before);
        assert_eq!(
            made,
            [
                pair("PATH", "/usr/local/bin:/usr/bin:/home/ali/.nvm/bin"),
                pair("MIRK_ALLOWED_ROOTS", "/srv:/data/web"),
                pair("MIRK_DB_PATH", "/data/mirk.db"),
            ]
        );
        assert_eq!(left_out, ["http_proxy"]);

        assert!(!holds_password("NO_PROXY", "localhost,.example.com"));
        assert!(!holds_password("HTTPS_PROXY", "http://proxy:3128/a@b"));
        assert!(holds_password("ALL_PROXY", "ali:secret@proxy:1080"));
        assert!(!holds_password("PATH", "/opt/a@b/bin"));
    }

    #[test]
    fn the_chats_of_the_service_are_told_from_others() {
        let usual = Path::new("/home/ali/.mirk/mirk.db");
        let with = |settings: &[(String, String)]| {
            let program = Path::new("/usr/local/bin/mirk");
            unit_file(program, at("127.0.0.1:7430"), settings, false).unwrap()
        };
        let plain = with(&[]);
        assert!(has_same_chats(&plain, None, usual));
        assert!(has_same_chats(&plain, Some(usual), usual));
        assert!(!has_same_chats(
            &plain,
            Some(Path::new("/data/m.db")),
            usual
        ));
        let moved = with(&[("MIRK_DB_PATH".into(), "/data/m.db".into())]);
        assert!(has_same_chats(&moved, Some(Path::new("/data/m.db")), usual));
        assert!(!has_same_chats(&moved, None, usual));
    }

    #[test]
    fn the_address_is_found_again() {
        for address in ["127.0.0.1:7420", "127.0.0.1:9000", "[::1]:7420"] {
            // The name of a folder does not count as the address.
            let program = Path::new("/home/a --bind 127.0.0.1:1/mirk");
            let text = unit_file(program, at(address), &[], false).unwrap();
            assert_eq!(address_in(&text), Some(at(address)));
        }
        assert_eq!(address_in("[Service]\nExecStart=/bin/true\n"), None);
        assert_eq!(address_in(""), None);
    }

    #[test]
    fn who_asks_and_how_it_goes_is_read_from_the_system() {
        let status = "Name:\tmirk\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(effective_uid(status), Some(0));
        assert_eq!(effective_uid("Name:\tmirk\n"), None);

        assert!(has_ended("ActiveState=activating\nSubState=auto-restart\n"));
        assert!(has_ended("ActiveState=failed\nSubState=failed\n"));
        assert!(!has_ended("ActiveState=activating\nSubState=start\n"));
        assert!(!has_ended("ActiveState=active\nSubState=running\n"));
    }

    #[test]
    fn it_says_how_to_open_mirk_from_another_computer() {
        let over_ssh = |name: &str| match name {
            "USER" => Some("ali".to_string()),
            "SSH_CONNECTION" => Some("198.51.100.7 50122 203.0.113.5 22".to_string()),
            _ => None,
        };
        assert!(is_elsewhere(over_ssh));
        let text = from_elsewhere(at("127.0.0.1:7420"), over_ssh);
        assert!(text.contains(" ssh -L 7421:127.0.0.1:7420 ali@203.0.113.5\n"));
        assert!(text.contains("http://localhost:7421\n"), "{text}");

        let other_port = |name: &str| match name {
            "SSH_CONNECTION" => Some("2001:db8::7 50122 2001:db8::5 2222".to_string()),
            name => over_ssh(name),
        };
        let text = from_elsewhere(at("[::1]:9000"), other_port);
        assert!(
            text.contains(" ssh -p 2222 -L 9001:[::1]:9000 ali@2001:db8::5\n"),
            "{text}"
        );

        // Through sudo, and in a cloud: the name of the person, and not the address inside.
        let in_cloud = |name: &str| match name {
            "SUDO_USER" => Some("ubuntu".to_string()),
            "USER" => Some("root".to_string()),
            "SSH_CONNECTION" => Some("198.51.100.7 50122 172.31.5.6 2222".to_string()),
            _ => None,
        };
        let text = from_elsewhere(at("127.0.0.1:7420"), in_cloud);
        assert!(
            text.contains(" ssh -L 7421:127.0.0.1:7420 ubuntu@<this-server>\n"),
            "{text}"
        );
        // Both at home: the address inside is the right one.
        let at_home = |name: &str| match name {
            "SSH_CONNECTION" => Some("192.168.1.20 50122 192.168.1.5 22".to_string()),
            name => over_ssh(name),
        };
        assert!(from_elsewhere(at("127.0.0.1:7420"), at_home).contains(" ali@192.168.1.5\n"));
        for inside in [
            "10.1.2.3",
            "100.100.1.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
        ] {
            assert!(is_private(inside), "{inside}");
        }
        for outside in ["5.6.7.8", "100.128.0.1", "172.32.0.1", "2001:db8::1", "x"] {
            assert!(!is_private(outside), "{outside}");
        }

        let text = from_elsewhere(at("127.0.0.1:65535"), |_| None);
        assert!(text.contains(" ssh -L 7421:127.0.0.1:65535 you@<this-server>\n"));
    }

    #[test]
    fn a_computer_without_a_screen_is_told_apart() {
        let only = |which: &'static str| move |name: &str| (name == which).then(|| ":0".into());
        for which in ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME"] {
            assert!(has_screen(only(which)) && !is_elsewhere(only(which)));
        }
        let is_linux = cfg!(target_os = "linux");
        assert_eq!(has_screen(only("LANG")), !is_linux);
        assert_eq!(is_elsewhere(only("LANG")), is_linux);
    }
}
