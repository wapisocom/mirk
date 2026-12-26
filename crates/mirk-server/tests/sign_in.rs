//! Signing in to another computer, with the real ssh program of this computer and a small ssh server
//! (`support/ssh_server.mjs`). Without ssh, node or a shell nothing is tested.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use mirk_bridge::ProviderId;
use reqwest::Method;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tools_app::{claude, codex, App};

const PASSWORD: &str = "correct horse 'battery' $1";
const CANNOT_CONNECT: u16 = 502;

fn program(name: &str) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let folders = std::env::var_os("PATH")?;
    let mut programs = std::env::split_paths(&folders).map(|folder| folder.join(&name));
    programs.find(|program| program.is_file())
}

fn shell() -> Option<PathBuf> {
    let place = match cfg!(windows) {
        true => r"C:\Program Files\Git\usr\bin\sh.exe",
        false => "/bin/sh",
    };
    Some(PathBuf::from(place)).filter(|place| place.is_file())
}

fn ssh() -> Option<PathBuf> {
    if let Some(program) = std::env::var_os("MIRK_TEST_SSH") {
        return Some(program.into());
    }
    // The one that a Mirk started from the desktop finds.
    let windows = PathBuf::from(r"C:\Windows\System32\OpenSSH\ssh.exe");
    if cfg!(windows) && windows.is_file() {
        return Some(windows);
    }
    program("ssh")
}

/// A computer with an ssh server and a home folder of its own.
struct Far {
    name: &'static str,
    home: PathBuf,
    settings: PathBuf,
    now: Value,
    server: Child,
    port: u16,
}

impl Far {
    fn new(app: &App, name: &'static str, change: Value) -> Self {
        let place = app.root.join(name);
        let home = place.join("home");
        let bin = place.join("bin");
        for (path, text) in [
            (
                home.join(".local/bin/claude"),
                "#!/bin/sh\necho '2.1.400 (Claude Code)'\n",
            ),
            // The shell of Git for Windows does not say "Linux".
            (bin.join("uname"), "#!/bin/sh\necho Linux\n"),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let run = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(&path, run).unwrap();
            }
        }
        let shell = shell().unwrap();
        let path = [bin, shell.parent().unwrap().to_path_buf()];
        let settings = place.join("settings.json");
        let mut far = Self {
            name,
            home: home.clone(),
            settings: settings.clone(),
            now: json!({
                "methods": ["publickey", "password"], "user": "root", "password": PASSWORD,
                "home": home, "shell": shell, "log": place.join("log"),
                "path": std::env::join_paths(path).unwrap().to_str().unwrap(),
            }),
            server: {
                std::fs::write(&settings, "{}").unwrap();
                Command::new(program("node").unwrap())
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/support/ssh_server.mjs"
                    ))
                    .arg(&settings)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            },
            port: 0,
        };
        let mut line = String::new();
        let said = far.server.stdout.take().unwrap();
        BufReader::new(said).read_line(&mut line).unwrap();
        far.port = line.trim().parse().unwrap();
        far.change(change);
        far
    }

    fn change(&mut self, change: Value) {
        for (name, value) in change.as_object().unwrap() {
            self.now[name] = value.clone();
        }
        std::fs::write(&self.settings, self.now.to_string()).unwrap();
    }

    fn host(&self) -> String {
        format!("root@{}", self.name)
    }

    fn keys(&self) -> String {
        std::fs::read_to_string(self.home.join(".ssh/authorized_keys")).unwrap_or_default()
    }

    /// The attempts to sign in since the last look.
    fn attempts(&self) -> Vec<String> {
        let log = self.now["log"].as_str().unwrap();
        let text = std::fs::read_to_string(log).unwrap_or_default();
        std::fs::write(log, "").unwrap();
        text.lines().map(str::to_string).collect()
    }
}

impl Drop for Far {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

/// Mirk with ssh settings of its own: nothing of the person's is read or changed.
async fn start() -> Option<App> {
    let (Some(ssh), Some(_), Some(_)) = (ssh(), program("node"), shell()) else {
        eprintln!("ssh, node or a shell is missing: nothing is tested");
        return None;
    };
    let app = App::start(claude(&[]), codex(&[]), &[ProviderId::ClaudeCode]).await;
    std::env::set_var("MIRK_SSH_BIN", ssh);
    std::env::set_var("MIRK_SSH_CONFIG", app.root.join("ssh config"));
    if std::env::var_os("MIRK_ASKPASS_BIN").is_none() {
        std::env::set_var("MIRK_ASKPASS_BIN", env!("CARGO_BIN_EXE_mirkd"));
    }
    std::env::remove_var("SSH_AUTH_SOCK");
    Some(app)
}

fn known_hosts(app: &App) -> PathBuf {
    app.root.join("known hosts")
}

fn write_settings(app: &App, computers: &[&Far], more: &str) {
    let quoted = |path: &Path| format!("\"{}\"", path.to_str().unwrap().replace('\\', "/"));
    let mut text: String = computers
        .iter()
        .map(|far| {
            format!(
                "Host {}\n  HostName 127.0.0.1\n  Port {}\n",
                far.name, far.port
            )
        })
        .collect();
    text += &format!(
        "Host *\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile {}\n  IdentityAgent none\n  {}\n",
        quoted(&known_hosts(app)),
        quoted(&app.root.join("none")),
        if more.is_empty() {
            format!("IdentityFile {}", quoted(&app.root.join("no key")))
        } else {
            more.to_string()
        }
    );
    std::fs::write(app.root.join("ssh config"), text).unwrap();
}

async fn connect(app: &App, host: &str) -> (u16, Value) {
    app.call(Method::POST, "/computers", json!({ "host": host }))
        .await
}

/// A sign-in as the page goes through it.
struct Dialog<'a> {
    app: &'a App,
    id: String,
    version: u64,
}

impl<'a> Dialog<'a> {
    async fn begin(app: &'a App, body: Value) -> Dialog<'a> {
        let (status, view) = app.call(Method::POST, "/computer-sign-ins", body).await;
        assert_eq!(status, 201, "{view}");
        let id = view["id"].as_str().unwrap().to_string();
        Dialog {
            app,
            id,
            version: 0,
        }
    }

    async fn next(&mut self) -> Value {
        for _ in 0..4 {
            let path = format!("/computer-sign-ins/{}?after={}", self.id, self.version);
            let view = self.app.get(&path).await;
            let version = view["version"].as_u64().unwrap();
            let is_new = version > self.version;
            self.version = version;
            if is_new && view["state"] != "working" {
                return view;
            }
        }
        panic!("the sign-in stands still");
    }

    async fn asks(&mut self, kind: &str) -> Value {
        let view = self.next().await;
        assert_eq!(view["kind"], kind, "{view}");
        assert_eq!(view["state"], "asking", "{view}");
        view
    }

    async fn answer(&self, question: &Value, answer: &str) {
        let body = json!({ "question": question["question"], "answer": answer });
        let path = format!("/computer-sign-ins/{}", self.id);
        let (status, body) = self.app.call(Method::POST, &path, body).await;
        assert_eq!(status, 204, "{body}");
    }

    async fn says(&mut self, kind: &str, answer: &str) -> Value {
        let question = self.asks(kind).await;
        self.answer(&question, answer).await;
        question
    }

    async fn is_done(&mut self) {
        let view = self.next().await;
        assert_eq!(view["state"], "done", "{view}");
    }

    async fn fails(&mut self, kind: &str) -> Value {
        let view = self.next().await;
        assert_eq!(view["state"], "failed", "{view}");
        assert_eq!(view["kind"], kind, "{view}");
        view
    }
}

/// A key of the person.
fn make_key(app: &App, name: &str, passphrase: &str) -> PathBuf {
    let key = app.root.join(name);
    let keygen = ssh()
        .unwrap()
        .with_file_name(format!("ssh-keygen{}", std::env::consts::EXE_SUFFIX));
    let mut keygen = Command::new(keygen);
    keygen.args(["-q", "-t", "ed25519", "-N", passphrase, "-C", "own", "-f"]);
    let made = keygen.arg(&key).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    key
}

fn identity(key: &Path) -> String {
    let key = key.to_str().unwrap().replace('\\', "/");
    format!("IdentityFile \"{key}\"")
}

fn message(view: &Value) -> &str {
    view["message"].as_str().unwrap()
}

#[tokio::test]
async fn a_computer_with_a_password_is_connected_for_good() {
    let Some(app) = start().await else { return };
    let far = Far::new(&app, "devbox", json!({}));
    let old = "ssh-ed25519 AAAAold somebody";
    std::fs::create_dir_all(far.home.join(".ssh")).unwrap();
    // Without a line break at its end.
    std::fs::write(far.home.join(".ssh/authorized_keys"), old).unwrap();
    write_settings(&app, &[&far], "");
    let host = far.host();

    let (status, answer) = connect(&app, &format!("ssh {host}")).await;
    assert_eq!(status, CANNOT_CONNECT, "{answer}");
    assert_eq!(answer["needs_sign_in"], true, "{answer}");

    let mut dialog = Dialog::begin(&app, json!({ "host": host })).await;
    let trust = dialog.says("trust", "yes").await;
    let fingerprint = trust["fingerprint"].as_str().unwrap();
    assert!(fingerprint.starts_with("SHA256:"), "{trust}");
    let first = dialog.says("password", "wrong").await;
    assert_eq!(first["again"], false);
    let second = dialog.says("password", PASSWORD).await;
    assert_eq!(second["again"], true);
    dialog.is_done().await;
    assert_eq!(
        far.attempts(),
        ["wrong password", "in password", "in publickey"]
    );

    let keys = far.keys();
    let lines: Vec<&str> = keys.lines().collect();
    assert_eq!((lines.len(), lines[0]), (2, old), "{keys}");
    assert!(lines[1].starts_with("no-port-forwarding,"), "{keys}");

    let (status, computer) = connect(&app, &host).await;
    assert_eq!(status, 201, "{computer}");
    assert_eq!(computer["tools"][0]["installed"], true, "{computer}");
    let attempts = far.attempts();
    assert!(
        attempts.iter().all(|how| how == "in publickey"),
        "{attempts:?}"
    );

    // Nothing of the password stays anywhere.
    let mut folders = vec![app.root.join("home")];
    while let Some(folder) = folders.pop() {
        for file in std::fs::read_dir(folder).unwrap() {
            let path = file.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if let Ok(text) = std::fs::read(&path) {
                let text = String::from_utf8_lossy(&text);
                assert!(!text.contains("correct horse"), "{}", path.display());
            }
        }
    }

    // The key goes as well, and only that one.
    let path = format!("/computers/{host}");
    let (status, _) = app.call(Method::DELETE, &path, json!({})).await;
    assert_eq!(status, 204);
    for _ in 0..100 {
        if far.keys().lines().count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(far.keys().trim_end(), old);
}

#[tokio::test]
async fn a_computer_that_takes_only_keys_gets_mirks_key_by_hand() {
    let Some(app) = start().await else { return };
    let mut far = Far::new(&app, "keysonly", json!({ "methods": ["publickey"] }));
    write_settings(&app, &[&far], "");
    let host = far.host();
    let mut dialog = Dialog::begin(&app, json!({ "host": host })).await;
    dialog.says("trust", "yes").await;
    let failed = dialog.fails("refused").await;
    assert!(message(&failed).contains("only keys"), "{failed}");

    // The person runs the command there.
    let command = failed["command"].as_str().unwrap();
    let command = command.replace("~/", "\"$HOME\"/");
    let mut shell = Command::new(shell().unwrap());
    shell.args(["-c", &command]).env("HOME", &far.home);
    shell.env("PATH", far.now["path"].as_str().unwrap());
    let ran = shell.output().unwrap();
    assert!(ran.status.success(), "{ran:?}");

    let mut dialog = Dialog::begin(&app, json!({ "host": host })).await;
    dialog.is_done().await;
    let (status, computer) = connect(&app, &host).await;
    assert_eq!(status, 201, "{computer}");

    // The server was set up anew: another key of its own, but the same home folder.
    far.change(json!({ "key": "two" }));
    let path = format!("/computers/{host}/check");
    let (_, computer) = app.call(Method::POST, &path, json!({})).await;
    assert_eq!(computer["needs_sign_in"], true, "{computer}");
    let mut dialog = Dialog::begin(&app, json!({ "host": host })).await;
    let failed = dialog.fails("changed").await;
    assert_eq!(failed["can_replace"], true, "{failed}");
    let new_key = failed["fingerprint"].clone();
    assert!(new_key.is_string(), "{failed}");
    let body = json!({ "host": host, "replaces": dialog.id });
    let mut dialog = Dialog::begin(&app, body).await;
    let trust = dialog.says("trust", "yes").await;
    assert_eq!(trust["fingerprint"], new_key);
    dialog.is_done().await;
    let (_, computer) = app.call(Method::POST, &path, json!({})).await;
    assert_eq!(computer["state"], "ready", "{computer}");

    // Somebody took the key away. Mirk notices it once, and does not try it again by itself.
    std::fs::write(far.home.join(".ssh/authorized_keys"), "").unwrap();
    far.attempts();
    let folders = format!("/computers/{host}/folders");
    for _ in 0..4 {
        let (status, why) = app.call(Method::GET, &folders, json!({})).await;
        assert_eq!(status, CANNOT_CONNECT, "{why}");
        assert!(
            why["error"].as_str().unwrap().contains("sign in to it"),
            "{why}"
        );
    }
    assert_eq!(far.attempts(), ["wrong publickey"]);
    // The card of the computer says it as well.
    let list = app.get("/computers").await;
    let card = &list["computers"][0];
    assert_eq!(
        (&card["state"], &card["needs_sign_in"]),
        (&json!("error"), &json!(true)),
        "{list}"
    );
}

#[tokio::test]
async fn others_between_mirk_and_the_password_are_told_apart() {
    let Some(app) = start().await else { return };
    let gate = Far::new(&app, "gate", json!({ "password": "of the gate" }));
    let inner = Far::new(&app, "inner", json!({}));
    let deep = Far::new(&app, "deep", json!({}));
    let strict = Far::new(&app, "strict", json!({ "most_tries": 3 }));
    let key = make_key(&app, "open key", "");
    let add_key = |far: &Far, key: &Path| {
        std::fs::create_dir_all(far.home.join(".ssh")).unwrap();
        let keys = far.home.join(".ssh/authorized_keys");
        std::fs::copy(key.with_extension("pub"), keys).unwrap();
    };
    // The ssh that ProxyJump starts gets the name of this file without quotes.
    let settings = app.root.join("settings");
    std::env::set_var("MIRK_SSH_CONFIG", &settings);
    let jump = |more: &str| {
        write_settings(&app, &[&gate], more);
        let text = std::fs::read_to_string(app.root.join("ssh config")).unwrap();
        let behind = [&inner, &deep].map(|far| {
            format!(
                "Host {0}\n  HostName {0}.test\n  Port {1}\n  ProxyJump root@gate\n",
                far.name, far.port
            )
        });
        std::fs::write(&settings, behind.concat() + &text).unwrap();
    };
    jump("");

    let mut dialog = Dialog::begin(&app, json!({ "host": inner.host() })).await;
    let first = dialog.says("trust", "yes").await;
    let password = dialog.says("password", "of the gate").await;
    assert_eq!(password["from"], "root@127.0.0.1", "{password}");
    let second = dialog.says("trust", "yes").await;
    assert_ne!(first["from"], second["from"]);
    let password = dialog.says("password", PASSWORD).await;
    assert_eq!(password["from"], "root@inner.test", "{password}");
    assert_eq!(password["again"], false, "{password}");
    // Mirk cannot answer the gate each time.
    let failed = dialog.fails("other").await;
    let at_the_gate = "root@127.0.0.1 asks for a password";
    assert!(message(&failed).contains(at_the_gate), "{failed}");
    // Now the computer behind it knows Mirk's key, and only the gate asks.
    let mut dialog = Dialog::begin(&app, json!({ "host": inner.host() })).await;
    dialog.says("password", "of the gate").await;
    let failed = dialog.fails("other").await;
    assert!(message(&failed).contains(at_the_gate), "{failed}");

    // One key with a passphrase for both: each ssh asks for it, and the first answer was right.
    let locked = make_key(&app, "locked key", "open it");
    add_key(&gate, &locked);
    add_key(&deep, &locked);
    jump(&identity(&locked));
    let mut dialog = Dialog::begin(&app, json!({ "host": deep.host() })).await;
    dialog.says("passphrase", "open it").await;
    dialog.says("trust", "yes").await;
    let question = dialog.says("passphrase", "open it").await;
    assert_eq!(question["again"], false, "{question}");
    let failed = dialog.fails("other").await;
    assert!(message(&failed).contains(at_the_gate), "{failed}");

    // With a key for the gate it works.
    add_key(&gate, &key);
    jump(&identity(&key));
    let mut dialog = Dialog::begin(&app, json!({ "host": inner.host() })).await;
    dialog.is_done().await;
    let (status, computer) = connect(&app, &inner.host()).await;
    assert_eq!(status, 201, "{computer}");

    // So many keys that the server hangs up before the password has its turn.
    let keys: Vec<String> = (0..4)
        .map(|n| identity(&make_key(&app, &format!("key {n}"), "")))
        .collect();
    write_settings(&app, &[&strict], &keys.join("\n  "));
    std::env::set_var("MIRK_SSH_CONFIG", app.root.join("ssh config"));
    let mut dialog = Dialog::begin(&app, json!({ "host": strict.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.says("password", PASSWORD).await;
    dialog.is_done().await;
}

#[tokio::test]
async fn every_question_of_ssh_can_be_answered() {
    let Some(app) = start().await else { return };
    // Its shell prints a title for the window, and something that is no text.
    let code = json!({
        "methods": ["publickey", "keyboard-interactive"], "code": "123456",
        "greeting": "Caf\\351\\n\\033]0;server\\007",
    });
    let code = Far::new(&app, "withcode", code);
    let mut locked = Far::new(&app, "passphrase", json!({ "methods": ["publickey"] }));
    let no_keys = Far::new(&app, "nokeys", json!({ "methods": ["password"] }));
    let no_shell = Far::new(&app, "noshell", json!({ "refuse_commands": true }));
    write_settings(&app, &[&code, &locked, &no_keys, &no_shell], "");

    let mut dialog = Dialog::begin(&app, json!({ "host": code.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.says("password", PASSWORD).await;
    let question = dialog.says("other", "123456").await;
    assert!(
        question["text"]
            .as_str()
            .unwrap()
            .contains("Verification code"),
        "{question}"
    );
    dialog.is_done().await;

    let mut dialog = Dialog::begin(&app, json!({ "host": no_keys.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.says("password", PASSWORD).await;
    let failed = dialog.fails("refused").await;
    assert!(message(&failed).contains("password was right"), "{failed}");

    // The settings of the person say "only a password", from the time before Mirk had a key there.
    let old = Far::new(&app, "old", json!({}));
    let only_password =
        "PubkeyAuthentication no\n  PreferredAuthentications password,keyboard-interactive";
    write_settings(&app, &[&old], only_password);
    let mut dialog = Dialog::begin(&app, json!({ "host": old.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.says("password", PASSWORD).await;
    dialog.is_done().await;
    let (status, computer) = connect(&app, &old.host()).await;
    assert_eq!(status, 201, "{computer}");
    write_settings(&app, &[&code, &locked, &no_keys, &no_shell], "");

    let mut dialog = Dialog::begin(&app, json!({ "host": no_shell.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.says("password", PASSWORD).await;
    let failed = dialog.fails("other").await;
    assert!(message(&failed).contains("Linux and macOS"), "{failed}");

    // A key of the person that has a passphrase.
    let key = make_key(&app, "own key", "open it");
    let line = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    std::fs::create_dir_all(locked.home.join(".ssh")).unwrap();
    std::fs::write(locked.home.join(".ssh/authorized_keys"), line).unwrap();
    write_settings(&app, &[&locked], &identity(&key));
    let mut dialog = Dialog::begin(&app, json!({ "host": locked.host() })).await;
    dialog.says("trust", "yes").await;
    dialog.asks("passphrase").await;
    // Closed here. Mirk then has a key of its own already, which the computer does not know yet.
    let path = format!("/computer-sign-ins/{}", dialog.id);
    assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 204);
    let mut dialog = Dialog::begin(&app, json!({ "host": locked.host() })).await;
    dialog.says("passphrase", "wrong").await;
    let question = dialog.says("passphrase", "open it").await;
    assert_eq!(question["again"], true);
    dialog.is_done().await;
    assert_eq!(locked.keys().lines().count(), 2);
    let (status, computer) = connect(&app, &locked.host()).await;
    assert_eq!(status, 201, "{computer}");

    // A computer that needs no secret gets no key.
    locked.change(json!({ "home": code.home }));
    let known = std::fs::read_to_string(known_hosts(&app)).unwrap();
    assert!(known.lines().count() >= 4, "{known}");
}

#[tokio::test]
async fn a_sign_in_can_end_at_any_time() {
    let Some(app) = start().await else { return };
    let far = Far::new(&app, "devbox", json!({ "drop_after": 1 }));
    let silent = Far::new(&app, "silent", json!({ "silent": true }));
    let mut away = Far::new(&app, "away", json!({}));
    away.server.kill().unwrap();
    away.server.wait().unwrap();
    write_settings(&app, &[&far, &silent, &away], "");

    let quiet = async {
        let (status, why) = connect(&app, &silent.host()).await;
        assert_eq!(status, CANNOT_CONNECT, "{why}");
        assert_eq!(why["needs_sign_in"], false, "{why}");
        assert!(
            why["error"].as_str().unwrap().contains("does not answer"),
            "{why}"
        );
    };
    let others = async {
        let (status, why) = connect(&app, &away.host()).await;
        assert_eq!(
            (status, &why["needs_sign_in"]),
            (CANNOT_CONNECT, &json!(false))
        );
        assert!(
            why["error"].as_str().unwrap().contains("No ssh server"),
            "{why}"
        );
        let mut dialog = Dialog::begin(&app, json!({ "host": away.host() })).await;
        dialog.fails("other").await;
        let (status, _) = connect(&app, "root@devbox -i key").await;
        assert_eq!(status, 400);

        // The person closes the dialog.
        let mut dialog = Dialog::begin(&app, json!({ "host": far.host() })).await;
        let question = dialog.asks("trust").await;
        let path = format!("/computer-sign-ins/{}", dialog.id);
        assert_eq!(app.call(Method::DELETE, &path, json!({})).await.0, 204);
        let late = json!({ "question": question["question"], "answer": "yes" });
        assert_eq!(app.call(Method::POST, &path, late).await.0, 404);
        assert!(!known_hosts(&app).exists());

        // The server hangs up after a wrong password.
        let mut dialog = Dialog::begin(&app, json!({ "host": far.host() })).await;
        dialog.says("trust", "yes").await;
        let question = dialog.says("password", "wrong").await;
        let late = json!({ "question": question["question"], "answer": "again" });
        let path = format!("/computer-sign-ins/{}", dialog.id);
        assert_eq!(app.call(Method::POST, &path, late).await.0, 409);
        let failed = dialog.fails("other").await;
        assert!(
            message(&failed).contains("ended the connection"),
            "{failed}"
        );

        // A new sign-in takes the place of the open one.
        let mut first = Dialog::begin(&app, json!({ "host": far.host() })).await;
        first.asks("password").await;
        let mut second = Dialog::begin(&app, json!({ "host": far.host() })).await;
        second.says("password", PASSWORD).await;
        second.is_done().await;
        let path = format!("/computer-sign-ins/{}", first.id);
        assert_eq!(app.call(Method::GET, &path, json!({})).await.0, 404);
    };
    tokio::join!(quiet, others);
}
