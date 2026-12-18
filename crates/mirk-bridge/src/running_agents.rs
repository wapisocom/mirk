//! Detects whether a provider's own tool (Claude Code / Claude desktop, Gemini CLI, Codex,
//! Antigravity) is running on this machine right now.
//!
//! Mirk uses this to refuse actions that would disrupt such a session while it runs:
//! reinstalling the CLI underneath it or forcing a fresh sign-in, which rewrites the
//! credentials the running tool is using.

use std::path::Path;
use std::time::Duration;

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
}

fn signature(pid: ProviderId) -> Option<Signature> {
    match pid {
        ProviderId::ClaudeCode => Some(Signature {
            names: &["claude"],
            markers: &["@anthropic-ai/claude-code"],
        }),
        ProviderId::GoogleGemini => Some(Signature {
            names: &["gemini"],
            markers: &["@google/gemini-cli"],
        }),
        ProviderId::OpenAiCodex => Some(Signature {
            names: &["codex"],
            markers: &["@openai/codex"],
        }),
        ProviderId::Antigravity => Some(Signature {
            names: &["antigravity"],
            markers: &["antigravity"],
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

/// Parses `pid|name|command line` rows and returns the ones that belong to `provider`.
/// `own_pid` (Mirk itself) and Mirk's own binaries are never reported.
pub fn match_running_agents(provider: ProviderId, rows: &str, own_pid: u32) -> Vec<RunningAgent> {
    let Some(sig) = signature(provider) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for row in rows.lines() {
        let mut parts = row.splitn(3, '|');
        let (Some(pid), Some(name), cmdline) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Ok(pid) = pid.trim().parse::<u32>() else {
            continue;
        };
        let cmdline = cmdline.unwrap_or("").trim();
        let name = name.trim();
        let exe = base_name(if name.is_empty() { cmdline } else { name });
        if pid == own_pid || exe.starts_with("mirk") {
            continue;
        }
        let lower = cmdline.to_lowercase();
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

/// Lists the process table as `pid|name|command line` rows. `None` when it can't be read.
fn process_rows() -> Option<String> {
    let timeout = Duration::from_secs(8);
    if cfg!(target_os = "windows") {
        let run = crate::sdk_bin::run_blocking(
            Path::new("powershell.exe"),
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process | ForEach-Object { [string]$_.ProcessId + '|' + $_.Name + '|' + $_.CommandLine }",
            ],
            timeout,
            None,
        )
        .ok()?;
        return (run.code == Some(0)).then_some(run.stdout);
    }
    let run = crate::sdk_bin::run_blocking(Path::new("ps"), &["-Ao", "pid=,args="], timeout, None)
        .ok()?;
    if run.code != Some(0) {
        return None;
    }
    let rows = run
        .stdout
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pid, args) = l.split_once(char::is_whitespace)?;
            let args = args.trim();
            let exe = args.split_whitespace().next().unwrap_or("");
            let name = exe.rsplit('/').next().unwrap_or(exe);
            Some(format!("{pid}|{name}|{args}"))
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
1|systemd|/sbin/init
200|node|node /usr/local/bin/claude --resume abc
201|claude|/home/u/.local/bin/claude
300|node|node /usr/lib/node_modules/@google/gemini-cli/dist/index.js
400|Antigravity.exe|\"C:\\Users\\u\\AppData\\Local\\Programs\\Antigravity\\Antigravity.exe\" --type=renderer
500|codex.exe|C:\\Users\\u\\AppData\\Roaming\\npm\\codex.exe
600|mirkd|/opt/mirk/mirkd --port 7171
700|Claude.exe|\"C:\\Program Files\\Claude\\Claude.exe\"
800|bash|bash -c echo hi";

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
        assert_eq!(pids(ProviderId::Antigravity), vec![400]);
        assert_eq!(pids(ProviderId::OpenAiCodex), vec![500]);
        assert!(pids(ProviderId::OllamaLocal).is_empty());
    }

    #[test]
    fn never_reports_mirk_itself() {
        let rows = "42|node|node /usr/local/bin/claude\n43|mirkd|mirkd --project antigravity";
        assert!(match_running_agents(ProviderId::ClaudeCode, rows, 42).is_empty());
        assert!(match_running_agents(ProviderId::Antigravity, rows, 1).is_empty());
    }

    #[test]
    fn ignores_malformed_rows() {
        assert!(match_running_agents(ProviderId::ClaudeCode, "x|claude|claude\n\n|", 1).is_empty());
    }
}
