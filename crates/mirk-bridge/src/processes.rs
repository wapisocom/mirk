//! The programs that run on this computer, from Windows' own process list, and stopping one of them
//! together with everything below it. No other program is started for it: a hidden PowerShell that
//! looks for programs and ends them is what an antivirus program takes for an attack.

use std::collections::BTreeMap;
use std::time::Duration;
use winsafe::{co, HPROCESS, HPROCESSLIST};

/// How often [`stop_tree`] looks for what was started in the meantime.
const ROUNDS: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
    /// `None` when Windows does not tell, which it does for all programs of the same user.
    pub started: Option<u64>,
    /// A program that has ended is still listed while another one keeps a handle of it.
    pub has_ended: bool,
}

/// All programs. Empty when Windows gives no list.
pub fn list() -> Vec<Program> {
    let Ok(mut snapshot) = HPROCESSLIST::CreateToolhelp32Snapshot(co::TH32CS::SNAPPROCESS, None)
    else {
        return Vec::new();
    };
    let programs = snapshot.iter_processes().map_while(Result::ok);
    programs
        .map(|entry| Program {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: entry.szExeFile(),
            started: open(entry.th32ProcessID, co::PROCESS::QUERY_LIMITED_INFORMATION)
                .and_then(|process| started(&process)),
            has_ended: entry.cntThreads == 0,
        })
        .collect()
}

/// Where the program lies, if Windows tells.
pub fn path(pid: u32) -> Option<String> {
    let process = open(pid, co::PROCESS::QUERY_LIMITED_INFORMATION)?;
    let path = process.QueryFullProcessImageName(co::PROCESS_NAME::WIN32);
    path.ok()
}

fn open(
    pid: u32,
    access: co::PROCESS,
) -> Option<impl std::ops::Deref<Target = HPROCESS> + 'static> {
    HPROCESS::OpenProcess(access, false, pid).ok()
}

fn started(process: &HPROCESS) -> Option<u64> {
    let (created, ..) = process.GetProcessTimes().ok()?;
    Some(created.into())
}

/// Stops `pid` and everything below it, from the outside in: a shell whose current command is ended
/// first goes on with its next one. Then it looks again, for what was started during the stop.
pub fn stop_tree(pid: u32) {
    let all = list();
    if let Some(root) = all.iter().find(|p| p.pid == pid).cloned() {
        stop_below(&root, all);
    }
}

/// Like [`stop_tree`] for a program from an earlier list. Nothing happens when its id belongs to
/// another program by now.
pub fn stop_tree_of(program: &Program) {
    let all = list();
    if all.contains(program) {
        stop_below(program, all);
    }
}

fn stop_below(root: &Program, mut all: Vec<Program>) {
    let own = std::process::id();
    let Some(since) = root.started.filter(|_| root.pid != own && !root.has_ended) else {
        return;
    };
    let mut stopped = BTreeMap::from([(root.pid, since)]);
    stop(root.pid, since);
    for _ in 0..ROUNDS {
        let found = below(&all, &stopped, own);
        for &(pid, since) in &found {
            stop(pid, since);
        }
        let is_new = !found.is_empty();
        stopped.extend(found);
        std::thread::sleep(Duration::from_millis(20));
        all = list();
        if !is_new && below(&all, &stopped, own).is_empty() {
            break;
        }
    }
}

/// Stops the program with this id, unless the id belongs to another one by now.
fn stop(pid: u32, since: u64) {
    let access = co::PROCESS::TERMINATE | co::PROCESS::QUERY_LIMITED_INFORMATION;
    if let Some(process) = open(pid, access).filter(|p| started(p) == Some(since)) {
        let _ = process.TerminateProcess(1);
    }
}

/// What the stopped programs (id and start) have started and what is below that, parents first.
fn below(all: &[Program], stopped: &BTreeMap<u32, u64>, own: u32) -> Vec<(u32, u64)> {
    let mut parents: Vec<(u32, u64)> = stopped.iter().map(|(&pid, &since)| (pid, since)).collect();
    let mut found = Vec::new();
    let mut next = 0;
    while next < parents.len() {
        let parent = parents[next];
        next += 1;
        for program in all.iter().filter(|p| p.parent == parent.0 && !p.has_ended) {
            let Some(since) = program.started.filter(|_| program.pid != own) else {
                continue;
            };
            let entry = (program.pid, since);
            if is_child(all, program, parent) && !parents.contains(&entry) {
                parents.push(entry);
                found.push(entry);
            }
        }
    }
    found
}

/// Windows reuses process ids. A program that is older than its "parent" was started by an earlier
/// owner of that id, and one that is younger than the id's present owner by that one.
fn is_child(all: &[Program], program: &Program, parent: (u32, u64)) -> bool {
    let of_other = all
        .iter()
        .any(|p| p.pid == parent.0 && p.started != Some(parent.1) && p.started <= program.started);
    program.started >= Some(parent.1) && !of_other
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn program(pid: u32, parent: u32, started: u64) -> Program {
        Program {
            pid,
            parent,
            name: format!("{pid}.exe"),
            started: Some(started),
            has_ended: false,
        }
    }

    #[test]
    fn only_what_the_stopped_programs_started_is_below_them() {
        let all = [
            program(10, 1, 100),
            program(11, 10, 110),
            program(12, 11, 120),
            // Started by an earlier owner of the id.
            program(13, 10, 50),
            // Mirk itself.
            program(14, 10, 130),
            program(15, 1, 140),
            Program {
                started: None,
                ..program(16, 10, 0)
            },
            Program {
                has_ended: true,
                ..program(17, 10, 150)
            },
        ];
        let stopped = BTreeMap::from([(10, 100)]);
        assert_eq!(below(&all, &stopped, 14), [(11, 110), (12, 120)]);
        assert!(below(&all, &BTreeMap::from([(99, 1)]), 14).is_empty());
        // The stopped programs are gone, and one that is left started another one.
        let later = [program(18, 12, 160)];
        let stopped = BTreeMap::from([(10, 100), (11, 110), (12, 120)]);
        assert_eq!(below(&later, &stopped, 14), [(18, 160)]);
        // The id belongs to somebody else by now.
        let reused = [program(12, 1, 155), program(18, 12, 160)];
        assert!(below(&reused, &stopped, 14).is_empty());
    }

    #[test]
    fn this_program_is_listed_with_its_start_and_place() {
        let me = std::process::id();
        let all = list();
        let found = all.iter().find(|p| p.pid == me).unwrap();
        assert!(found.started.is_some() && !found.has_ended);
        let here = path(me).unwrap().to_lowercase();
        assert!(here.ends_with(&found.name.to_lowercase()), "{here}");
        // Mirk never stops itself.
        stop_tree(me);
    }

    /// A program keeps its file open, and Windows does not delete such a file.
    fn ends(file: &std::path::Path) -> bool {
        (0..100).any(|_| {
            let is_gone = std::fs::remove_file(file).is_ok();
            if !is_gone {
                std::thread::sleep(Duration::from_millis(50));
            }
            is_gone
        })
    }

    #[test]
    fn a_shell_ends_with_all_its_programs_and_starts_no_next_one() {
        let dir = std::env::temp_dir().join(format!("mirk-tree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = "@start \"\" /b cmd /c \"ping -n 900 127.0.0.1 > beside.txt\"\r\n\
                      @cmd /c \"ping -n 900 127.0.0.1 > first.txt\"\r\n\
                      @ping -n 900 127.0.0.1 > next.txt\r\n";
        let work = dir.join("work.cmd");
        std::fs::write(&work, script).unwrap();
        let mut cmd = std::process::Command::new("cmd.exe");
        cmd.arg("/c").arg(work).current_dir(&dir);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::sdk_bin::apply_no_window_std(&mut cmd);
        let mut shell = cmd.spawn().unwrap();
        let both = || dir.join("beside.txt").exists() && dir.join("first.txt").exists();
        let works = (0..200).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            both()
        });
        stop_tree(shell.id());
        let _ = shell.wait();
        assert!(works, "the shell did its work");
        assert!(ends(&dir.join("beside.txt")) && ends(&dir.join("first.txt")));
        assert!(!dir.join("next.txt").exists(), "no next command");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
