//! One-click install of agent skills from public GitHub repositories (found through DevSly).
//!
//! A skill is a folder that holds a `SKILL.md`. Installing copies those folders, and nothing else,
//! into `.claude/skills/` of a project or of the user's home, where Claude Code picks them up.
//! No code from the repository runs: the archive is read in memory and only regular files inside
//! skill folders are written. Each installed folder gets a small marker naming its source, so
//! Mirk can show what is installed and replace only what it put there itself.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Largest repository archive Mirk downloads.
const MAX_ARCHIVE_BYTES: usize = 40 * 1024 * 1024;
/// Files above this size are left out (videos, datasets); the skill's own text never is.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FILES: usize = 4000;
/// Written into every folder Mirk installs.
pub const MARKER_FILE: &str = ".mirk-skill.json";
/// Downloaded archives are kept this long, so preview then install downloads once.
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

const SCRIPT_EXTENSIONS: &[&str] = &[
    "sh", "bash", "zsh", "ps1", "psm1", "bat", "cmd", "py", "js", "mjs", "cjs", "ts", "rb", "pl",
    "php", "exe", "dll", "so", "dylib", "jar",
];

/// `owner/repo` as GitHub allows it, and nothing that could leave a path or a URL.
pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let part_ok = |s: &str, extra: &str| {
        !s.is_empty()
            && s.len() <= 100
            && !s.starts_with('.')
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    part_ok(owner, "-") && part_ok(name, "-_.")
}

/// One skill found in a repository.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PackagedSkill {
    /// Folder name it installs under (`.claude/skills/<folder>`).
    pub folder: String,
    /// Where it sits in the repository ("" for the root).
    pub path: String,
    /// `name:` from the SKILL.md front matter, else the folder.
    pub name: String,
    pub description: String,
    pub files: usize,
    /// It ships programs or scripts an agent may run later.
    pub has_scripts: bool,
    /// Files left out because they are too large.
    pub skipped_large: usize,
}

/// What `SKILL.md` front matter says about a skill.
fn front_matter(text: &str) -> (Option<String>, Option<String>) {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let block: Vec<&str> = lines.take_while(|l| l.trim() != "---").collect();
    let value_of = |key: &str| -> Option<String> {
        let idx = block.iter().position(|l| {
            l.strip_prefix(key)
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        })?;
        let raw = block[idx]
            .split_once(':')
            .map(|(_, v)| v.trim())
            .unwrap_or("");
        let v = if raw.is_empty() || raw == ">" || raw == "|" || raw == ">-" || raw == "|-" {
            // A folded / literal block: the indented lines that follow.
            block[idx + 1..]
                .iter()
                .take_while(|l| l.starts_with(' ') || l.starts_with('\t') || l.trim().is_empty())
                .map(|l| l.trim())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            raw.trim_matches(|c| c == '"' || c == '\'').to_string()
        };
        let v = v.split_whitespace().collect::<Vec<_>>().join(" ");
        (!v.is_empty()).then_some(v)
    };
    (value_of("name"), value_of("description"))
}

/// A folder name that is safe on every system and readable in `.claude/skills/`.
fn safe_folder(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches(|c| c == '-' || c == '.').to_string();
    if s.is_empty() {
        "skill".into()
    } else {
        s.chars().take(80).collect()
    }
}

fn is_script(path: &str) -> bool {
    path.rsplit_once('.')
        .map(|(_, ext)| SCRIPT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// The files of one repository, read from GitHub's ZIP archive.
pub struct RepoArchive {
    pub repo: String,
    /// Path relative to the repository root → contents.
    files: BTreeMap<String, Vec<u8>>,
    /// Paths of files left out for size.
    large: Vec<String>,
}

impl RepoArchive {
    pub fn from_zip(repo: &str, bytes: &[u8]) -> Result<Self> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
            .context("GitHub did not send a readable ZIP archive")?;
        let mut files = BTreeMap::new();
        let mut large = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            // Links could point anywhere on this computer: never followed, never written.
            if entry
                .unix_mode()
                .is_some_and(|m| m & 0o170_000 == 0o120_000)
            {
                continue;
            }
            let Some(path) = entry.enclosed_name() else {
                continue;
            };
            // GitHub wraps everything in "<repo>-<ref>/".
            let parts: Vec<String> = path
                .components()
                .skip(1)
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            if parts.is_empty() || parts.iter().any(|p| p == ".git") {
                continue;
            }
            let rel = parts.join("/");
            if entry.size() > MAX_FILE_BYTES {
                large.push(rel);
                continue;
            }
            if files.len() >= MAX_FILES {
                bail!("{repo} has more than {MAX_FILES} files. Install it by hand from GitHub.");
            }
            let mut buf = Vec::new();
            (&mut entry)
                .take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut buf)?;
            if buf.len() as u64 > MAX_FILE_BYTES {
                large.push(rel);
                continue;
            }
            files.insert(rel, buf);
        }
        Ok(Self {
            repo: repo.to_string(),
            files,
            large,
        })
    }

    fn repo_name(&self) -> &str {
        self.repo.split_once('/').map_or(&*self.repo, |(_, r)| r)
    }

    /// Paths of a skill folder's files, relative to that folder.
    fn files_under<'a>(&'a self, dir: &'a str) -> impl Iterator<Item = (&'a str, &'a [u8])> + 'a {
        self.files.iter().filter_map(move |(p, data)| {
            let rel = if dir.is_empty() {
                p.as_str()
            } else {
                p.strip_prefix(dir)?.strip_prefix('/')?
            };
            // Repository plumbing is not part of a root-level skill.
            if dir.is_empty() && (rel.starts_with(".github/") || rel == MARKER_FILE) {
                return None;
            }
            (rel != MARKER_FILE).then_some((rel, data.as_slice()))
        })
    }

    /// Every skill in the repository: each folder with a `SKILL.md` that is not inside another.
    pub fn skills(&self) -> Vec<PackagedSkill> {
        let mut dirs: Vec<String> = self
            .files
            .keys()
            .filter_map(|p| {
                let (dir, file) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
                file.eq_ignore_ascii_case("SKILL.md")
                    .then(|| dir.to_string())
            })
            .collect();
        dirs.sort();
        let mut kept: Vec<String> = Vec::new();
        for d in dirs {
            let inside = kept
                .iter()
                .any(|k| k.is_empty() || d.starts_with(&format!("{k}/")));
            if !inside {
                kept.push(d);
            }
        }
        let mut used: HashMap<String, usize> = HashMap::new();
        kept.into_iter()
            .map(|dir| {
                let skill_md = self
                    .files
                    .iter()
                    .find(|(p, _)| {
                        let (d, f) = p.rsplit_once('/').unwrap_or(("", p.as_str()));
                        d == dir && f.eq_ignore_ascii_case("SKILL.md")
                    })
                    .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
                    .unwrap_or_default();
                let (name, description) = front_matter(&skill_md);
                let base = if dir.is_empty() {
                    self.repo_name().to_string()
                } else {
                    dir.rsplit('/').next().unwrap_or(&dir).to_string()
                };
                let mut folder = safe_folder(&base);
                let n = used.entry(folder.clone()).or_insert(0);
                *n += 1;
                if *n > 1 {
                    folder = format!("{folder}-{n}");
                }
                let files: Vec<&str> = self.files_under(&dir).map(|(p, _)| p).collect();
                let prefix = if dir.is_empty() {
                    String::new()
                } else {
                    format!("{dir}/")
                };
                PackagedSkill {
                    name: name.unwrap_or_else(|| folder.clone()),
                    description: description.unwrap_or_default().chars().take(300).collect(),
                    has_scripts: files.iter().any(|p| is_script(p)),
                    skipped_large: self
                        .large
                        .iter()
                        .filter(|p| prefix.is_empty() || p.starts_with(&prefix))
                        .count(),
                    files: files.len(),
                    folder,
                    path: dir,
                }
            })
            .collect()
    }

    /// The license named in the repository's LICENSE file, if it has one.
    pub fn license(&self) -> Option<String> {
        let (_, data) = self.files.iter().find(|(p, _)| {
            !p.contains('/') && {
                let up = p.to_ascii_uppercase();
                up.starts_with("LICENSE") || up.starts_with("LICENCE") || up.starts_with("COPYING")
            }
        })?;
        let text = String::from_utf8_lossy(data);
        let head: String = text.chars().take(600).collect::<String>().to_lowercase();
        let known = [
            ("mit license", "MIT"),
            ("apache license", "Apache-2.0"),
            ("gnu affero general public license", "AGPL-3.0"),
            ("gnu lesser general public license", "LGPL"),
            ("gnu general public license", "GPL"),
            ("mozilla public license", "MPL-2.0"),
            ("bsd 3-clause", "BSD-3-Clause"),
            ("bsd 2-clause", "BSD-2-Clause"),
            ("the unlicense", "Unlicense"),
            ("creative commons", "Creative Commons"),
            ("isc license", "ISC"),
        ];
        Some(
            known
                .iter()
                .find(|(needle, _)| head.contains(needle))
                .map(|(_, id)| (*id).to_string())
                .unwrap_or_else(|| "See LICENSE".to_string()),
        )
    }

    /// Copies the chosen skills (all when `folders` is empty) into `target` (a `skills` dir).
    pub fn install(
        &self,
        folders: &[String],
        target: &Path,
        replace: bool,
    ) -> Result<Vec<InstallOutcome>> {
        let skills = self.skills();
        if skills.is_empty() {
            bail!(
                "{} has no SKILL.md, so there is nothing to install.",
                self.repo
            );
        }
        let chosen: Vec<&PackagedSkill> = skills
            .iter()
            .filter(|s| folders.is_empty() || folders.contains(&s.folder))
            .collect();
        if chosen.is_empty() {
            bail!("None of the chosen skills are in {}.", self.repo);
        }
        std::fs::create_dir_all(target)
            .with_context(|| format!("Cannot create {}", target.display()))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let mut out = Vec::new();
        for skill in chosen {
            let dest = target.join(&skill.folder);
            let status = if dest.exists() {
                let ours = read_marker(&dest).is_some_and(|m| m.repo == self.repo);
                if !replace {
                    out.push(InstallOutcome::new(skill, &dest, "already_installed"));
                    continue;
                }
                if !ours {
                    // Someone else's skill (or another repository's) with the same name.
                    out.push(InstallOutcome::new(skill, &dest, "name_taken"));
                    continue;
                }
                "updated"
            } else {
                "installed"
            };
            // Written beside the destination first, so a failed copy never leaves half a skill.
            let staging = target.join(format!(".{}.mirk-tmp", skill.folder));
            let _ = std::fs::remove_dir_all(&staging);
            let write = || -> Result<()> {
                for (rel, data) in self.files_under(&skill.path) {
                    let path = rel
                        .split('/')
                        .fold(staging.clone(), |acc, part| acc.join(part));
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, data)
                        .with_context(|| format!("Cannot write {}", path.display()))?;
                }
                let marker = SkillMarker {
                    repo: self.repo.clone(),
                    path: skill.path.clone(),
                    installed_at: now,
                };
                std::fs::write(
                    staging.join(MARKER_FILE),
                    serde_json::to_vec_pretty(&marker)?,
                )?;
                if dest.exists() {
                    std::fs::remove_dir_all(&dest)
                        .with_context(|| format!("Cannot replace {}", dest.display()))?;
                }
                std::fs::rename(&staging, &dest)
                    .with_context(|| format!("Cannot move the skill into {}", dest.display()))?;
                Ok(())
            };
            if let Err(err) = write() {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(err);
            }
            out.push(InstallOutcome::new(skill, &dest, status));
        }
        Ok(out)
    }
}

/// Result for one skill of an install.
#[derive(Debug, Clone, Serialize)]
pub struct InstallOutcome {
    pub folder: String,
    pub name: String,
    pub dir: String,
    /// `installed`, `updated`, `already_installed` or `name_taken`.
    pub status: &'static str,
}

impl InstallOutcome {
    fn new(skill: &PackagedSkill, dest: &Path, status: &'static str) -> Self {
        Self {
            folder: skill.folder.clone(),
            name: skill.name.clone(),
            dir: dest.display().to_string(),
            status,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SkillMarker {
    repo: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    installed_at: i64,
}

fn read_marker(dir: &Path) -> Option<SkillMarker> {
    serde_json::from_slice(&std::fs::read(dir.join(MARKER_FILE)).ok()?).ok()
}

/// A skill folder found in a `skills` directory.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct InstalledSkill {
    pub folder: String,
    /// The repository it came from, when Mirk installed it.
    pub repo: Option<String>,
    pub skill_md: String,
}

/// Skills in a `skills` directory (Mirk's and the user's own).
pub fn installed_in(skills_dir: &Path) -> Vec<InstalledSkill> {
    let Ok(rd) = std::fs::read_dir(skills_dir) else {
        return Vec::new();
    };
    let mut out: Vec<InstalledSkill> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let folder = e.file_name().to_string_lossy().into_owned();
            if folder.starts_with('.') {
                return None;
            }
            let dir = e.path();
            let skill_md = dir.join("SKILL.md");
            if !skill_md.is_file() {
                return None;
            }
            Some(InstalledSkill {
                repo: read_marker(&dir).map(|m| m.repo),
                skill_md: skill_md.display().to_string(),
                folder,
            })
        })
        .collect();
    out.sort_by(|a, b| a.folder.cmp(&b.folder));
    out
}

/// `<project>/.claude/skills` or `<home>/.claude/skills`.
pub fn skills_dir(root: &Path) -> PathBuf {
    root.join(".claude").join("skills")
}

type Cache = Mutex<HashMap<String, (Instant, Arc<RepoArchive>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Downloads `owner/repo` from GitHub (default branch) and reads it, or reuses a recent copy.
pub async fn fetch_repo(http: &reqwest::Client, repo: &str) -> Result<Arc<RepoArchive>> {
    if !valid_repo(repo) {
        bail!("'{repo}' is not a GitHub repository name (owner/repo).");
    }
    let key = repo.to_ascii_lowercase();
    if let Ok(mut c) = cache().lock() {
        c.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if let Some((_, a)) = c.get(&key) {
            return Ok(a.clone());
        }
    }
    let url = format!("https://codeload.github.com/{repo}/zip/HEAD");
    let mut resp = http
        .get(&url)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .context("Could not reach GitHub")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        bail!("GitHub has no public repository {repo}.");
    }
    if !resp.status().is_success() {
        bail!("GitHub answered {} for {repo}.", resp.status());
    }
    if resp
        .content_length()
        .is_some_and(|n| n as usize > MAX_ARCHIVE_BYTES)
    {
        bail!("{repo} is larger than 40 MB. Install it by hand from GitHub.");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("The download from GitHub broke off")?
    {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_ARCHIVE_BYTES {
            bail!("{repo} is larger than 40 MB. Install it by hand from GitHub.");
        }
    }
    let name = repo.to_string();
    let archive = tokio::task::spawn_blocking(move || RepoArchive::from_zip(&name, &bytes))
        .await
        .context("Reading the archive stopped")??;
    let archive = Arc::new(archive);
    if let Ok(mut c) = cache().lock() {
        c.insert(key, (Instant::now(), archive.clone()));
    }
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            for (path, body) in entries {
                zw.start_file(*path, opts).unwrap();
                zw.write_all(body.as_bytes()).unwrap();
            }
            zw.finish().unwrap();
        }
        buf
    }

    const SKILL_A: &str =
        "---\nname: deck-builder\ndescription: >\n  Builds a pitch deck\n  in ten slides.\n---\n# Deck";

    fn sample() -> RepoArchive {
        RepoArchive::from_zip(
            "acme/startup-skills",
            &zip_of(&[
                ("startup-skills-HEAD/README.md", "readme"),
                ("startup-skills-HEAD/LICENSE", "MIT License\n\nCopyright"),
                ("startup-skills-HEAD/deck/SKILL.md", SKILL_A),
                ("startup-skills-HEAD/deck/templates/base.html", "<html>"),
                (
                    "startup-skills-HEAD/deck/examples/SKILL.md",
                    "---\nname: nested\n---",
                ),
                (
                    "startup-skills-HEAD/tools/market/SKILL.md",
                    "---\nname: \"market-sizer\"\ndescription: 'TAM, SAM, SOM'\n---",
                ),
                ("startup-skills-HEAD/tools/market/calc.py", "print(1)"),
                ("startup-skills-HEAD/.git/config", "x"),
            ]),
        )
        .unwrap()
    }

    #[test]
    fn finds_each_skill_folder_with_what_its_front_matter_says() {
        let a = sample();
        let skills = a.skills();
        assert_eq!(skills.len(), 2, "{skills:?}");
        let deck = &skills[0];
        assert_eq!(deck.folder, "deck");
        assert_eq!(deck.name, "deck-builder");
        assert_eq!(deck.description, "Builds a pitch deck in ten slides.");
        // The nested SKILL.md is part of the deck skill, not a skill of its own.
        assert_eq!(deck.files, 3);
        assert!(!deck.has_scripts);
        let market = &skills[1];
        assert_eq!(market.folder, "market");
        assert_eq!(market.name, "market-sizer");
        assert_eq!(market.description, "TAM, SAM, SOM");
        assert!(market.has_scripts);
        assert_eq!(a.license().as_deref(), Some("MIT"));
    }

    #[test]
    fn a_root_level_skill_installs_under_the_repository_name() {
        let a = RepoArchive::from_zip(
            "me/Solo Skill",
            &zip_of(&[
                ("x-HEAD/SKILL.md", "---\nname: solo\n---"),
                ("x-HEAD/.github/workflows/ci.yml", "on: push"),
                ("x-HEAD/notes.md", "n"),
            ]),
        )
        .unwrap();
        let s = a.skills();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].folder, "Solo-Skill");
        assert_eq!(s[0].files, 2, "CI files are not part of the skill");
        assert!(a.license().is_none());
    }

    #[test]
    fn install_copies_only_skill_folders_and_never_overwrites_a_strangers_skill() {
        let tmp = std::env::temp_dir().join(format!(
            "mirk-skill-install-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = skills_dir(&tmp);
        let a = sample();

        let first = a.install(&[], &target, false).unwrap();
        assert_eq!(
            first.iter().map(|o| o.status).collect::<Vec<_>>(),
            vec!["installed", "installed"]
        );
        assert!(target.join("deck").join("SKILL.md").is_file());
        assert!(target
            .join("deck")
            .join("templates")
            .join("base.html")
            .is_file());
        assert!(target.join("market").join("calc.py").is_file());
        assert!(!target.join("README.md").exists());
        assert!(!target.join(".deck.mirk-tmp").exists());

        let listed = installed_in(&target);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].repo.as_deref(), Some("acme/startup-skills"));

        // Again: nothing changes unless asked to replace.
        let again = a.install(&["deck".into()], &target, false).unwrap();
        assert_eq!(again[0].status, "already_installed");
        let updated = a.install(&["deck".into()], &target, true).unwrap();
        assert_eq!(updated[0].status, "updated");

        // A skill the user made with the same name is never replaced.
        let own = target.join("market");
        std::fs::remove_file(own.join(MARKER_FILE)).unwrap();
        let clash = a.install(&["market".into()], &target, true).unwrap();
        assert_eq!(clash[0].status, "name_taken");
        assert!(own.join("calc.py").is_file());
        assert_eq!(installed_in(&target)[1].repo, None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn repository_names_are_checked_before_any_request() {
        assert!(valid_repo("lackeyjb/playwright-skill"));
        assert!(valid_repo("Jakeschincariol/seed-skill"));
        assert!(valid_repo("a-b/c.d_e"));
        assert!(!valid_repo("../etc"));
        assert!(!valid_repo("a/../b"));
        assert!(!valid_repo("a/.git"));
        assert!(!valid_repo("a/b/c"));
        assert!(!valid_repo("a b/c"));
        assert!(!valid_repo("owner"));
    }
}
