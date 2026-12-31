//! What Mirk needs to know about another computer: which tools it has, whether they are signed in,
//! which models they offer, and what a turn changed in a folder there. Everything is asked with
//! short scripts through [`crate::ssh`]; nothing is installed or left there.

use crate::agents::claude_cloud::bare_id;
use crate::agents::{self, AgentError, AgentKind, SessionInfo, SessionState};
use crate::auth_detect::{self, AuthReport, AuthSource, AuthState};
use crate::model_discovery::{self as models, DiscoveredModel};
use crate::providers::{self, ProviderId, ProviderProbeDetail};
use crate::session_importer::{
    is_run_outside_chats, parse_raw_transcript_payload, redact_sensitive_text, ExternalAgentSource,
};
use crate::ssh::{self, quote, Sections};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

const FIND_LIMIT: Duration = Duration::from_secs(75);
const TOOL_LIMIT: Duration = Duration::from_secs(90);

/// Another computer as it was when it was last asked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundComputer {
    /// "Linux" or "macOS".
    pub os: String,
    pub home: String,
    /// Where the person's own shell looks for programs.
    #[serde(default)]
    pub search_path: String,
    /// Claude Code, Codex and Antigravity, also when they are not there.
    pub tools: Vec<ProviderProbeDetail>,
}

impl FoundComputer {
    pub fn has_tools(&self) -> bool {
        self.tools.iter().any(|tool| tool.report.installed)
    }
}

/// Where tools usually are, for a shell that does not know them. A `*` stands for any version.
const TOOL_FOLDERS: &str = "$HOME/.local/bin:$HOME/.claude/local:$HOME/.npm-global/bin:\
    $HOME/.nvm/versions/node/*/bin:$HOME/.volta/bin:$HOME/.local/share/fnm/aliases/default/bin:\
    $HOME/.asdf/shims:$HOME/.local/share/mise/shims:$HOME/.local/share/pnpm:$HOME/Library/pnpm:\
    $HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/home/linuxbrew/.linuxbrew/bin:/snap/bin";

fn program_name(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Antigravity => "agy",
    }
}

/// Looks for the tools. Many are only in the search path of an interactive shell (nvm, for
/// example), so the person's own shell is asked for it once.
fn find_script(sections: &Sections) -> String {
    let names = AgentKind::ALL.map(program_name).join(" ");
    let mark = sections.mark();
    let functions = sections.functions();
    format!(
        "{functions}\n\
         part os uname -s\n\
         home() ( cd \"$HOME\" && pwd -P )\n\
         part home home\n\
         own() {{ limited 8 \"${{SHELL:-/bin/sh}}\" -lic 'echo {mark}; env'; }}\n\
         F=$(mktemp) && own >\"$F\" 2>/dev/null\n\
         P=$(sed -n '/^{mark}$/,$ s/^PATH=//p' \"$F\" | head -n 1); rm -f \"$F\"\n\
         part search printf %s \"$P\"\n\
         D={TOOL_FOLDERS}\n\
         look() ( IFS=:; for d in $P $PATH $D; do case $d in /mnt/?/*) ;; /*) \
         [ -f \"$d/$1\" ] && [ -x \"$d/$1\" ] && printf %s \"$d/$1\" && exit 0;; esac; done; exit 1 )\n\
         {clean}\n\
         for t in {names}; do\n\
         f=$(look \"$t\") || continue\n\
         part \"path_$t\" printf %s \"$f\"\n\
         ( PATH=\"${{f%/*}}:${{P:+$P:}}$PATH\"; export PATH; part \"version_$t\" limited 15 \"$f\" --version )\n\
         done",
        clean = ssh::clean_variables(),
    )
}

/// `search`: where the person's own shell looks, see [`ssh::search_path`].
fn tool_script(sections: &Sections, kind: AgentKind, path: &str, search: &str) -> String {
    let functions = sections.functions();
    let ask = match kind {
        AgentKind::Claude => format!(
            "part auth limited 20 \"$T\" auth status\n\
             part help limited 15 \"$T\" --help\n\
             F=$(mktemp) && printf '%s\\n' {hello} >\"$F\" && IN=$F\n\
             part models limited 20 \"$T\" -p --input-format stream-json --output-format stream-json \
             --verbose\n\
             IN=/dev/null; rm -f \"$F\"",
            hello = quote(models::CLAUDE_INITIALIZE_REQUEST.trim_end()),
        ),
        AgentKind::Codex => "both() { \"$@\" 2>&1; }\n\
             part auth limited 20 both \"$T\" login status\n\
             part help limited 15 \"$T\" exec --help\n\
             part models limited 25 \"$T\" debug models\n\
             part bundled limited 15 \"$T\" debug models --bundled"
            .to_string(),
        AgentKind::Antigravity => "part auth limited 25 \"$T\" login --status\n\
             part models limited 30 \"$T\" models"
            .to_string(),
    };
    format!(
        "{functions}\n\
         T={}; PATH=\"${{T%/*}}:\"{}\"$PATH\"; NO_BROWSER=true; export PATH NO_BROWSER\n\
         {}\n\
         {ask}",
        quote(path),
        quote(search),
        ssh::clean_variables(),
    )
}

type Parts = HashMap<String, (i32, String)>;

fn text<'a>(parts: &'a Parts, name: &str) -> &'a str {
    parts.get(name).map_or("", |(_, text)| text.trim())
}

/// Connects to `host` and asks for its tools. `prefs`: which providers the person switched off.
pub async fn find_tools(
    host: &str,
    prefs: &HashMap<String, bool>,
) -> Result<FoundComputer, AgentError> {
    let sections = Sections::new();
    let run = ssh::ask(host, find_script(&sections), FIND_LIMIT).await?;
    let parts = sections.read(&run.stdout);
    let os = match text(&parts, "os") {
        "Darwin" => "macOS".to_string(),
        os if os.is_empty()
            || ["MINGW", "MSYS", "CYGWIN"]
                .iter()
                .any(|w| os.starts_with(w)) =>
        {
            return Err(AgentError::Unreachable(format!(
                "{host} answers, but Mirk can only work with Linux and macOS there."
            )))
        }
        os => os.chars().take(40).collect(),
    };
    let home = text(&parts, "home").to_string();
    if !ssh::is_path(&home) {
        return Err(AgentError::Unreachable(format!(
            "{host} does not say where your home folder is."
        )));
    }
    let search_path = text(&parts, "search").to_string();
    ssh::set_search_path(host, &search_path);
    let asked = AgentKind::ALL.map(|kind| {
        let name = program_name(kind);
        let path = text(&parts, &format!("path_{name}")).to_string();
        let version = text(&parts, &format!("version_{name}")).lines().next();
        let version: Option<String> = version.map(|line| line.chars().take(48).collect());
        look_at(host, kind, path, version, prefs)
    });
    let [claude, codex, agy] = asked;
    let (claude, codex, agy) = tokio::join!(claude, codex, agy);
    Ok(FoundComputer {
        os,
        home,
        search_path,
        tools: vec![claude, codex, agy],
    })
}

async fn look_at(
    host: &str,
    kind: AgentKind,
    path: String,
    version: Option<String>,
    prefs: &HashMap<String, bool>,
) -> ProviderProbeDetail {
    let installed = ssh::is_path(&path);
    let program = installed.then(|| ssh::address(host, &path));
    let name = kind.name();
    let unknown = |why: String| AuthReport {
        state: AuthState::NotAuthenticated,
        source: AuthSource::None,
        detail: why,
        needs_setup: false,
    };
    let release = version.as_deref().and_then(models::parse_semver);
    let too_old = kind == AgentKind::Antigravity
        && release.is_none_or(|v| v < auth_detect::ANTIGRAVITY_MIN_VERSION);
    let (auth, found, effort) = if !installed {
        let why = format!("{name} is not installed on {host}.");
        (unknown(why), Vec::new(), false)
    } else if too_old {
        // Such a version may take unknown words for a message to the model.
        let why = format!("{name} on {host} is too old for Mirk. Update it there.");
        (unknown(why), Vec::new(), false)
    } else {
        let sections = Sections::new();
        match ssh::ask(
            host,
            tool_script(&sections, kind, &path, &ssh::search_path(host)),
            TOOL_LIMIT,
        )
        .await
        {
            Ok(run) => read_tool(host, kind, &sections.read(&run.stdout)),
            Err(why) => (unknown(why.to_string()), Vec::new(), false),
        }
    };
    providers::report_of_other_computer(kind, program, version, auth, found, effort, prefs)
}

/// The sign-in, the models, and whether the effort can be chosen.
fn read_tool(
    host: &str,
    kind: AgentKind,
    parts: &Parts,
) -> (AuthReport, Vec<DiscoveredModel>, bool) {
    let name = kind.name();
    let (code, said) = parts
        .get("auth")
        .map_or((None, ""), |(code, said)| (Some(*code), said.trim()));
    let json = |text: &str| {
        text.find('{')
            .map_or(String::new(), |at| text[at..].to_string())
    };
    let auth = match kind {
        AgentKind::Claude => auth_detect::parse_claude_auth_status(&json(said), code == Some(0)),
        AgentKind::Codex => auth_detect::parse_codex_login_status(code, said, ""),
        AgentKind::Antigravity => Some(auth_detect::antigravity_report(code)),
    };
    let mut auth = auth.unwrap_or_else(|| AuthReport {
        state: AuthState::Unknown,
        source: AuthSource::Cli,
        detail: format!("Mirk could not check the sign-in of {name} on {host}."),
        needs_setup: false,
    });
    if auth.state == AuthState::NotAuthenticated {
        // Mirk's own sign-in buttons are for this computer.
        auth.detail =
            format!("{name} is not signed in on {host}. Sign in there, then check again.");
    }
    let help = text(parts, "help");
    let has_flag = |flag: &str| {
        let mut words = help.split_whitespace();
        words.any(|word| word.trim_end_matches(',') == flag)
    };
    match kind {
        AgentKind::Claude => {
            let found = models::parse_claude_initialize_models(text(parts, "models"));
            let found = found.ok().filter(|list| !list.is_empty());
            let found = found.unwrap_or_else(|| models::claude_models_from_help(help));
            (auth, found, has_flag("--effort"))
        }
        AgentKind::Codex => {
            let lists = ["models", "bundled"].into_iter();
            let mut lists = lists.map(|part| models::codex_models_from_output(text(parts, part)));
            let found = lists.find(|list| !list.is_empty()).unwrap_or_default();
            (auth, found, has_flag("--config"))
        }
        AgentKind::Antigravity => {
            let found = models::parse_antigravity_models(text(parts, "models"));
            (auth, found, true)
        }
    }
}

/// What `git` says about a folder there. `None`: it is not in a repository, or there is no git.
#[derive(Debug, Clone, Default)]
pub(crate) struct FolderState {
    pub tracked: String,
    /// `tracked` was too long; its last files are missing.
    pub is_cut: bool,
    /// New files with their size and time. `None` when there are too many.
    pub untracked: Option<HashMap<String, (u64, i64)>>,
}

pub(crate) const GIT: &str =
    "git -c core.fsmonitor=false -c core.quotePath=false --no-optional-locks";
/// Bytes of texts that are asked for at once, well below what is read of one answer.
pub(crate) const MOST_TEXT: u64 = 3_000_000;
const LOOK_LIMIT: Duration = Duration::from_secs(45);

/// Fails when the computer cannot be reached or does not have the folder.
pub(crate) async fn folder_state(
    host: &str,
    folder: &str,
    most_files: usize,
) -> Result<Option<FolderState>, AgentError> {
    let sections = Sections::new();
    let functions = sections.functions();
    let script = format!(
        "{functions}\n\
         cd -- {folder} || return {gone}\n\
         tracked() {{ {GIT} diff --no-color --no-ext-diff --no-textconv --no-renames --unified=3 \
         --src-prefix=a/ --dst-prefix=b/ --submodule=short \
         | head -c {MOST_TEXT}; }}\n\
         part inside {GIT} rev-parse --is-inside-work-tree\n\
         part tracked tracked\n\
         if stat -c %s . >/dev/null 2>&1; then o=-c; f='%F/%s/%Y/%n'; else o=-f; f='%HT/%z/%m/%N'; fi\n\
         new() {{ {GIT} ls-files --others --exclude-standard -z | tr '\\0\\n' '\\n\\001' \
         | head -n {limit} | tr '\\n\\001' '\\0\\n' | LC_ALL=C xargs -0 stat \"$o\" \"$f\" --; }}\n\
         part untracked new",
        folder = quote(folder),
        gone = ssh::NO_FOLDER,
        limit = most_files + 1,
    );
    let run = ssh::ask(host, script, LOOK_LIMIT).await?;
    if run.code == Some(ssh::NO_FOLDER) {
        return Err(AgentError::Unreachable(format!(
            "The project folder does not exist on {host}: {folder}"
        )));
    }
    let mut parts = sections.read(&run.stdout);
    if text(&parts, "inside") != "true" {
        return Ok(None);
    }
    let Some((0, mut tracked)) = parts.remove("tracked") else {
        return Ok(None);
    };
    let is_cut = tracked.len() as u64 >= MOST_TEXT;
    if let Some(last) = tracked.rfind("\ndiff --git ").filter(|_| is_cut) {
        tracked.truncate(last + 1);
    }
    let untracked = parts.remove("untracked").map(|(_, list)| {
        let files = list.lines().filter_map(|line| {
            let mut fields = line.splitn(4, '/');
            let kind = fields.next()?;
            let size = fields.next()?.parse().ok()?;
            let time = fields.next()?.parse().ok()?;
            let is_file = kind.to_ascii_lowercase().starts_with("regular");
            is_file.then_some((fields.next()?.to_string(), (size, time)))
        });
        files.collect::<HashMap<_, _>>()
    });
    Ok(Some(FolderState {
        tracked,
        is_cut,
        untracked: untracked.filter(|files| files.len() <= most_files),
    }))
}

/// The content of small text files in `folder` there; other files are left out.
pub(crate) async fn read_files(
    host: &str,
    folder: &str,
    paths: &[&str],
) -> HashMap<String, String> {
    if paths.is_empty() {
        return HashMap::new();
    }
    let sections = Sections::new();
    let mut script = format!(
        "{}\ncd -- {} || return {}\n",
        sections.functions(),
        quote(folder),
        ssh::NO_FOLDER
    );
    for (number, path) in paths.iter().enumerate() {
        script += &format!("part {number} cat -- {}\n", quote(path));
    }
    let Ok(run) = ssh::ask(host, script, LOOK_LIMIT).await else {
        return HashMap::new();
    };
    let mut parts = sections.read(&run.stdout);
    let files = paths.iter().enumerate().filter_map(|(number, path)| {
        let (code, text) = parts.remove(&number.to_string())?;
        let is_text = code == 0 && !text.contains(['\0', char::REPLACEMENT_CHARACTER]);
        is_text.then(|| (path.to_string(), text))
    });
    files.collect()
}

/// A folder there, for choosing one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FarFolder {
    pub path: String,
    pub parent: Option<String>,
    /// The names of the folders in it, without hidden ones.
    pub folders: Vec<String>,
}

const MOST_FOLDERS: usize = 500;

/// Looks into `path` there, or into the home folder. Links are followed.
pub async fn look_into_folder(host: &str, path: Option<&str>) -> Result<FarFolder, AgentError> {
    let path = path.map(str::trim).filter(|path| !path.is_empty());
    let target = match path {
        None | Some("~") => "\"$HOME\"".to_string(),
        Some(path) => match path.strip_prefix("~/") {
            Some(rest) if ssh::is_path(&format!("/{rest}")) => format!("\"$HOME\"/{}", quote(rest)),
            None if ssh::is_path(path) => quote(path),
            _ => {
                return Err(AgentError::Failed(
                    "Type the whole path of the folder, beginning with / or ~.".to_string(),
                ))
            }
        },
    };
    let sections = Sections::new();
    let script = format!(
        "{}\n\
         cd -- {target} || return {}\n\
         part path pwd -P\n\
         list() {{ for d in */; do [ -d \"$d\" ] && printf '%s\\n' \"${{d%/}}\"; done \
         | head -n {MOST_FOLDERS}; }}\n\
         part folders list",
        sections.functions(),
        ssh::NO_FOLDER,
    );
    let run = ssh::ask(host, script, Duration::from_secs(30)).await?;
    let parts = sections.read(&run.stdout);
    let found = text(&parts, "path");
    if run.code == Some(ssh::NO_FOLDER) || !ssh::is_path(found) {
        return Err(AgentError::Failed(format!(
            "{host} has no such folder, or you may not open it."
        )));
    }
    let parent = found.rsplit_once('/').filter(|_| found != "/");
    let parent = parent.map(|(parent, _)| if parent.is_empty() { "/" } else { parent });
    let folders = text(&parts, "folders").lines();
    let folders = folders.filter(|name| !name.is_empty() && !name.chars().any(char::is_control));
    Ok(FarFolder {
        path: found.to_string(),
        parent: parent.map(str::to_string),
        folders: folders.map(str::to_string).collect(),
    })
}

/// Where Mirk keeps its copy of the transcript of a session there, below `mirror`. It is laid out
/// like the home folder there, so that the copy is found and read like a transcript of this computer.
fn copy_of(kind: AgentKind, mirror: &Path, id: &str) -> PathBuf {
    match kind {
        AgentKind::Claude => mirror.join(format!(".claude/projects/there/{id}.jsonl")),
        AgentKind::Codex => mirror.join(format!(".codex/sessions/rollout-there-{id}.jsonl")),
        AgentKind::Antigravity => mirror.join(format!(
            ".gemini/antigravity-cli/brain/{id}/transcript.jsonl"
        )),
    }
}

const COPY_LIMIT: Duration = Duration::from_secs(20);
/// More is not copied. The import reads less than that.
const MOST_COPIED: u64 = 2 * crate::session_importer::MAX_TRANSCRIPT_BYTES as u64;
/// Exit codes of the script: there is no such transcript, or it is shorter than the copy.
const NO_TRANSCRIPT: i32 = 75;
const WAS_REPLACED: i32 = 76;

/// How much of a transcript is here already.
pub fn copied(kind: AgentKind, id: &str, mirror: &Path) -> u64 {
    if !providers::is_safe_session_id(id) {
        return 0;
    }
    std::fs::metadata(copy_of(kind, mirror, id)).map_or(0, |file| file.len())
}

/// Brings the copy of a transcript up to date: only what was added there is sent. Returns whether
/// there is a transcript. Blocks.
pub fn copy_transcript(
    host: &str,
    kind: AgentKind,
    id: &str,
    mirror: &Path,
) -> Result<bool, AgentError> {
    if !providers::is_safe_session_id(id) {
        return Ok(false);
    }
    let find = match kind {
        AgentKind::Claude => format!("ls -t \"$HOME\"/.claude/projects/*/{id}.jsonl"),
        AgentKind::Codex => format!(
            "find \"$HOME/.codex/sessions\" \"$HOME/.codex/archived_sessions\" -type f \
             -name \"rollout-*-{id}.jsonl\""
        ),
        AgentKind::Antigravity => format!(
            "find \"$HOME\"/.gemini/*/{id} \"$HOME\"/.gemini/*/brain/{id} -type f \
             -name transcript.jsonl"
        ),
    };
    let failed = |err: std::io::Error| AgentError::Failed(err.to_string());
    let copy = copy_of(kind, mirror, id);
    std::fs::create_dir_all(copy.parent().unwrap_or(mirror)).map_err(failed)?;
    let mut options = std::fs::OpenOptions::new();
    let options = options.create(true).write(true).truncate(false);
    let mut file = options.open(&copy).map_err(failed)?;
    for _ in 0..2 {
        let have = file.seek(SeekFrom::End(0)).map_err(failed)?;
        if have >= MOST_COPIED {
            return Err(ssh::too_large(host));
        }
        let sections = Sections::new();
        let mark = sections.mark();
        let script = format!(
            "f=$({find} 2>/dev/null </dev/null | head -n 1); [ -f \"$f\" ] || exit {NO_TRANSCRIPT}\n\
             n=$(wc -c <\"$f\"); [ \"$n\" -ge {have} ] || exit {WAS_REPLACED}\n\
             echo; echo {mark}; exec tail -c +{} \"$f\"",
            have + 1
        );
        match ssh::append_output(
            host,
            &script,
            mark,
            &mut file,
            MOST_COPIED - have,
            COPY_LIMIT,
        )? {
            Some(0) => return Ok(true),
            Some(NO_TRANSCRIPT) => {
                drop(file);
                if have == 0 {
                    let _ = std::fs::remove_file(&copy);
                }
                return Ok(have > 0);
            }
            Some(WAS_REPLACED) => file.set_len(0).map_err(failed)?,
            _ => break,
        }
    }
    Err(AgentError::Unreachable(format!(
        "{host} could not read this session."
    )))
}

/// Removes the copy of a transcript. Nothing happens there.
pub fn remove_copy(kind: AgentKind, id: &str, mirror: &Path) {
    if providers::is_safe_session_id(id) {
        let _ = std::fs::remove_file(copy_of(kind, mirror, id));
    }
}

/// A session there, with the names under which claude.ai lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FarSession {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub names: Vec<String>,
}

/// So many of Claude's transcripts are offered, the newest first.
const MOST_TRANSCRIPTS: usize = 60;
/// Enough for the folder and the first message.
const BEGINNING: usize = 24 * 1024;

/// The sessions of an installed tool there. `program`: its address. An id becomes part of commands
/// and file names here, so one that could be more than a name is left out.
pub async fn sessions_there(
    host: &str,
    kind: AgentKind,
    program: &Path,
) -> Result<Vec<FarSession>, AgentError> {
    let mut sessions = all_sessions_there(host, kind, program).await?;
    sessions.retain(|session| providers::is_safe_session_id(&session.info.id));
    Ok(sessions)
}

async fn all_sessions_there(
    host: &str,
    kind: AgentKind,
    program: &Path,
) -> Result<Vec<FarSession>, AgentError> {
    let running = agents::live_sessions(kind, Some(program.to_path_buf()));
    if kind != AgentKind::Claude {
        let sessions = running.await?.into_iter();
        let session = |info| FarSession {
            info,
            names: Vec::new(),
        };
        return Ok(sessions.map(session).collect());
    }
    // Claude itself names only the sessions that are open. Its files know the others.
    let (running, stored) = tokio::join!(running, claude_transcripts(host));
    let mut sessions = stored?;
    // Older versions have no such list.
    for info in running.unwrap_or_default() {
        match sessions.iter_mut().find(|known| known.info.id == info.id) {
            Some(known) => {
                known.info.state = info.state;
                known.info.open_elsewhere = info.open_elsewhere;
            }
            None => sessions.push(FarSession {
                info,
                names: Vec::new(),
            }),
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.info.updated_at_ms));
    Ok(sessions)
}

async fn claude_transcripts(host: &str) -> Result<Vec<FarSession>, AgentError> {
    let sections = Sections::new();
    // The key files beside the records of the open sessions are not touched.
    let script = format!(
        "{}\n\
         cd \"$HOME/.claude\" 2>/dev/null || return 0\n\
         part open cat sessions/*.json\n\
         if stat -c %Y . >/dev/null 2>&1; then o=-c; f=%Y; else o=-f; f=%m; fi\n\
         names() {{ grep -h '\"type\":\"bridge-session\"' \"$1\" | tail -n 20; }}\n\
         folder() {{ grep -m 1 -o '\"cwd\":\"[^\"]*\"' \"$1\" | head -n 1; }}\n\
         title() {{ grep -h '\"type\":\"ai-title\"' \"$1\" | tail -n 1; }}\n\
         is_cut() {{ [ \"$(head -c {BEGINNING} \"$1\" | wc -c)\" -ge {BEGINNING} ] && \
         ! head -c {BEGINNING} \"$1\" | sed '$d' | grep -q '\"type\":\"user\"'; }}\n\
         ls -t projects/*/*.jsonl 2>/dev/null | head -n {MOST_TRANSCRIPTS} | \
         while IFS= read -r t; do\n\
         i=${{t##*/}}; i=${{i%.jsonl}}; case $i in *[!A-Za-z0-9-]*|agent-*) continue;; esac\n\
         part \"time_$i\" stat \"$o\" \"$f\" \"$t\"\n\
         part \"names_$i\" limited 5 names \"$t\"\n\
         part \"begin_$i\" head -c {BEGINNING} \"$t\"\n\
         is_cut \"$t\" && part \"folder_$i\" limited 5 folder \"$t\" && \
         part \"title_$i\" limited 5 title \"$t\"\n\
         done",
        sections.functions()
    );
    let run = ssh::ask(host, script, LOOK_LIMIT).await?;
    let parts = sections.read(&run.stdout);
    Ok(read_claude_transcripts(&parts))
}

fn read_claude_transcripts(parts: &Parts) -> Vec<FarSession> {
    let rows = |text: &str| -> Vec<serde_json::Value> {
        // The records of open sessions may come without line ends.
        let values = text.lines().flat_map(|line| {
            serde_json::Deserializer::from_str(line)
                .into_iter()
                .map_while(Result::ok)
                .collect::<Vec<_>>()
        });
        values.collect()
    };
    let open = rows(text(parts, "open"));
    let sessions = parts.iter().filter_map(|(name, (_, begin))| {
        let id = name.strip_prefix("begin_")?;
        // Its last line may be cut.
        let whole = begin.rfind('\n').map_or("", |end| &begin[..end]);
        let source = Some(ExternalAgentSource::ClaudeCode);
        let read = parse_raw_transcript_payload(&format!("{id}.jsonl"), whole, None, source);
        let (title, folder) = match read {
            Some(read) => (read.title, read.working_dir),
            None => {
                // The first message is so long, for example with a picture, that it was cut off.
                let (_, folder) = parts.get(&format!("folder_{id}"))?;
                let words = first_words(&begin[whole.len()..]);
                if is_run_outside_chats(&words) {
                    return None;
                }
                let folder: Option<serde_json::Value> =
                    serde_json::from_str(&format!("{{{}}}", folder.trim())).ok();
                let named = rows(text(parts, &format!("title_{id}")));
                let named = named.last().and_then(|row| row["aiTitle"].as_str());
                let title = named.unwrap_or(&words).trim();
                let title: String = title.chars().take(80).collect();
                let folder = folder.and_then(|row| Some(row["cwd"].as_str()?.to_string()));
                (redact_sensitive_text(&title), folder)
            }
        };
        let own = rows(text(parts, &format!("names_{id}")));
        let own = own.iter().chain(&open).filter(|row| row["sessionId"] == id);
        let mut names: Vec<String> = Vec::new();
        for name in own.filter_map(|row| bare_id(row["bridgeSessionId"].as_str()?)) {
            if !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
        let time: Option<i64> = text(parts, &format!("time_{id}")).parse().ok();
        Some(FarSession {
            info: SessionInfo {
                kind: AgentKind::Claude,
                id: id.to_string(),
                title,
                cwd: folder.filter(|dir| ssh::is_path(dir)),
                updated_at_ms: time.and_then(|seconds| seconds.checked_mul(1000)),
                state: SessionState::Idle,
                open_elsewhere: open.iter().any(|row| row["sessionId"] == id),
                remote: !names.is_empty(),
            },
            names,
        })
    });
    sessions.collect()
}

/// The beginning of the text in a row that is cut off. Empty when it begins with something else.
fn first_words(row: &str) -> String {
    let text = ["\"text\":\"", "\"content\":\""]
        .iter()
        .filter_map(|name| row.split_once(name))
        .map(|(_, text)| text)
        .next();
    let end = |c: char| c == '"' || c == '\\';
    let text = text.unwrap_or_default().split(end).next();
    text.unwrap_or_default().chars().take(200).collect()
}

/// The names of computers in the person's ssh settings.
pub fn suggestions() -> Vec<String> {
    let settings: PathBuf = crate::sdk_bin::user_home_dir().join(".ssh").join("config");
    let settings = std::fs::read_to_string(settings).unwrap_or_default();
    ssh::known_hosts_of(&settings)
}

/// The provider of each tool that can run on another computer.
pub fn providers_there() -> [ProviderId; 3] {
    AgentKind::ALL.map(|kind| kind.tool().provider())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(list: &[(&str, i32, &str)]) -> Parts {
        let parts = list.iter();
        parts
            .map(|(name, code, text)| (name.to_string(), (*code, text.to_string())))
            .collect()
    }

    #[test]
    fn what_the_tools_say_there_is_read_like_here() {
        let hello = r#"{"type":"control_response","response":{"response":{"models":[
            {"value":"opus","displayName":"Opus","description":"Opus 5.6"}]}}}"#
            .replace('\n', "");
        let claude = parts(&[
            (
                "auth",
                0,
                "Hi!\n{\"loggedIn\": true, \"authMethod\": \"claude.ai\"}",
            ),
            ("help", 0, "  --effort <level>  Effort"),
            ("models", 0, &hello),
        ]);
        let (auth, found, effort) = read_tool("devbox", AgentKind::Claude, &claude);
        assert_eq!(auth.state, AuthState::Authenticated);
        assert!(effort && !found.is_empty());

        let codex = parts(&[
            ("auth", 1, "Not logged in"),
            ("models", 2, "unknown command"),
            (
                "bundled",
                0,
                r#"{"models":[{"slug":"gpt-6","display_name":"GPT-6"}]}"#,
            ),
        ]);
        let (auth, found, effort) = read_tool("devbox", AgentKind::Codex, &codex);
        assert_eq!(auth.state, AuthState::NotAuthenticated);
        assert!(
            auth.detail.contains("not signed in on devbox"),
            "{}",
            auth.detail
        );
        assert_eq!(found.len(), 1);
        assert!(!effort);

        let nothing = read_tool("devbox", AgentKind::Codex, &Parts::new());
        assert_eq!(nothing.0.state, AuthState::Unknown);
    }

    #[test]
    fn the_transcripts_there_become_sessions() {
        let row = r#"{"type":"user","sessionId":"s1","cwd":"/srv/api","uuid":"u1",
            "timestamp":"2026-12-25T10:00:00Z","message":{"role":"user","content":"Fix the login"}}"#
            .replace('\n', "");
        let cut = format!("{row}\n{{\"type\":\"assi");
        let bridge =
            r#"{"type":"bridge-session","sessionId":"s1","bridgeSessionId":"session_01abc"}"#;
        let found = read_claude_transcripts(&parts(&[
            (
                "open",
                0,
                r#"{"sessionId":"s1","bridgeSessionId":"cse_02def"}{"sessionId":"s2"}"#,
            ),
            ("time_s1", 0, "1766656800"),
            ("names_s1", 0, bridge),
            ("begin_s1", 0, &cut),
            ("begin_empty", 0, ""),
        ]));
        assert_eq!(found.len(), 1);
        let session = &found[0];
        assert_eq!(session.info.title, "Fix the login");
        assert_eq!(session.info.cwd.as_deref(), Some("/srv/api"));
        assert_eq!(session.info.updated_at_ms, Some(1_766_656_800_000));
        assert!(session.info.open_elsewhere && session.info.remote);
        assert_eq!(session.names, ["01abc", "02def"]);
    }

    #[test]
    fn a_session_with_a_very_long_first_message_is_offered_too() {
        let mode = r#"{"type":"mode","mode":"normal"}"#;
        let row = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"#;
        let picture = format!("{mode}\n{row}\"See \\\"this\\\" page\"}},{{\"data\":\"iVBOR");
        let run = format!("{mode}\n{row}\"You are Mirk's read-only Arbiter");
        let folder = r#""cwd":"/srv/api""#;
        let found = read_claude_transcripts(&parts(&[
            ("begin_a", 0, &picture),
            ("folder_a", 0, folder),
            ("begin_b", 0, &picture),
            ("folder_b", 0, folder),
            (
                "title_b",
                0,
                r#"{"type":"ai-title","aiTitle":"Fix the page","sessionId":"b"}"#,
            ),
            ("begin_run", 0, &run),
            ("folder_run", 0, folder),
            ("begin_empty", 0, mode),
        ]));
        let mut found: Vec<_> = found
            .iter()
            .map(|s| {
                (
                    s.info.id.as_str(),
                    s.info.title.as_str(),
                    s.info.cwd.as_deref(),
                )
            })
            .collect();
        found.sort_unstable();
        let folder = Some("/srv/api");
        assert_eq!(found, [("a", "See", folder), ("b", "Fix the page", folder)]);
    }
}
