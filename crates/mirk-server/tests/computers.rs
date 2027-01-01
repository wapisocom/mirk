//! Chats that work on another computer. The connection is played: a shell of this computer runs
//! what Mirk sends through ssh, with a home folder of its own. Without a shell nothing is tested.

#[path = "../../mirk-bridge/tests/support/fake_agent.rs"]
mod fake_agent;
#[path = "support/tools_app.rs"]
mod tools_app;

use fake_agent::FakeAgent;
use mirk_bridge::ProviderId;
use mirk_store::MirkStore;
use reqwest::Method;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tools_app::{claude, claude_with, codex, new_id, says, App};

const HOST: &str = "me@devbox";
const FAR_MODEL: &str = "claude-sonnet-4-6";

fn shell() -> Option<PathBuf> {
    let place = match cfg!(windows) {
        true => r"C:\Program Files\Git\usr\bin\sh.exe",
        false => "/bin/sh",
    };
    Some(PathBuf::from(place)).filter(|place| place.is_file())
}

/// A path as the shell writes it.
fn there(path: &Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    match path.split_once(":/") {
        Some((drive, rest)) => format!("/{}/{rest}", drive.to_lowercase()),
        None => path,
    }
}

/// The folder by its real name: the one for temporary files can be a link (macOS) or a short name
/// such as `RUNNER~1` (Windows), and Mirk shows the real one.
fn real(path: &Path) -> PathBuf {
    let real = std::fs::canonicalize(path).unwrap();
    match real.to_str().unwrap().strip_prefix(r"\\?\") {
        Some(plain) => PathBuf::from(plain),
        None => real,
    }
}

fn write_script(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn git(dir: &Path, args: &[&str]) {
    let mut git = std::process::Command::new("git");
    let own = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let ran = git.current_dir(dir).args(own).args(args).output().unwrap();
    assert!(ran.status.success(), "git {args:?}: {ran:?}");
}

/// The other computer, with one tool and one project.
struct Far {
    home: PathBuf,
    project: PathBuf,
    claude: FakeAgent,
    ssh: FakeAgent,
}

impl Far {
    /// `work`: what Claude does there in a turn, as shell commands.
    fn new(app: &App, shell: &Path, claude: FakeAgent, work: &str) -> Self {
        let home = app.root.join("far home");
        std::fs::create_dir_all(home.join("api")).unwrap();
        let home = real(&home);
        let project = home.join("api");
        std::fs::write(project.join("app.txt"), "one\n").unwrap();
        git(&project, &["init", "-q"]);
        git(&project, &["add", "."]);
        git(&project, &["commit", "-qm", "first"]);
        let program = claude.program().to_str().unwrap().replace('\\', "/");
        let wrapper = format!(
            "#!/bin/sh\ncase \"$*\" in *--permission-prompt-tool*) {work};; esac\n\
             exec '{program}' \"$@\"\n"
        );
        write_script(&home.join(".local/bin/claude"), &wrapper);
        // The shell of Git for Windows does not say "Linux".
        let bin = app.root.join("far bin");
        write_script(&bin.join("uname"), "#!/bin/sh\necho Linux\n");
        // Before the programs of Windows with the same names, such as `find`.
        let mut path = vec![bin, shell.parent().unwrap().to_path_buf()];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let ssh = FakeAgent::new(&[json!({"run_last": {
            "shell": shell,
            "env": {
                "HOME": there(&home),
                "SHELL": "/bin/sh",
                "PATH": std::env::join_paths(path).unwrap().to_str().unwrap(),
                "MSYS_NO_PATHCONV": "1",
                "MSYS2_ARG_CONV_EXCL": "*",
            },
        }})]);
        std::env::set_var("MIRK_SSH_BIN", ssh.program());
        Self {
            home,
            project,
            claude,
            ssh,
        }
    }

    /// How often Claude was started there for a chat, with its arguments.
    fn turns(&self) -> Vec<fake_agent::Start> {
        let starts = self.claude.starts().into_iter();
        let is_turn =
            |s: &fake_agent::Start| s.args.iter().any(|a| a == "--permission-prompt-tool");
        starts.filter(is_turn).collect()
    }
}

fn turn(session: &str, reply: &str) -> Vec<Value> {
    let text = json!({"type": "text", "text": reply});
    vec![
        json!({"args": ["--permission-prompt-tool"], "once": true}),
        json!({"expect": {"type": "control_request", "request": {"subtype": "initialize"}}}),
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id",
            "response": {"account": {"tokenSource": "claude.ai"}},
        }}}),
        json!({"expect": {"type": "user"}, "as": "message"}),
        json!({"send": {"type": "system", "subtype": "init", "session_id": session}}),
        json!({"send": {"type": "assistant", "uuid": new_id(), "parent_tool_use_id": null,
            "message": {"content": [text]}}}),
        json!({"send": {
            "type": "result", "subtype": "success", "is_error": false, "result": reply,
            "terminal_reason": "completed", "num_turns": 1,
            "user_message_uuids": ["$message/uuid"],
            "usage": {"input_tokens": 3, "output_tokens": 7},
        }}),
    ]
}

/// Mirk with its own Claude, and a computer whose Claude plays `turns`.
async fn start(turns: &[Vec<Value>], work: &str) -> Option<(App, Far)> {
    let shell = shell()?;
    let verdict = json!({"verdict": "approved", "score": 97, "summary": "Fine.", "issues": []});
    let judge = vec![
        json!({"args": ["-p", "json"]}),
        json!({"read_text": true}),
        json!({"send": {"type": "result", "is_error": false, "result": verdict.to_string()}}),
        json!({"exit": 0}),
    ];
    // The lines of changed files are kept beside it.
    let data = std::env::temp_dir().join(format!("mirk-data-{}", new_id()));
    std::fs::create_dir_all(&data).unwrap();
    let store = MirkStore::open(data.join("mirk.db")).unwrap();
    let on = [ProviderId::ClaudeCode];
    let app = App::start_with(store, claude(&[judge]), codex(&[]), &on).await;
    let parts = [&[says(&["agents"], "[]")], turns].concat();
    let far = Far::new(&app, &shell, claude_with(&[FAR_MODEL], &parts), work);
    let (status, computer) = connect(&app).await;
    assert_eq!(status, 201, "{computer} {:?}", far.claude.starts());
    Some((app, far))
}

async fn connect(app: &App) -> (u16, Value) {
    let body = json!({ "host": HOST });
    app.call(Method::POST, "/computers", body).await
}

async fn far_chat(app: &App, far: &Far) -> String {
    let body = json!({"computer": HOST, "working_dir": there(&far.project)});
    let (status, folder) = app.call(Method::POST, "/folders", body).await;
    assert_eq!(status, 201, "{folder}");
    assert_eq!(folder["computer"], HOST);
    assert_eq!(folder["folder_name"], format!("api · {HOST}"));
    let body = json!({ "folder": folder["folder_name"] });
    let (_, thread) = app.call(Method::POST, "/threads", body).await;
    assert_eq!(thread["computer"], HOST, "{thread}");
    assert_eq!(thread["working_dir"], there(&far.project));
    thread["thread_id"].as_str().unwrap().to_string()
}

fn say(prompt: &str) -> Value {
    json!({"prompt": prompt, "arbiter_mode": "off", "effort_override": "high"})
}

#[tokio::test]
async fn a_chat_works_with_the_tools_of_a_connected_computer() {
    let id = new_id();
    let turns = [turn(&id, "Changed it there."), turn(&id, "Once more.")];
    let work = "echo two >>app.txt; echo new >new.txt";
    let Some((app, far)) = start(&turns, work).await else {
        return;
    };
    let list = app.get("/computers").await;
    let computer = &list["computers"][0];
    assert_eq!(
        (&computer["host"], &computer["state"]),
        (&json!(HOST), &json!("ready"))
    );
    let of = |name: &str| {
        let mut tools = computer["tools"].as_array().unwrap().iter();
        tools.find(|t| t["name"] == name).unwrap().clone()
    };
    let tool = of("Claude Code");
    assert_eq!(
        (&tool["installed"], &tool["signed_in"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(of("Codex")["installed"], false);

    let home = app.get(&format!("/computers/{HOST}/folders")).await;
    assert_eq!(home["path"], there(&far.home));
    assert_eq!(home["folders"], json!(["api"]));

    let chat = far_chat(&app, &far).await;
    let preview = json!({"prompt": "Add a line", "thread_id": chat, "include_models": true});
    let (_, preview) = app.call(Method::POST, "/route/preview", preview).await;
    // What Claude itself names there; the documented models come on top, as on this computer.
    let models = preview["active_models"].as_array().unwrap().iter();
    let named = models.filter(|m| m["source"] == "cli_cache");
    let named: Vec<&Value> = named.map(|m| &m["api_model_id"]).collect();
    assert_eq!(named, [FAR_MODEL]);

    let (status, reply) = app.send(&chat, say("Add a line")).await;
    assert_eq!(status, 200, "{reply}\n{:?}", far.claude.off_script());
    let answer = reply["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(answer["content"], "Changed it there.");
    let diff = answer["code_diff"].to_string();
    assert!(
        diff.contains("app.txt") && diff.contains("+two"),
        "{answer}"
    );
    assert!(diff.contains("new.txt"), "{answer}");

    let list = app.get(&format!("/threads/{chat}/changes")).await;
    let told = |list: &Value| -> Vec<String> {
        let files = list["files"].as_array().unwrap().iter();
        let name = |file: &Value| {
            let word = |field: &str| file[field].as_str().unwrap().to_string();
            let numbers = (&file["additions"], &file["deletions"]);
            format!(
                "{} {} +{} -{}",
                word("kind"),
                word("path"),
                numbers.0,
                numbers.1
            )
        };
        files.map(name).collect()
    };
    assert_eq!(told(&list), ["changed app.txt +1 -0", "new new.txt +1 -0"]);
    assert_eq!(list["sight"], "all");

    // The Judge of this computer gets to see what was changed there.
    let mut again = say("Add another line");
    again["arbiter_mode"] = json!("always");
    let (_, reply) = app.send(&chat, again).await;
    let answer = reply["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(answer["content"], "Once more.");
    let verdict = &answer["arbiter"];
    assert!(
        verdict["judge_model_slug"]
            .as_str()
            .unwrap()
            .contains("opus-4-8"),
        "{verdict}"
    );
    let shown = app.claude.texts();
    assert!(shown.len() == 1 && shown[0].contains("+two"), "{shown:?}");
    let starts = far.turns();
    assert_eq!(starts.len(), 2);
    let project = std::fs::canonicalize(&far.project).unwrap();
    assert_eq!(std::fs::canonicalize(&starts[0].cwd).unwrap(), project);
    assert!(
        starts[1].args.contains(&id),
        "it goes on there: {:?}",
        starts[1].args
    );
    let here = app.claude.starts().into_iter();
    let here = here.filter(|s| s.args.iter().any(|a| a == "--permission-prompt-tool"));
    assert_eq!(here.count(), 0, "nothing of it runs on this computer");
    for start in far.ssh.starts() {
        let has = |word: &str| start.args.iter().any(|a| a == word);
        assert!(has("BatchMode=yes") && has(HOST), "{:?}", start.args);
    }
}

/// The changes of the only answer of a chat there, in which Claude did `work`, and how much
/// of them Mirk has seen.
async fn changes_after(prepare: impl Fn(&Path), work: &str) -> Option<(Vec<String>, Value)> {
    let id = new_id();
    let (app, far) = start(&[turn(&id, "Done.")], work).await?;
    prepare(&far.project);
    let chat = far_chat(&app, &far).await;
    let (status, reply) = app.send(&chat, say("Go")).await;
    assert_eq!(status, 200, "{reply}\n{:?}", far.claude.off_script());
    let list = app.get(&format!("/threads/{chat}/changes")).await;
    assert!(!list["notes"].to_string().contains("are gone"), "{list}");
    let files = list["files"].as_array().unwrap().iter();
    let files = files.map(|file| {
        let word = |field: &str| file[field].as_str().unwrap();
        format!("{} {} +{}", word("kind"), word("path"), file["additions"])
    });
    Some((files.collect(), list["sight"].clone()))
}

const COMMIT: &str = "git -c user.name=t -c user.email=t@example.com commit -qam x";

#[tokio::test]
async fn work_that_is_committed_there_is_seen() {
    let work =
        format!("echo two >>app.txt; echo new >new.txt; git add .; {COMMIT}; echo three >>app.txt");
    let Some((files, sight)) = changes_after(|_| {}, &work).await else {
        return;
    };
    assert_eq!(files, ["changed app.txt +2", "new new.txt +1"]);
    assert_eq!(sight, "all");
}

#[tokio::test]
async fn what_the_person_loses_there_is_named() {
    let prepare = |project: &Path| {
        std::fs::write(project.join("app.txt"), "one\nmine\n").unwrap();
        std::fs::write(project.join("notes.txt"), "mine\n").unwrap();
    };
    let work = "git checkout -q -- .; rm notes.txt";
    let Some((files, sight)) = changes_after(prepare, work).await else {
        return;
    };
    assert_eq!(files, ["changed app.txt +null", "deleted notes.txt +null"]);
    assert_eq!(sight, "all");
}

/// So that a file is older than the turn by a clock that counts seconds.
fn wait_a_second() {
    std::thread::sleep(std::time::Duration::from_millis(1_100));
}

#[tokio::test]
async fn a_file_that_git_only_forgets_there_is_not_called_deleted() {
    let cases = [
        ("git rm -q --cached app.txt", vec![]),
        (
            "git rm -q --cached app.txt; echo app.txt >.gitignore",
            vec!["new .gitignore +1"],
        ),
        (
            "git rm -q --cached app.txt; echo two >>app.txt",
            vec!["changed app.txt +1"],
        ),
    ];
    for (work, expected) in cases {
        let Some((files, sight)) = changes_after(|_| wait_a_second(), work).await else {
            return;
        };
        assert_eq!(files, expected, "{work}");
        assert_eq!(sight, "all", "{work}");
    }
}

#[tokio::test]
async fn what_lay_there_before_is_not_called_new_or_deleted() {
    let prepare = |project: &Path| {
        std::fs::write(project.join(".gitignore"), "*.log\n").unwrap();
        git(project, &["add", "."]);
        git(project, &["commit", "-qm", "rules"]);
        std::fs::write(project.join("old.log"), "mine\n").unwrap();
        std::fs::write(project.join("notes.txt"), "mine\n").unwrap();
        let old = project.parent().unwrap().join("old");
        std::fs::create_dir_all(old.join("src")).unwrap();
        std::fs::write(old.join(".gitignore"), "dist/\n").unwrap();
        std::fs::write(old.join("src/main.js"), "one\n").unwrap();
        wait_a_second();
    };
    let commit = format!("git add .; {COMMIT}");
    let cases = [
        // Committing the work of the person changes no file.
        (commit.as_str(), vec![]),
        // With other rules git names a file that it had left out, and leaves one out that it had named.
        ("echo notes.txt >.gitignore", vec!["changed .gitignore +1"]),
        // Its files are as old as they were, but not here.
        (
            "mkdir app; mv ../old/src ../old/.gitignore app",
            vec!["new app/.gitignore +1", "new app/src/main.js +1"],
        ),
    ];
    for (work, expected) in cases {
        let Some((files, sight)) = changes_after(prepare, work).await else {
            return;
        };
        assert_eq!(files, expected, "{work}");
        assert_eq!(sight, "all", "{work}");
    }
}

#[tokio::test]
async fn a_commit_that_is_taken_back_there_is_no_work_of_others() {
    let prepare = |project: &Path| {
        std::fs::write(project.join("app.txt"), "one\ntwo\n").unwrap();
        git(project, &["commit", "-qam", "second"]);
    };
    let cases = [
        ("git reset -q --soft HEAD^", vec![]),
        ("git reset -q --hard HEAD^", vec!["changed app.txt +0"]),
    ];
    for (work, expected) in cases {
        let Some((files, sight)) = changes_after(prepare, work).await else {
            return;
        };
        assert_eq!(files, expected, "{work}");
        assert_eq!(sight, "all", "{work}");
    }
}

#[tokio::test]
async fn large_deleted_files_there_do_not_push_out_the_others() {
    let prepare = |project: &Path| {
        let large: String = (0..60_000).map(|n| format!("line {n}\n")).collect();
        for name in ["lock.txt", "old.txt"] {
            std::fs::write(project.join(name), &large).unwrap();
        }
        std::fs::write(project.join("aa.txt"), large.repeat(5)).unwrap();
        git(project, &["add", "."]);
        git(project, &["commit", "-qm", "large"]);
    };
    let forget = "git rm -q --cached aa.txt; echo aa.txt >.gitignore; echo two >>app.txt";
    let cases = [
        // More than Mirk reads.
        (
            forget,
            vec!["new .gitignore +1", "changed app.txt +1"],
            "partly",
        ),
        (
            "rm lock.txt old.txt",
            vec!["deleted lock.txt +0", "deleted old.txt +0"],
            "all",
        ),
    ];
    for (work, expected, expected_sight) in cases {
        let Some((files, sight)) = changes_after(prepare, work).await else {
            return;
        };
        assert_eq!(files, expected, "{work}");
        assert_eq!(sight, expected_sight, "{work}");
    }
}

#[tokio::test]
async fn a_deleted_file_there_is_named_whatever_else_is_like_it() {
    let prepare = |project: &Path| {
        for folder in ["pkg", "tests"] {
            std::fs::create_dir_all(project.join(folder)).unwrap();
            std::fs::write(project.join(folder).join("__init__.py"), "").unwrap();
        }
    };
    let commit = format!("rm -r tests; git add -A; {COMMIT}");
    let cases = [
        (commit.as_str(), vec!["deleted tests/__init__.py +null"]),
        // Also where capital letters make no other name.
        (
            "git mv app.txt App.txt",
            vec!["new App.txt +1", "deleted app.txt +0"],
        ),
    ];
    for (work, expected) in cases {
        let Some((mut files, sight)) = changes_after(prepare, work).await else {
            return;
        };
        files.sort_by_key(|file| !file.starts_with("new"));
        assert_eq!(files, expected, "{work}");
        assert_eq!(sight, "all", "{work}");
    }
}

#[tokio::test]
async fn a_rebase_there_that_stops_shows_only_the_conflict() {
    let prepare = |project: &Path| {
        let commit = |text: &str| {
            std::fs::write(project.join("app.txt"), text).unwrap();
            git(project, &["add", "."]);
            git(project, &["commit", "-qm", text.trim()]);
        };
        git(project, &["checkout", "-qb", "up"]);
        commit("theirs\n");
        git(project, &["checkout", "-q", "-"]);
        std::fs::write(project.join("mine.txt"), "mine\n").unwrap();
        commit("mine\n");
    };
    let work = "git -c user.name=t -c user.email=t@example.com rebase up >/dev/null 2>&1";
    let Some((files, sight)) = changes_after(prepare, work).await else {
        return;
    };
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].starts_with("changed app.txt"), "{files:?}");
    assert_eq!(sight, "partly");
}

/// Work of others on a branch of its own, from long ago.
fn prepare_theirs(project: &Path) {
    git(project, &["checkout", "-qb", "theirs"]);
    std::fs::write(project.join("theirs.txt"), "theirs\n").unwrap();
    git(project, &["add", "."]);
    let mut commit = std::process::Command::new("git");
    let own = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = commit.current_dir(project).args(own);
    let commit = commit.env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z");
    let ran = commit.args(["commit", "-qm", "theirs"]).status().unwrap();
    assert!(ran.success());
    git(project, &["checkout", "-q", "-"]);
}

#[tokio::test]
async fn a_merge_there_that_is_not_finished_is_not_called_the_agents() {
    let work =
        "git -c user.name=t -c user.email=t@example.com merge -q --no-commit --no-ff theirs; \
                echo two >>app.txt";
    let Some((files, sight)) = changes_after(prepare_theirs, work).await else {
        return;
    };
    assert_eq!(
        (files, sight),
        (vec!["changed app.txt +1".to_string()], json!("partly"))
    );
}

#[tokio::test]
async fn work_of_others_that_comes_in_there_is_not_called_the_agents() {
    let work = "git merge -q theirs; echo two >>app.txt";
    let Some((files, sight)) = changes_after(prepare_theirs, work).await else {
        return;
    };
    assert_eq!(
        (files, sight),
        (vec!["changed app.txt +1".to_string()], json!("partly"))
    );
}

#[tokio::test]
async fn a_session_that_was_begun_there_goes_on_in_mirk() {
    let id = new_id();
    let Some((app, far)) = start(&[turn(&id, "Going on.")], ":").await else {
        return;
    };
    let cwd = there(&far.project);
    let row = |role: &str, text: &str, time: &str| {
        let message = json!({"role": role, "content": text});
        let row = json!({"type": role, "sessionId": id, "uuid": new_id(), "cwd": cwd,
            "timestamp": time, "message": message});
        format!("{row}\n")
    };
    let file = far.home.join(format!(".claude/projects/x/{id}.jsonl"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut text = row("user", "Look at the login", "2026-12-20T10:00:00Z");
    text += &row("assistant", "It is broken.", "2026-12-20T10:00:05Z");
    std::fs::write(&file, &text).unwrap();

    let list = app.get(&format!("/computers/{HOST}/sessions")).await;
    assert_eq!(list["errors"], json!([]));
    let session = &list["sessions"][0];
    assert_eq!(
        (&session["id"], &session["title"]),
        (&json!(id), &json!("Look at the login"))
    );
    let open = || async {
        let path = format!("/computers/{HOST}/sessions/open");
        let (status, body) = app
            .call(
                Method::POST,
                &path,
                json!({"kind": session["kind"], "id": id}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
        body["thread_id"].as_str().unwrap().to_string()
    };
    let chat = open().await;
    assert_eq!(open().await, chat, "one session, one chat");
    let texts = |messages: Vec<(String, String)>| -> Vec<String> {
        messages.into_iter().map(|(_, text)| text).collect()
    };
    let detail = app.get(&format!("/threads/{chat}")).await;
    assert_eq!(detail["thread"]["computer"], HOST);
    assert_eq!(detail["thread"]["folder"], format!("api · {HOST}"));
    let shown = texts(app.messages(&chat).await);
    assert_eq!(shown, ["Look at the login", "It is broken."]);

    // Somebody goes on in a terminal there. A message of Mirk comes after that.
    text += &row("user", "Try a fix", "2026-12-20T11:00:00Z");
    text += &row("assistant", "Fixed.", "2026-12-20T11:00:05Z");
    std::fs::write(&file, &text).unwrap();
    let (status, reply) = app.send(&chat, say("Now add a test")).await;
    assert_eq!(status, 200, "{reply}\n{:?}", far.claude.off_script());
    let shown = texts(app.messages(&chat).await);
    let all = [
        "Look at the login",
        "It is broken.",
        "Try a fix",
        "Fixed.",
        "Now add a test",
        "Going on.",
    ];
    assert_eq!(shown, all);
    assert!(far.turns()[0].args.contains(&id));

    // One whose first message is a picture: longer than the part that is read for the list.
    let picture = new_id();
    let place = file.with_file_name(format!("{picture}.jsonl"));
    let long = json!({"type": "user", "uuid": new_id(), "sessionId": picture,
        "message": {"role": "user", "content": [{"type": "text", "text": "Look at this"},
            {"type": "image", "source": {"data": "A".repeat(40_000)}}]},
        "timestamp": "2026-12-20T11:00:00Z", "cwd": there(&far.project)});
    std::fs::write(&place, format!("{{\"type\":\"mode\"}}\n{long}\n")).unwrap();
    let path = format!("/computers/{HOST}/sessions?refresh=1");
    let list = app.get(&path).await;
    let mut rows = list["sessions"].as_array().unwrap().iter();
    let row = rows.find(|row| row["id"] == json!(picture));
    let row = row.unwrap_or_else(|| panic!("{list}"));
    assert_eq!(row["title"], "Look at this");
    assert_eq!(row["cwd"], json!(there(&far.project)));
}

#[tokio::test]
async fn the_sessions_of_a_connected_computer_are_recognized_in_the_remote_list() {
    let Some(shell) = shell() else {
        return;
    };
    let answer = |response: Value| {
        json!({"send": {"type": "control_response", "response": {
            "subtype": "success", "request_id": "$last/request_id", "response": response}}})
    };
    let listed = ["A", "B", "C"].map(|name| {
        json!({"id": format!("session_{name}"), "title": format!("Listed {name}"),
            "status": "idle", "worker_status": "idle", "environment_kind": "bridge",
            "connection_status": "disconnected", "last_event_at": "2026-12-23T10:00:00Z"})
    });
    let list = vec![
        json!({"args": ["--no-session-persistence"]}),
        json!({"expect": {"request": {"subtype": "initialize"}}}),
        answer(json!({"account": {"email": "a@example.com"}})),
        json!({"expect": {"request": {"subtype": "list_cloud_sessions"}}}),
        answer(json!({"status": "ok", "truncated": false, "sessions": listed})),
    ];
    let app = App::start(claude(&[list]), codex(&[]), &[ProviderId::ClaudeCode]).await;
    let parts = [says(&["agents"], "[]")];
    let far = Far::new(&app, &shell, claude_with(&[FAR_MODEL], &parts), ":");
    let id = new_id();
    let file = far.home.join(format!(".claude/projects/x/{id}.jsonl"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let named = |name: &str| {
        let row = json!({"type": "bridge-session", "sessionId": id,
            "bridgeSessionId": format!("cse_{name}")});
        format!("{row}\n")
    };
    let first = json!({"type": "user", "sessionId": id, "uuid": new_id(),
        "cwd": there(&far.project), "timestamp": "2026-12-20T10:00:00Z",
        "message": {"role": "user", "content": "Look at the login"}});
    let text = format!("{first}\n{}{}", named("A"), named("B"));
    std::fs::write(&file, &text).unwrap();
    // It was connected in an earlier run of Mirk, so nobody has asked it for anything yet.
    app.store.add_computer(HOST).unwrap();

    let rows = || async {
        let tool = app.get("/remote/sessions").await["tools"][0].clone();
        let rows = tool["sessions"].as_array().unwrap().iter();
        let row = |row: &Value| (row["id"].clone(), row["computer"].clone());
        rows.map(row).collect::<Vec<_>>()
    };
    let expected = vec![(json!("A"), json!(HOST)), (json!("C"), Value::Null)];
    let began = std::time::Instant::now();
    while rows().await != expected {
        let is_late = began.elapsed() > tools_app::LIMIT;
        assert!(!is_late, "{:?}\n{}", rows().await, app.what_happened());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let open = json!({"id": "A"});
    let (status, body) = app.call(Method::POST, "/remote/claude/open", open).await;
    assert_eq!(status, 200, "{body}");
    let chat = body["thread_id"].as_str().unwrap();
    // It is opened to other devices once more. The chat keeps the name.
    std::fs::write(&file, text + &named("C")).unwrap();
    app.get(&format!("/computers/{HOST}/sessions?refresh=1"))
        .await;
    let chats = app.store.threads_by_remote_name("claude").unwrap();
    for name in ["A", "B", "C"] {
        assert_eq!(chats[name], [chat], "{name}");
    }
    assert_eq!(rows().await, [(json!("A"), json!(HOST))]);
}

#[tokio::test]
async fn a_computer_that_does_not_answer_is_explained() {
    let app = App::start(claude(&[]), codex(&[]), &[ProviderId::ClaudeCode]).await;
    let ssh = FakeAgent::new(&[
        json!({"stderr": "me@locked: Permission denied (publickey).\n"}),
        json!({"exit": 255}),
    ]);
    std::env::set_var("MIRK_SSH_BIN", ssh.program());
    for bad in ["", "-oProxyCommand=x", "a b", "a/b"] {
        let (status, _) = app
            .call(Method::POST, "/computers", json!({ "host": bad }))
            .await;
        assert_eq!(status, 400, "{bad}");
    }
    assert!(ssh.starts().is_empty());
    // Not the computer of the other tests: Mirk would leave it alone for a while.
    let locked = json!({"host": "me@locked"});
    let (status, body) = app.call(Method::POST, "/computers", locked).await;
    assert_eq!(status, 502);
    assert_eq!(body["needs_sign_in"], true, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("without a password"), "{body}");
    assert_eq!(app.get("/computers").await["computers"], json!([]));
}

#[tokio::test]
async fn a_disconnected_computer_keeps_its_chats_but_does_nothing() {
    let Some((app, far)) = start(&[], ":").await else {
        return;
    };
    let chat = far_chat(&app, &far).await;
    let body = json!({"computer": HOST, "working_dir": "~/.ssh"});
    std::fs::create_dir_all(far.home.join(".ssh")).unwrap();
    let (status, body) = app.call(Method::POST, "/folders", body).await;
    assert_eq!(status, 400, "{body}");

    let terminal = format!("/threads/{chat}/terminal");
    let (status, body) = app.call(Method::GET, &terminal, json!({})).await;
    assert_eq!(
        status, 409,
        "a terminal would be one of this computer: {body}"
    );

    let path = format!("/computers/{HOST}");
    let (status, _) = app.call(Method::DELETE, &path, json!({})).await;
    assert_eq!(status, 204);
    let (status, body) = app.send(&chat, say("Go on")).await;
    assert_eq!(status, 409, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("not connected"),
        "{body}"
    );
    assert!(app.chats().await.contains(&chat));
    assert!(far.turns().is_empty());
}

#[tokio::test]
async fn the_files_of_a_project_there_can_be_named() {
    let Some((app, far)) = start(&[], ":").await else {
        return;
    };
    std::fs::create_dir_all(far.project.join("src/deep")).unwrap();
    std::fs::write(far.project.join("src/deep/new part.rs"), "").unwrap();
    let chat = far_chat(&app, &far).await;
    let files = |place: String, words: &'static str| {
        let app = &app;
        async move {
            let found = app.get(&format!("/files?{place}&q={words}")).await;
            found["files"].clone()
        }
    };
    let new = json!({"path": "src/deep/new part.rs", "is_changed": true});
    assert_eq!(files(format!("thread={chat}"), "part").await, json!([new]));
    let all = files(format!("thread={chat}"), "").await;
    let expected = json!([new, {"path": "app.txt"}, {"path": "src/"}, {"path": "src/deep/"}]);
    assert_eq!(all, expected);

    // One without git.
    let plain = far.home.join("plain");
    for dir in ["notes/2026", "node_modules/x", ".cache"] {
        std::fs::create_dir_all(plain.join(dir)).unwrap();
        std::fs::write(plain.join(dir).join("a.md"), "").unwrap();
    }
    let body = json!({"computer": HOST, "working_dir": there(&plain)});
    let (status, folder) = app.call(Method::POST, "/folders", body).await;
    assert_eq!(status, 201, "{folder}");
    let name = folder["folder_name"].as_str().unwrap().replace(' ', "%20");
    let found = files(format!("folder={name}"), "a.md").await;
    assert_eq!(found, json!([{"path": "notes/2026/a.md"}]));

    std::fs::remove_dir_all(&plain).unwrap();
    let path = format!("/computers/{HOST}");
    app.call(Method::DELETE, &path, json!({})).await;
    let (status, body) = app
        .call(Method::GET, &format!("/files?thread={chat}"), json!({}))
        .await;
    assert_eq!(status, 404, "{body}");
}
