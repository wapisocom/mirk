use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Supported shell & path dialects across Windows, macOS, and Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellDialect {
    PowerShell,
    Cmd,
    GitBash,
    Wsl,
    Posix,
}

impl ShellDialect {
    pub fn detect_host_default() -> Self {
        if cfg!(target_os = "windows") {
            if std::env::var_os("MSYSTEM").is_some() {
                Self::GitBash
            } else {
                Self::PowerShell
            }
        } else if std::env::var_os("WSL_DISTRO_NAME").is_some() {
            Self::Wsl
        } else {
            Self::Posix
        }
    }

    /// The dialect that this process's own filesystem calls understand. It differs from
    /// [`Self::detect_host_default`] under Git Bash: the shell writes `/c/work`, but Win32 only
    /// opens `C:\work`, so a path must never be rendered for the shell and then opened.
    pub fn native_filesystem() -> Self {
        if cfg!(target_os = "windows") {
            Self::PowerShell
        } else {
            Self::detect_host_default()
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerShell => "powershell",
            Self::Cmd => "cmd",
            Self::GitBash => "git_bash",
            Self::Wsl => "wsl",
            Self::Posix => "posix",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathNormError {
    #[error("Empty path is not permitted")]
    EmptyPath,
    #[error("Path contains forbidden NUL byte or control character")]
    ControlCharacter,
    #[error("Unsupported path form: {0}")]
    Unsupported(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedWinOrUnixPath {
    WindowsDrive {
        drive: char,
        segments: Vec<String>,
    },
    /// `\\server\share\rest` (UNC). `segments[0]` is the server, `segments[1]` the share.
    Unc {
        segments: Vec<String>,
    },
    AbsoluteUnix {
        segments: Vec<String>,
    },
    Relative {
        segments: Vec<String>,
    },
}

const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Windows-specific segment validation: reserved device names, alternate data streams and
/// trailing dots/spaces (silently stripped by Win32, which makes them a spoofing vector).
fn check_windows_segments(segments: &[String]) -> Result<(), PathNormError> {
    for seg in segments {
        if seg == ".." {
            continue;
        }
        if seg.contains(':') {
            return Err(PathNormError::Unsupported(
                "alternate data streams / `:` inside a Windows path segment",
            ));
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return Err(PathNormError::Unsupported(
                "Windows path segment with trailing dot or space",
            ));
        }
        let stem = seg.split('.').next().unwrap_or("").to_ascii_uppercase();
        if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
            return Err(PathNormError::Unsupported("reserved Windows device name"));
        }
    }
    Ok(())
}

/// `msys_drive`: interpret a leading single-letter component (`/c/Users`) as a Git Bash / MSYS
/// drive. This must only be enabled in a Windows/MSYS context: on real POSIX hosts `/c/data` is
/// an ordinary directory.
fn parse_any_path(raw: &str, msys_drive: bool) -> Result<ParsedWinOrUnixPath, PathNormError> {
    if raw.trim().is_empty() {
        return Err(PathNormError::EmptyPath);
    }
    // No `trim()`: leading/trailing whitespace is significant on POSIX and is a spoofing vector
    // on Windows, so such paths are rejected rather than silently rewritten.
    if raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(PathNormError::ControlCharacter);
    }
    if raw != raw.trim() {
        return Err(PathNormError::Unsupported(
            "leading or trailing whitespace in path",
        ));
    }

    // Extended-length / device namespaces (`\\?\C:\`, `\\.\COM1`) bypass normalization: refuse.
    if raw.starts_with(r"\\?\")
        || raw.starts_with(r"\\.\")
        || raw.starts_with("//?/")
        || raw.starts_with("//./")
    {
        return Err(PathNormError::Unsupported(
            "Win32 extended-length or device namespace path",
        ));
    }

    // UNC: `\\server\share\...` (exactly two leading separators, at least one backslash form).
    let is_unc_raw = (raw.starts_with(r"\\") || (raw.starts_with("//") && raw.contains('\\')))
        && !raw[2..].starts_with(['/', '\\']);
    let unified = raw.replace('\\', "/");
    if is_unc_raw {
        let segments = clean_segments(&unified);
        if segments.len() < 2 {
            return Err(PathNormError::Unsupported(
                "UNC path needs both a server and a share",
            ));
        }
        check_windows_segments(&segments)?;
        return Ok(ParsedWinOrUnixPath::Unc { segments });
    }

    // 1. Windows drive letter: `C:/Users/foo`
    let bytes = unified.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &unified[2..];
        // `C:` and `C:foo` are drive-relative (depend on a per-drive cwd): ambiguous, refuse.
        if !rest.starts_with('/') {
            return Err(PathNormError::Unsupported(
                "drive-relative Windows path (`C:foo`)",
            ));
        }
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let segments = clean_segments(rest);
        check_windows_segments(&segments)?;
        return Ok(ParsedWinOrUnixPath::WindowsDrive { drive, segments });
    }

    // 2. WSL drvfs path: `/mnt/c/Users/foo`
    if let Some(after_mnt) = unified.strip_prefix("/mnt/") {
        let mut parts = after_mnt.splitn(2, '/');
        if let Some(drive_part) = parts.next() {
            if drive_part.len() == 1 && drive_part.as_bytes()[0].is_ascii_alphabetic() {
                let drive = (drive_part.as_bytes()[0] as char).to_ascii_uppercase();
                let rest = parts.next().unwrap_or("");
                return Ok(ParsedWinOrUnixPath::WindowsDrive {
                    drive,
                    segments: clean_segments(rest),
                });
            }
        }
    }

    // 3. Git Bash / MSYS2 path: `/c/Users/foo` or `/d/work` (only in a Windows/MSYS context)
    if msys_drive && unified.starts_with('/') && unified.len() >= 2 {
        let without_leading = &unified[1..];
        let mut parts = without_leading.splitn(2, '/');
        if let Some(first) = parts.next() {
            if first.len() == 1 && first.as_bytes()[0].is_ascii_alphabetic() {
                let drive = (first.as_bytes()[0] as char).to_ascii_uppercase();
                let rest = parts.next().unwrap_or("");
                return Ok(ParsedWinOrUnixPath::WindowsDrive {
                    drive,
                    segments: clean_segments(rest),
                });
            }
        }
    }

    // 4. Standard POSIX absolute path
    if let Some(rest) = unified.strip_prefix('/') {
        return Ok(ParsedWinOrUnixPath::AbsoluteUnix {
            segments: clean_segments(rest),
        });
    }

    Ok(ParsedWinOrUnixPath::Relative {
        segments: clean_segments(&unified),
    })
}

fn clean_segments(rest: &str) -> Vec<String> {
    let mut stack = Vec::new();
    for seg in rest.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if stack.last().map(|s| s != "..").unwrap_or(false) {
                stack.pop();
            } else {
                stack.push("..".to_string());
            }
        } else {
            stack.push(seg.to_string());
        }
    }
    stack
}

/// Whether a leading `/x/` component may be read as an MSYS drive when converting *to* `target`.
/// Windows targets (and Git Bash itself) can never contain a real single-letter POSIX root
/// directory, and an MSYS/Windows host environment implies the same; plain POSIX/WSL targets on
/// a POSIX host must keep `/c/data` untouched.
fn msys_heuristic_applies(target: ShellDialect) -> bool {
    matches!(
        target,
        ShellDialect::PowerShell | ShellDialect::Cmd | ShellDialect::GitBash
    ) || cfg!(target_os = "windows")
        || std::env::var_os("MSYSTEM").is_some()
}

/// Normalizes any path (`C:\Users\...`, `/c/Users/...`, `/mnt/c/Users/...`, `/home/...`)
/// into the canonical representation expected by `target` dialect.
///
/// Without knowing the source dialect, `/c/...` is read as a Git Bash drive only when `target` is
/// a Windows dialect or the host is Windows/MSYS. Use [`normalize_path_between_dialects`] when the
/// source dialect is known (e.g. Git Bash -> WSL).
pub fn normalize_path_for_dialect(
    raw: &str,
    target: ShellDialect,
) -> Result<String, PathNormError> {
    let parsed = parse_any_path(raw, msys_heuristic_applies(target))?;
    render_path(parsed, target)
}

/// Like [`normalize_path_for_dialect`] but with the source dialect stated explicitly: the MSYS
/// `/c/...` drive form is honoured only when `source` is [`ShellDialect::GitBash`].
pub fn normalize_path_between_dialects(
    raw: &str,
    source: ShellDialect,
    target: ShellDialect,
) -> Result<String, PathNormError> {
    let parsed = parse_any_path(raw, source == ShellDialect::GitBash)?;
    render_path(parsed, target)
}

fn render_path(parsed: ParsedWinOrUnixPath, target: ShellDialect) -> Result<String, PathNormError> {
    match (parsed, target) {
        (ParsedWinOrUnixPath::Unc { segments }, ShellDialect::PowerShell | ShellDialect::Cmd) => {
            Ok(format!("\\\\{}", segments.join("\\")))
        }
        (ParsedWinOrUnixPath::Unc { segments }, _) => Ok(format!("//{}", segments.join("/"))),
        (
            ParsedWinOrUnixPath::WindowsDrive { drive, segments },
            ShellDialect::PowerShell | ShellDialect::Cmd,
        ) => {
            if segments.is_empty() {
                Ok(format!("{drive}:\\"))
            } else {
                Ok(format!("{drive}:\\{}", segments.join("\\")))
            }
        }
        (ParsedWinOrUnixPath::WindowsDrive { drive, segments }, ShellDialect::GitBash) => {
            let lower = drive.to_ascii_lowercase();
            if segments.is_empty() {
                Ok(format!("/{lower}"))
            } else {
                Ok(format!("/{lower}/{}", segments.join("/")))
            }
        }
        (
            ParsedWinOrUnixPath::WindowsDrive { drive, segments },
            ShellDialect::Wsl | ShellDialect::Posix,
        ) => {
            let lower = drive.to_ascii_lowercase();
            if segments.is_empty() {
                Ok(format!("/mnt/{lower}"))
            } else {
                Ok(format!("/mnt/{lower}/{}", segments.join("/")))
            }
        }
        (
            ParsedWinOrUnixPath::AbsoluteUnix { segments },
            ShellDialect::PowerShell | ShellDialect::Cmd,
        ) => {
            if segments.is_empty() {
                Ok("\\".to_string())
            } else {
                Ok(format!("\\{}", segments.join("\\")))
            }
        }
        (ParsedWinOrUnixPath::AbsoluteUnix { segments }, _) => {
            if segments.is_empty() {
                Ok("/".to_string())
            } else {
                Ok(format!("/{}", segments.join("/")))
            }
        }
        (
            ParsedWinOrUnixPath::Relative { segments },
            ShellDialect::PowerShell | ShellDialect::Cmd,
        ) => {
            if segments.is_empty() {
                Ok(".".to_string())
            } else {
                Ok(segments.join("\\"))
            }
        }
        (ParsedWinOrUnixPath::Relative { segments }, _) => {
            if segments.is_empty() {
                Ok(".".to_string())
            } else {
                Ok(segments.join("/"))
            }
        }
    }
}

/// Characters PowerShell treats as a single quote inside a `'...'` string: ASCII `'` plus the
/// typographic quotes U+2018, U+2019, U+201A and U+201B.
fn is_powershell_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

/// Quotes an argument for a *printed* shell command line for `dialect`.
///
/// * POSIX / Git Bash / WSL: single quotes with the `'"'"'` idiom (fully safe, no expansion).
/// * PowerShell: single-quoted literal; every quote character PowerShell recognizes (including
///   the Unicode "smart" quotes) is doubled; NUL is dropped.
/// * `cmd.exe` has no reliable quoting. The result is caret-escaped so that metacharacters
///   (`& | < > ^ ( ) % ! "` and spaces) stay literal on a command line; line breaks and NUL are
///   dropped. Prefer `Command::args` over any shell string whenever possible, and use
///   [`try_quote_shell_arg`] to reject such input outright.
pub fn quote_shell_arg(arg: &str, dialect: ShellDialect) -> String {
    let cleaned: String = arg.chars().filter(|c| *c != '\0').collect();
    match dialect {
        ShellDialect::PowerShell => {
            let mut out = String::with_capacity(cleaned.len() + 2);
            out.push('\'');
            for c in cleaned.chars() {
                if is_powershell_single_quote(c) {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('\'');
            out
        }
        ShellDialect::Cmd => {
            let mut out = String::with_capacity(cleaned.len() + 2);
            for c in cleaned.chars() {
                match c {
                    '\r' | '\n' => {}
                    '^' | '&' | '|' | '<' | '>' | '(' | ')' | '%' | '!' | '"' | ' ' | '\t' => {
                        out.push('^');
                        out.push(c);
                    }
                    _ => out.push(c),
                }
            }
            if out.is_empty() {
                out.push_str("\"\"");
            }
            out
        }
        ShellDialect::GitBash | ShellDialect::Wsl | ShellDialect::Posix => {
            format!("'{}'", cleaned.replace('\'', "'\"'\"'"))
        }
    }
}

/// Strict variant of [`quote_shell_arg`]: refuses arguments containing NUL or line breaks (which
/// no shell can carry safely in a single-line command) instead of silently dropping them.
pub fn try_quote_shell_arg(arg: &str, dialect: ShellDialect) -> Result<String, PathNormError> {
    if arg.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
        return Err(PathNormError::ControlCharacter);
    }
    Ok(quote_shell_arg(arg, dialect))
}

/// `true` if the *raw* input contains a `..` component in either separator style. This must run
/// before any lexical normalization, which would otherwise resolve `a/../..` away.
fn has_parent_component(raw: &str) -> bool {
    raw.split(['/', '\\']).any(|seg| seg == "..")
}

/// Checks that a working directory path is well formed: no `..` components anywhere in the raw
/// input (so `/home/u/../../etc` is rejected), no control bytes, no Windows device/stream tricks.
/// This is a lexical check; callers that touch the filesystem must additionally `canonicalize`
/// and compare against an allowlisted root (see `executor::validate_working_dir`).
pub fn is_path_hygienic(raw: &str) -> bool {
    if has_parent_component(raw) {
        return false;
    }
    // Hygiene must not depend on which dialect the string would be interpreted in.
    parse_any_path(raw, false).is_ok() && parse_any_path(raw, true).is_ok()
}

/// `canonicalize` on Windows gives names such as `\\?\C:\work`. Programs show and compare the plain form.
pub fn plain_name(path: PathBuf) -> PathBuf {
    let plain = || {
        let name = path.to_str().filter(|_| cfg!(windows))?;
        if let Some(share) = name.strip_prefix(r"\\?\UNC\") {
            return Some(PathBuf::from(format!(r"\\{share}")));
        }
        let name = name.strip_prefix(r"\\?\")?;
        let is_on_drive =
            matches!(name.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic());
        is_on_drive.then(|| PathBuf::from(name))
    };
    plain().unwrap_or(path)
}

/// The name of a file or folder without links and short names on the way to it, as Git and most programs
/// see it. It does not have to be there any more.
pub fn real_name(path: &Path) -> PathBuf {
    let there = path.ancestors().find_map(|above| {
        let real = above.canonicalize().ok()?;
        Some((real, path.strip_prefix(above).ok()?))
    });
    match there {
        // Joined with nothing, a name would end with a slash.
        Some((real, rest)) => plain_name(real).join(rest).components().collect(),
        None => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_names_go_through_no_link_and_need_no_folder() {
        let root = std::env::temp_dir().join(format!("mirk-real-{}", std::process::id()));
        let (folder, link) = (root.join("a folder"), root.join("link"));
        std::fs::create_dir_all(&folder).unwrap();
        let real = plain_name(folder.canonicalize().unwrap());
        assert!(!real.to_string_lossy().contains('?'));
        assert_eq!(real_name(&folder), real);
        assert_eq!(
            real_name(&folder.join("gone/x.txt")),
            real.join("gone").join("x.txt")
        );
        assert_eq!(
            real_name(Path::new("only/a/name")),
            Path::new("only/a/name")
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        // Everybody can make this kind of link.
        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("cmd");
            let made = cmd.args(["/c", "mklink", "/J"]).arg(&link).arg(&folder);
            assert!(made.output().unwrap().status.success());
        }
        assert_eq!(real_name(&link), real);
        assert_eq!(
            real_name(&link.join("gone/x.txt")),
            real.join("gone").join("x.txt")
        );
        #[cfg(windows)]
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn names_for_windows_itself_become_plain() {
        for (name, plain) in [
            (r"\\?\C:\work\a", r"C:\work\a"),
            (r"\\?\UNC\server\share\a", r"\\server\share\a"),
            (r"\\?\Volume{1b2c}\a", r"\\?\Volume{1b2c}\a"),
            (r"C:\work", r"C:\work"),
        ] {
            assert_eq!(plain_name(PathBuf::from(name)), Path::new(plain));
        }
    }

    #[test]
    fn normalizes_roundtrip_between_powershell_gitbash_and_wsl() {
        let win_path = r"C:\Users\Musa\Projects\mirk\src\..\crates\mirk-core";

        let ps = normalize_path_for_dialect(win_path, ShellDialect::PowerShell).unwrap();
        assert_eq!(ps, r"C:\Users\Musa\Projects\mirk\crates\mirk-core");

        let gb = normalize_path_for_dialect(&ps, ShellDialect::GitBash).unwrap();
        assert_eq!(gb, "/c/Users/Musa/Projects/mirk/crates/mirk-core");

        let wsl =
            normalize_path_between_dialects(&gb, ShellDialect::GitBash, ShellDialect::Wsl).unwrap();
        assert_eq!(wsl, "/mnt/c/Users/Musa/Projects/mirk/crates/mirk-core");

        let back_to_ps = normalize_path_for_dialect(&wsl, ShellDialect::PowerShell).unwrap();
        assert_eq!(back_to_ps, r"C:\Users\Musa\Projects\mirk\crates\mirk-core");
    }

    #[test]
    fn detects_path_traversal_and_nul_bytes() {
        assert!(!is_path_hygienic("../../etc/passwd"));
        assert!(!is_path_hygienic("src/\0bad"));
        assert!(is_path_hygienic("/home/user/projects/mirk"));
        assert!(is_path_hygienic(r"D:\Work\mirk"));
    }

    #[test]
    fn hygiene_rejects_parent_segments_even_when_lexically_resolvable() {
        assert!(!is_path_hygienic("/home/u/../../etc"));
        assert!(!is_path_hygienic("/home/u/proj/../other"));
        assert!(!is_path_hygienic(r"C:\Users\x\..\..\Windows"));
        assert!(!is_path_hygienic("a/b/.."));
        // `..` inside a name is fine.
        assert!(is_path_hygienic("/home/u/my..dir/x"));
        assert!(is_path_hygienic("/home/u/..hidden"));
    }

    #[test]
    fn single_letter_posix_roots_are_not_mistaken_for_msys_drives() {
        // Plain POSIX/WSL targets keep `/c/data` untouched (unless the host itself is MSYS).
        if !cfg!(target_os = "windows") && std::env::var_os("MSYSTEM").is_none() {
            assert_eq!(
                normalize_path_for_dialect("/c/data", ShellDialect::Posix).unwrap(),
                "/c/data"
            );
            assert_eq!(
                normalize_path_for_dialect("/a/proj/src", ShellDialect::Wsl).unwrap(),
                "/a/proj/src"
            );
        }
        // Explicit source dialect, or a Windows target, enables the drive reading.
        assert_eq!(
            normalize_path_between_dialects("/c/data", ShellDialect::GitBash, ShellDialect::Posix)
                .unwrap(),
            "/mnt/c/data"
        );
        assert_eq!(
            normalize_path_between_dialects("/c/data", ShellDialect::Posix, ShellDialect::Posix)
                .unwrap(),
            "/c/data"
        );
        assert_eq!(
            normalize_path_for_dialect("/c/data", ShellDialect::PowerShell).unwrap(),
            r"C:\data"
        );
    }

    #[test]
    fn unc_paths_keep_their_server_and_share() {
        assert_eq!(
            normalize_path_for_dialect(r"\\srv\share\dir\file", ShellDialect::PowerShell).unwrap(),
            r"\\srv\share\dir\file"
        );
        assert_eq!(
            normalize_path_for_dialect(r"\\srv\share\dir", ShellDialect::Posix).unwrap(),
            "//srv/share/dir"
        );
        assert!(normalize_path_for_dialect(r"\\srv", ShellDialect::PowerShell).is_err());
    }

    #[test]
    fn rejects_broken_or_dangerous_windows_forms() {
        for bad in [
            r"\\?\C:\Windows",
            r"\\.\COM1",
            "C:foo",
            "C:",
            r"C:\dir\CON",
            r"C:\dir\nul.txt",
            r"C:\file.txt:stream",
            r"C:\dir\name.",
            r"C:\dir\name ",
            " /home/u",
            "/home/u ",
            "/home/u\t",
            "",
            "   ",
            "/home/u\nx",
        ] {
            assert!(
                normalize_path_for_dialect(bad, ShellDialect::PowerShell).is_err(),
                "`{bad:?}` must be rejected"
            );
            assert!(!is_path_hygienic(bad), "`{bad:?}` must not be hygienic");
        }
    }

    #[test]
    fn powershell_quoting_neutralizes_smart_quotes() {
        let evil = "a\u{2019}; calc; \u{2018}b";
        let q = quote_shell_arg(evil, ShellDialect::PowerShell);
        // Every quote character inside the literal is doubled, so the literal never terminates early.
        let inner = &q[1..q.len() - 1];
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if is_powershell_single_quote(c) {
                assert_eq!(chars.next(), Some(c), "undoubled quote in {q:?}");
            }
        }
        assert!(q.starts_with('\'') && q.ends_with('\''));
        assert_eq!(quote_shell_arg("it's", ShellDialect::PowerShell), "'it''s'");
        assert_eq!(quote_shell_arg("a\0b", ShellDialect::PowerShell), "'ab'");
    }

    #[test]
    fn cmd_quoting_escapes_metacharacters() {
        let q = quote_shell_arg("a&b|c%PATH%^d\"e f!", ShellDialect::Cmd);
        assert_eq!(q, "a^&b^|c^%PATH^%^^d^\"e^ f^!");
        assert!(!q.contains('\n'));
        assert_eq!(quote_shell_arg("", ShellDialect::Cmd), "\"\"");
        assert_eq!(quote_shell_arg("x\r\ny", ShellDialect::Cmd), "xy");
    }

    #[test]
    fn posix_quoting_roundtrips_single_quotes() {
        assert_eq!(quote_shell_arg("it's", ShellDialect::Posix), "'it'\"'\"'s'");
        assert_eq!(
            quote_shell_arg("$(rm -rf /)", ShellDialect::Posix),
            "'$(rm -rf /)'"
        );
    }

    #[test]
    fn strict_quoting_rejects_line_breaks_and_nul() {
        assert!(try_quote_shell_arg("a\nb", ShellDialect::Posix).is_err());
        assert!(try_quote_shell_arg("a\0b", ShellDialect::Cmd).is_err());
        assert_eq!(
            try_quote_shell_arg("ok", ShellDialect::Posix).unwrap(),
            "'ok'"
        );
    }
}
