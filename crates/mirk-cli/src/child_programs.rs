//! What the helpers of Mirk started themselves, found through Windows' own process list. Mirk stops
//! its helpers when it quits; this ends what they leave behind, such as a server that was started in
//! Mirk's terminal. A browser or an editor that Mirk opened for the person is not a helper: Mirk
//! does not stop it, and so nothing below it is touched either.

use mirk_bridge::sdk_bin::kill_process_tree;
use winsafe::{co, HPROCESS, HPROCESSLIST};

/// The browser parts of the window end together with it.
const BROWSER: &str = "msedgewebview2.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Program {
    pid: u32,
    parent: u32,
    name: String,
    /// `None` when Windows does not tell, which it does for all programs of the same user.
    started: Option<u64>,
}

/// A program below one of the programs that Mirk started directly.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Grandchild {
    helper: Program,
    program: Program,
}

/// What runs below the helpers of this process now.
pub struct ChildPrograms(Vec<Grandchild>);

impl ChildPrograms {
    pub fn running() -> Self {
        Self(grandchildren(&list(), std::process::id()))
    }

    /// Ends the programs whose helper was stopped in the meantime.
    pub fn stop_leftovers(&self) {
        for program in leftovers(&self.0, &list()) {
            kill_process_tree(program.pid);
        }
    }
}

fn leftovers<'a>(before: &'a [Grandchild], now: &[Program]) -> Vec<&'a Program> {
    before
        .iter()
        .filter(|entry| !now.contains(&entry.helper) && now.contains(&entry.program))
        .map(|entry| &entry.program)
        .collect()
}

fn started(pid: u32) -> Option<u64> {
    let access = co::PROCESS::QUERY_LIMITED_INFORMATION;
    let process = HPROCESS::OpenProcess(access, false, pid).ok()?;
    let (created, ..) = process.GetProcessTimes().ok()?;
    Some(created.into())
}

fn list() -> Vec<Program> {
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
            started: started(entry.th32ProcessID),
        })
        .collect()
}

/// The programs `parent` started. Windows reuses process ids: a program that is older than its
/// "parent" was started by an earlier owner of that id and has nothing to do with Mirk.
fn children<'a>(all: &'a [Program], parent: &Program) -> Vec<&'a Program> {
    all.iter()
        .filter(|p| p.parent == parent.pid && p.pid != parent.pid)
        .filter(|p| matches!((p.started, parent.started), (Some(c), Some(p)) if c >= p))
        .filter(|p| !p.name.eq_ignore_ascii_case(BROWSER))
        .collect()
}

fn grandchildren(all: &[Program], root: u32) -> Vec<Grandchild> {
    let mut found: Vec<Grandchild> = Vec::new();
    let Some(root) = all.iter().find(|p| p.pid == root) else {
        return found;
    };
    for helper in children(all, root) {
        let mut parents = vec![helper];
        while let Some(parent) = parents.pop() {
            for program in children(all, parent) {
                if program.pid == root.pid || found.iter().any(|f| f.program == *program) {
                    continue;
                }
                found.push(Grandchild {
                    helper: helper.clone(),
                    program: program.clone(),
                });
                parents.push(program);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(pid: u32, parent: u32, name: &str, started: u64) -> Program {
        Program {
            pid,
            parent,
            name: name.to_string(),
            started: Some(started),
        }
    }

    fn machine() -> Vec<Program> {
        vec![
            program(4, 0, "System", 1),
            program(10, 4, "Mirk-Studio.exe", 100),
            program(11, 10, "powershell.exe", 110),
            program(12, 11, "cmd.exe", 120),
            program(13, 12, "node.exe", 125),
            program(14, 10, "msedgewebview2.exe", 105),
            program(15, 14, "msedgewebview2.exe", 106),
            program(16, 11, "older.exe", 50),
            program(17, 4, "neighbour.exe", 130),
            program(20, 10, "chrome.exe", 140),
            program(21, 20, "chrome.exe", 141),
            Program {
                started: None,
                ..program(18, 11, "unknown.exe", 0)
            },
        ]
    }

    fn pids_after(stopped: &[u32]) -> Vec<u32> {
        let before = grandchildren(&machine(), 10);
        let mut now = machine();
        now.retain(|p| !stopped.contains(&p.pid));
        let mut pids: Vec<u32> = leftovers(&before, &now).iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        pids
    }

    #[test]
    fn what_a_stopped_helper_started_is_left_over() {
        assert_eq!(pids_after(&[11]), [12, 13]);
        assert_eq!(pids_after(&[11, 12]), [13]);
        assert!(pids_after(&[11, 12, 13]).is_empty());
        assert!(grandchildren(&machine(), 99).is_empty());
    }

    #[test]
    fn a_browser_opened_for_the_person_stays() {
        // Mirk does not stop it, so it is no leftover.
        assert!(!pids_after(&[11]).contains(&20));
        assert!(!pids_after(&[11]).contains(&21));
        assert!(pids_after(&[]).is_empty());
    }

    #[test]
    fn a_reused_process_id_is_another_program() {
        let before = grandchildren(&machine(), 10);
        let now = [program(13, 4, "node.exe", 900)];
        assert!(leftovers(&before, &now).is_empty());
    }

    #[test]
    fn windows_lists_this_process_with_its_start() {
        let me = std::process::id();
        let all = list();
        let found = all.iter().find(|p| p.pid == me).unwrap();
        assert!(found.started.is_some());
    }
}
