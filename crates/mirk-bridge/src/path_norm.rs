use serde::{Deserialize, Serialize};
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedWinOrUnixPath {
    WindowsDrive { drive: char, segments: Vec<String> },
    AbsoluteUnix { segments: Vec<String> },
    Relative { segments: Vec<String> },
}

fn parse_any_path(raw: &str) -> Result<ParsedWinOrUnixPath, PathNormError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PathNormError::EmptyPath);
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\t'))
    {
        return Err(PathNormError::ControlCharacter);
    }

    let unified = trimmed.replace('\\', "/");

    // 1. Windows drive letter: `C:/Users/foo` or `c:`
    let bytes = unified.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = unified[2..].trim_start_matches('/');
        return Ok(ParsedWinOrUnixPath::WindowsDrive {
            drive,
            segments: clean_segments(rest),
        });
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

    // 3. Git Bash / MSYS2 path: `/c/Users/foo` or `/d/work`
    if unified.starts_with('/') && unified.len() >= 2 {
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

/// Normalizes any path (`C:\Users\...`, `/c/Users/...`, `/mnt/c/Users/...`, `/home/...`)
/// into the canonical representation expected by `target` dialect.
pub fn normalize_path_for_dialect(
    raw: &str,
    target: ShellDialect,
) -> Result<String, PathNormError> {
    let parsed = parse_any_path(raw)?;
    match (parsed, target) {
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

/// Safely quotes an arbitrary argument for shell execution without injection vulnerabilities.
pub fn quote_shell_arg(arg: &str, dialect: ShellDialect) -> String {
    match dialect {
        ShellDialect::PowerShell => format!("'{}'", arg.replace('\'', "''")),
        ShellDialect::Cmd => format!("\"{}\"", arg.replace('"', "\"\"")),
        ShellDialect::GitBash | ShellDialect::Wsl | ShellDialect::Posix => {
            format!("'{}'", arg.replace('\'', "'\"'\"'"))
        }
    }
}

/// Checks that a working directory path contains no parent-escape `..` segments or control bytes.
pub fn is_path_hygienic(raw: &str) -> bool {
    match parse_any_path(raw) {
        Ok(ParsedWinOrUnixPath::WindowsDrive { segments, .. })
        | Ok(ParsedWinOrUnixPath::AbsoluteUnix { segments })
        | Ok(ParsedWinOrUnixPath::Relative { segments }) => !segments.iter().any(|s| s == ".."),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_roundtrip_between_powershell_gitbash_and_wsl() {
        let win_path = r"C:\Users\Musa\Projects\mirk\src\..\crates\mirk-core";

        let ps = normalize_path_for_dialect(win_path, ShellDialect::PowerShell).unwrap();
        assert_eq!(ps, r"C:\Users\Musa\Projects\mirk\crates\mirk-core");

        let gb = normalize_path_for_dialect(&ps, ShellDialect::GitBash).unwrap();
        assert_eq!(gb, "/c/Users/Musa/Projects/mirk/crates/mirk-core");

        let wsl = normalize_path_for_dialect(&gb, ShellDialect::Wsl).unwrap();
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
}
