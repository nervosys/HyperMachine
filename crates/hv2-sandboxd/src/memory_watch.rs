//! A measured memory cap for `--backend process`, where the kernel has none.
//!
//! A sandbox's memory is capped by cgroup v2 `memory.max` wherever the
//! daemon has a delegated cgroup (`process_backend`). Where it has none
//! (in a container without cgroup delegation, on a host with no systemd),
//! every [`WATCH_EVERY`] the node adds up the memory each running sandbox's
//! processes hold, and in a sandbox over its size SIGKILLs the process
//! holding the most. The sandbox lives on, as after an out-of-memory kill;
//! open-daytona's memory limit works the same way.
//!
//! What is counted: each process's anonymous and shared-memory resident
//! pages (`RssAnon` + `RssShmem`), so shared libraries and the page cache
//! are not counted once per process. Softer than the kernel's: between two
//! looks a fast allocator can go over by what it allocates in that time,
//! and memory a process maps but has not touched is not seen until it is.
//!
//! Every process in a sandbox descends from the host process its agent was
//! started under (orphans inside are adopted by the agent, PID 1 there).
//! That process and the agent are never the one killed.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;

/// How often each running sandbox's memory is measured.
pub(crate) const WATCH_EVERY: Duration = Duration::from_millis(250);

/// One process: its parent and the bytes counted against its sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proc {
    parent: u32,
    bytes: u64,
}

/// Parse `/proc/<pid>/status`: `PPid`, and `RssAnon` + `RssShmem` in bytes.
/// `None` for a kernel thread or a process gone mid-read.
fn parse_status(status: &str) -> Option<Proc> {
    let mut parent = None;
    let mut kib = 0u64;
    let mut any = false;
    for line in status.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let number = || {
            value
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
        };
        match key {
            "PPid" => parent = number().and_then(|n| u32::try_from(n).ok()),
            "RssAnon" | "RssShmem" => {
                kib += number()?;
                any = true;
            }
            _ => {}
        }
    }
    // A kernel thread has no Rss lines.
    any.then_some(Proc {
        parent: parent?,
        bytes: kib.saturating_mul(1024),
    })
}

/// Every process this daemon can read, by pid.
fn processes() -> HashMap<u32, Proc> {
    let mut all = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return all;
    };
    for entry in dir.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some(p) = std::fs::read_to_string(entry.path().join("status"))
            .ok()
            .as_deref()
            .and_then(parse_status)
        {
            all.insert(pid, p);
        }
    }
    all
}

/// The processes descending from `root` (not `root` itself), with their
/// bytes and whether each is a child of `root` (the agent).
fn descendants(all: &HashMap<u32, Proc>, root: u32) -> Vec<(u32, u64, bool)> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, p) in all {
        children.entry(p.parent).or_default().push(pid);
    }
    let mut found = Vec::new();
    let mut stack: Vec<(u32, bool)> = children
        .get(&root)
        .map(|c| c.iter().map(|&pid| (pid, true)).collect())
        .unwrap_or_default();
    while let Some((pid, agent)) = stack.pop() {
        found.push((pid, all[&pid].bytes, agent));
        if let Some(c) = children.get(&pid) {
            stack.extend(c.iter().map(|&child| (child, false)));
        }
    }
    found
}

/// For a sandbox under `root` given `limit` bytes: `None` within it,
/// otherwise its total and the process to kill (the largest that is not
/// the agent), if there is one.
fn over(all: &HashMap<u32, Proc>, root: u32, limit: u64) -> Option<(u64, Option<(u32, u64)>)> {
    let mut procs = descendants(all, root);
    let total: u64 = procs.iter().map(|&(_, bytes, _)| bytes).sum::<u64>()
        + all.get(&root).map_or(0, |p| p.bytes);
    if total <= limit {
        return None;
    }
    procs.retain(|&(_, _, agent)| !agent);
    let victim = procs
        .into_iter()
        .max_by_key(|&(_, bytes, _)| bytes)
        .map(|(pid, bytes, _)| (pid, bytes));
    Some((total, victim))
}

/// Measure every running namespace sandbox, and in each one over its size
/// kill its largest process.
pub(crate) async fn sweep(state: &Arc<AppState>) {
    let watched: Vec<(String, u32, u64)> = state
        .sandboxes
        .lock()
        .iter()
        .filter_map(|(id, live)| {
            let (pid, limit, _) = live.vm.namespace_process()?;
            Some((id.clone(), pid, limit))
        })
        .collect();
    if watched.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        let all = processes();
        for (id, root, limit) in watched {
            let Some((total, victim)) = over(&all, root, limit) else {
                continue;
            };
            match victim {
                Some((pid, bytes)) => {
                    // SAFETY: kill(2) with a pid read from /proc just now; at
                    // worst it has exited and the call fails with ESRCH.
                    let killed = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } == 0;
                    tracing::warn!(
                        "sandbox {id} holds {total} bytes of memory, over its {limit}; \
                         killed its largest process, {pid} ({bytes} bytes){}",
                        if killed {
                            ""
                        } else {
                            ", which had already gone"
                        }
                    );
                }
                None => tracing::warn!(
                    "sandbox {id} holds {total} bytes of memory, over its {limit}, all in its \
                     agent; nothing killed"
                ),
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_counts_anonymous_and_shared_memory_and_skips_kernel_threads() {
        let status = "Name:\tpython3\nPPid:\t42\nVmRSS:\t  9000 kB\nRssAnon:\t  4000 kB\n\
                      RssFile:\t  4500 kB\nRssShmem:\t   500 kB\n";
        assert_eq!(
            parse_status(status),
            Some(Proc {
                parent: 42,
                bytes: 4500 * 1024
            })
        );
        assert_eq!(parse_status("Name:\tkthreadd\nPPid:\t0\n"), None);
    }

    fn table(rows: &[(u32, u32, u64)]) -> HashMap<u32, Proc> {
        rows.iter()
            .map(|&(pid, parent, bytes)| (pid, Proc { parent, bytes }))
            .collect()
    }

    #[test]
    fn the_largest_process_under_the_root_is_chosen_and_never_the_agent() {
        // 10 is the root, 11 the agent, 12..14 the workload; 99 is elsewhere.
        let all = table(&[
            (10, 1, 1),
            (11, 10, 500),
            (12, 11, 100),
            (13, 12, 300),
            (14, 11, 50),
            (99, 1, 10_000),
        ]);
        assert_eq!(over(&all, 10, 2_000), None);
        assert_eq!(over(&all, 10, 900), Some((951, Some((13, 300)))));
        // Only the agent: over, and nothing to kill.
        let alone = table(&[(10, 1, 1), (11, 10, 500)]);
        assert_eq!(over(&alone, 10, 100), Some((501, None)));
    }

    #[test]
    fn this_process_is_found_under_its_parent() {
        let all = processes();
        let me = std::process::id();
        let parent = all.get(&me).expect("this process").parent;
        assert!(descendants(&all, parent)
            .iter()
            .any(|&(pid, _, _)| pid == me));
    }
}
