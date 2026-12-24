//! Detects whether a provider's own tool (Claude Code / Claude desktop, Gemini CLI, Codex,
//! Antigravity) is running on this machine right now.
//!
//! Mirk uses this to refuse actions that would disrupt such a session while it runs:
//! reinstalling the CLI underneath it or forcing a fresh sign-in, which rewrites the
//! credentials the running tool is using. On Windows a tool that runs in Node, such as the Gemini
//! CLI, cannot be told from other Node programs and is not found.

use std::collections::{HashMap, HashSet};

use crate::providers::ProviderId;

/// One running process that belongs to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAgent {
    pub pid: u32,
    /// Executable name as the OS reports it, e.g. `claude` or `Antigravity.exe`.
    pub name: String,
}

struct Signature {
    /// Executable base names (lowercase, without `.exe` / `.cmd` / `.js`).
    names: &'static [&'static str],
    /// Lowercase fragments that identify the tool anywhere in its command line.
    markers: &'static [&'static str],
    /// Lowercase command-line fragments of a different product that shares the name, such as
    /// Google's Gemini desktop app (`Gemini.exe`), which neither uses nor locks the CLI.
    not_this_tool: &'static [&'static str],
}

fn signature(pid: ProviderId) -> Option<Signature> {
    match pid {
        ProviderId::ClaudeCode => Some(Signature {
            names: &["claude"],
            markers: &["@anthropic-ai/claude-code"],
            not_this_tool: &[],
        }),
        ProviderId::GoogleGemini => Some(Signature {
            names: &["gemini"],
            markers: &["@google/gemini-cli"],
            not_this_tool: &[
                "\\google\\gemini\\app-",
                "/google/gemini/app-",
                "\\appdata\\roaming\\gemini",
            ],
        }),
        ProviderId::OpenAiCodex => Some(Signature {
            names: &["codex"],
            markers: &["@openai/codex"],
            not_this_tool: &[],
        }),
        ProviderId::Antigravity => Some(Signature {
            // The desktop app and the command-line tool share one sign-in.
            names: &["antigravity", "agy"],
            markers: &["antigravity"],
            not_this_tool: &[],
        }),
        // A local model server or built-in API runtime is not a session a reinstall could reset.
        ProviderId::OllamaLocal | ProviderId::MorseApi => None,
    }
}

fn base_name(token: &str) -> String {
    let token = token.trim_matches('"');
    let base = token
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token)
        .to_lowercase();
    for ext in [".exe", ".cmd", ".js", ".mjs"] {
        if let Some(stripped) = base.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    base
}

/// First two whitespace-separated tokens of a command line, honouring one leading quoted path.
fn leading_tokens(cmdline: &str) -> Vec<&str> {
    let s = cmdline.trim();
    let (first, rest) = if let Some(inner) = s.strip_prefix('"') {
        match inner.find('"') {
            Some(end) => (&inner[..end], &inner[end + 1..]),
            None => (inner, ""),
        }
    } else {
        match s.find(char::is_whitespace) {
            Some(end) => (&s[..end], &s[end..]),
            None => (s, ""),
        }
    };
    let mut out = vec![first];
    if let Some(second) = rest.split_whitespace().next() {
        out.push(second);
    }
    out
}

/// True for a one-shot probe such as `gemini --version`: a tool answering a question and
/// exiting, never an open session that a reinstall or sign-in could disturb.
fn is_probe_command(cmdline: &str) -> bool {
    let last = cmdline
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_matches('"');
    matches!(last, "--version" | "-v" | "-V" | "--help" | "-h")
}

/// Pids of every process started (directly or through a shell shim) by `root`.
fn descendants_of(parents: &HashMap<u32, u32>, root: u32) -> HashSet<u32> {
    let mut out = HashSet::new();
    loop {
        let before = out.len();
        for (&pid, &ppid) in parents {
            if pid != root && (ppid == root || out.contains(&ppid)) {
                out.insert(pid);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// Parses `pid|ppid|name|command line` rows and returns the ones that belong to `provider`.
/// `own_pid` (Mirk itself), its own binaries, everything Mirk started (its CLI version probes
/// run as `node ...gemini.js --version` on Windows) and one-shot probes are never reported.
pub fn match_running_agents(provider: ProviderId, rows: &str, own_pid: u32) -> Vec<RunningAgent> {
    let Some(sig) = signature(provider) else {
        return Vec::new();
    };
    let parsed: Vec<(u32, u32, &str, &str)> = rows
        .lines()
        .filter_map(|row| {
            let mut parts = row.splitn(4, '|');
            let pid = parts.next()?.trim().parse::<u32>().ok()?;
            let ppid = parts.next()?.trim().parse::<u32>().ok()?;
            let name = parts.next()?.trim();
            let cmdline = parts.next().unwrap_or("").trim();
            Some((pid, ppid, name, cmdline))
        })
        .collect();
    let parents: HashMap<u32, u32> = parsed.iter().map(|&(p, pp, _, _)| (p, pp)).collect();
    let mut own_children = descendants_of(&parents, own_pid);
    // Another Mirk (a second window, `mirkd`) checks its providers the same way.
    for &(pid, _, name, cmdline) in &parsed {
        if base_name(if name.is_empty() { cmdline } else { name }).starts_with("mirk") {
            own_children.extend(descendants_of(&parents, pid));
        }
    }
    let mut found = Vec::new();
    for (pid, _, name, cmdline) in parsed {
        let exe = base_name(if name.is_empty() { cmdline } else { name });
        if pid == own_pid
            || own_children.contains(&pid)
            || exe.starts_with("mirk")
            || is_probe_command(cmdline)
        {
            continue;
        }
        let lower = cmdline.to_lowercase();
        if sig.not_this_tool.iter().any(|m| lower.contains(m)) {
            continue;
        }
        let by_name = sig.names.contains(&exe.as_str())
            || leading_tokens(cmdline)
                .iter()
                .any(|t| sig.names.contains(&base_name(t).as_str()));
        let by_marker = sig.markers.iter().any(|m| lower.contains(m));
        if by_name || by_marker {
            found.push(RunningAgent {
                pid,
                name: name.to_string(),
            });
        }
    }
    found
}

/// The process list as `pid|ppid|name|command line` rows. Windows gives other programs no command
/// lines, so the path of the program stands there: a tool that runs in Node is not recognized.
#[cfg(windows)]
fn process_rows() -> Option<String> {
    use crate::processes;
    let running = processes::list().into_iter().filter(|p| !p.has_ended);
    let row = |p: processes::Program| {
        let path = processes::path(p.pid).map(|path| format!("\"{path}\""));
        format!(
            "{}|{}|{}|{}",
            p.pid,
            p.parent,
            p.name,
            path.unwrap_or_default()
        )
    };
    let rows: Vec<String> = running.map(row).collect();
    (!rows.is_empty()).then(|| rows.join("\n"))
}

/// The process list as `pid|ppid|name|command line` rows. `None` when it can't be read.
#[cfg(not(windows))]
fn process_rows() -> Option<String> {
    let timeout = std::time::Duration::from_secs(8);
    let run = crate::sdk_bin::run_blocking(
        std::path::Path::new("ps"),
        &["-Ao", "pid=,ppid=,args="],
        timeout,
        None,
    )
    .ok()?;
    if run.code != Some(0) {
        return None;
    }
    let rows = run
        .stdout
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, rest) = l.split_once(char::is_whitespace)?;
            let (ppid, args) = rest.trim_start().split_once(char::is_whitespace)?;
            let args = args.trim();
            let exe = args.split_whitespace().next().unwrap_or("");
            let name = exe.rsplit('/').next().unwrap_or(exe);
            Some(format!("{pid}|{ppid}|{name}|{args}"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(rows)
}

/// Processes of `provider` running on this machine. An unreadable process table reads as
/// "nothing found", so a missing `ps` never blocks the person.
pub fn running_agents(provider: ProviderId) -> Vec<RunningAgent> {
    if signature(provider).is_none() {
        return Vec::new();
    }
    match process_rows() {
        Some(rows) => match_running_agents(provider, &rows, std::process::id()),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: &str = "\
1|0|systemd|/sbin/init
200|1|node|node /usr/local/bin/claude --resume abc
201|1|claude|/home/u/.local/bin/claude
300|1|node|node /usr/lib/node_modules/@google/gemini-cli/dist/index.js
400|1|Antigravity.exe|\"C:\\Users\\u\\AppData\\Local\\Programs\\Antigravity\\Antigravity.exe\" --type=renderer
500|1|codex.exe|C:\\Users\\u\\AppData\\Roaming\\npm\\codex.exe
401|1|agy.exe|C:\\Users\\u\\AppData\\Local\\agy\\bin\\agy.exe
600|1|mirkd|/opt/mirk/mirkd --port 7171
700|1|Claude.exe|\"C:\\Program Files\\Claude\\Claude.exe\"
800|1|bash|bash -c echo hi";

    fn pids(p: ProviderId) -> Vec<u32> {
        match_running_agents(p, ROWS, 999)
            .into_iter()
            .map(|a| a.pid)
            .collect()
    }

    #[test]
    fn finds_each_providers_processes() {
        assert_eq!(pids(ProviderId::ClaudeCode), vec![200, 201, 700]);
        assert_eq!(pids(ProviderId::GoogleGemini), vec![300]);
        assert_eq!(pids(ProviderId::Antigravity), vec![400, 401]);
        assert_eq!(pids(ProviderId::OpenAiCodex), vec![500]);
        assert!(pids(ProviderId::OllamaLocal).is_empty());
    }

    #[test]
    fn never_reports_mirk_itself() {
        let rows = "42|1|node|node /usr/local/bin/claude\n43|1|mirkd|mirkd --project antigravity";
        assert!(match_running_agents(ProviderId::ClaudeCode, rows, 42).is_empty());
        assert!(match_running_agents(ProviderId::Antigravity, rows, 1).is_empty());
    }

    #[test]
    fn ignores_malformed_rows() {
        assert!(
            match_running_agents(ProviderId::ClaudeCode, "x|1|claude|claude\n\n|", 1).is_empty()
        );
        assert!(match_running_agents(ProviderId::ClaudeCode, "5|claude|claude", 1).is_empty());
    }

    #[test]
    fn never_reports_what_another_mirk_started() {
        let rows = "\
999|1|mirk.exe|mirk.exe studio
1000|1|mirkd.exe|mirkd.exe --bind 127.0.0.1:7512
1001|1000|cmd.exe|cmd.exe /c gemini.cmd --experimental-acp
1002|1001|node.exe|\"node\" \"C:\\npm\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\" --experimental-acp";
        assert!(match_running_agents(ProviderId::GoogleGemini, rows, 999).is_empty());
    }

    #[test]
    fn never_reports_what_mirk_itself_started() {
        // Windows: Mirk (999) runs `gemini.cmd --version` -> cmd.exe (1001) -> node.exe (1002).
        let rows = "\
999|1|mirk.exe|mirk.exe daemon
1001|999|cmd.exe|cmd.exe /c gemini.cmd --version
1002|1001|node.exe|\"node\" \"C:\\npm\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\" --version
2000|1|node.exe|\"node\" \"C:\\npm\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\"";
        assert_eq!(
            match_running_agents(ProviderId::GoogleGemini, rows, 999)
                .into_iter()
                .map(|a| a.pid)
                .collect::<Vec<_>>(),
            vec![2000]
        );
    }

    #[test]
    fn the_gemini_desktop_app_is_not_the_gemini_cli() {
        let rows = "\
3452|1|Gemini.exe|\"C:\\Users\\u\\AppData\\Local\\Google\\Gemini\\app-1.28.1\\Gemini.exe\" \"C:\\Users\\u\\AppData\\Local\\Google\\Gemini\\Gemini.exe\"
5316|3452|Gemini.exe|\"C:\\Users\\u\\AppData\\Local\\Google\\Gemini\\app-1.28.1\\Gemini.exe\" --type=gpu-process --user-data-dir=\"C:\\Users\\u\\AppData\\Roaming\\Gemini\"
2000|1|node.exe|\"node\" \"C:\\npm\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\"";
        assert_eq!(
            match_running_agents(ProviderId::GoogleGemini, rows, 999)
                .into_iter()
                .map(|a| a.pid)
                .collect::<Vec<_>>(),
            vec![2000]
        );
    }

    #[test]
    fn a_leftover_version_probe_is_not_a_session() {
        // The shell that started it already exited, so it is no longer linked to Mirk.
        let rows = "\
3000|4242|node.exe|\"node\" \"C:\\npm\\node_modules\\@google\\gemini-cli\\bundle\\gemini.js\" --version";
        assert!(match_running_agents(ProviderId::GoogleGemini, rows, 999).is_empty());
    }

    #[test]
    fn descendants_follow_the_whole_chain_without_looping() {
        let parents: HashMap<u32, u32> = [(2, 1), (3, 2), (4, 3), (9, 8), (1, 1)].into();
        let d = descendants_of(&parents, 1);
        assert_eq!(d, HashSet::from([2, 3, 4]));
    }
}
