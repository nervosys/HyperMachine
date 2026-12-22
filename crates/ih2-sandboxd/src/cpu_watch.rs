//! A measured CPU cap for `--backend process`, where the kernel has none.
//!
//! A sandbox's cores are capped by cgroup v2 `cpu.max` wherever the daemon
//! has a delegated cgroup with the `cpu` controller (`process_backend`).
//! Where it has none, every [`WATCH_EVERY`] the node adds up the CPU time of
//! each running sandbox's processes and keeps a running debt against its
//! cores: while the sandbox owes time, every process in it but its agent is
//! stopped (`SIGSTOP`), and once it has paid it back they go on (`SIGCONT`).
//! Over a few tenths of a second the sandbox gets its cores and no more,
//! the way `cpulimit` caps a process. Its agent is never stopped, so exec
//! and file calls are answered meanwhile; their own work is slowed with the
//! rest.
//!
//! A parent that waits on a child does not see the stops: `waitpid` reports
//! them only to a caller that asks (`WUNTRACED`), which a shell asks for
//! only with job control, off in `sh -c`. Softer than `cpu.max`: a sandbox
//! can run over by up to a tick's worth before it is stopped, and time is
//! measured in the kernel's clock ticks (10 ms).
//!
//! Counted per process: `utime + stime + cutime + cstime`, so a child that
//! has exited and been reaped is counted once, in the process that reaped
//! it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;

/// How often each running sandbox's CPU time is measured and its debt
/// settled.
pub(crate) const WATCH_EVERY: Duration = Duration::from_millis(100);

/// Parse `/proc/<pid>/stat`: the parent, and the CPU time in clock ticks of
/// the process and its reaped children. The command name, in parentheses,
/// may itself hold spaces and parentheses, so fields are counted from the
/// last `)`.
fn parse_stat(stat: &str) -> Option<(u32, u64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // After the name: state (3), ppid (4), ... utime (14) to cstime (17).
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let parent = fields.get(1)?.parse().ok()?;
    let mut ticks = 0u64;
    for field in fields.get(11..15)? {
        ticks += field.parse::<i64>().ok()?.max(0) as u64;
    }
    Some((parent, ticks))
}

/// Every process this daemon can read: parent and CPU ticks, by pid.
fn processes() -> HashMap<u32, (u32, u64)> {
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
        if let Some(p) = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .as_deref()
            .and_then(parse_stat)
        {
            all.insert(pid, p);
        }
    }
    all
}

/// A sandbox's processes under `root`: its total CPU ticks (`root`
/// included), and the pids that may be stopped (all but `root` and its
/// children, the agent).
fn tree(all: &HashMap<u32, (u32, u64)>, root: u32) -> (u64, Vec<u32>) {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, &(parent, _)) in all {
        children.entry(parent).or_default().push(pid);
    }
    let mut total = all.get(&root).map_or(0, |&(_, ticks)| ticks);
    let mut workload = Vec::new();
    let mut stack: Vec<(u32, bool)> = children
        .get(&root)
        .map(|c| c.iter().map(|&pid| (pid, true)).collect())
        .unwrap_or_default();
    while let Some((pid, agent)) = stack.pop() {
        total += all[&pid].1;
        if !agent {
            workload.push(pid);
        }
        if let Some(c) = children.get(&pid) {
            stack.extend(c.iter().map(|&child| (child, false)));
        }
    }
    (total, workload)
}

/// One sandbox's account between ticks.
#[derive(Debug, Default)]
struct Account {
    /// Its CPU ticks at the last look.
    last: u64,
    /// Ticks used beyond its cores, not yet paid back; at least minus one
    /// tick's allowance, so idle time is not saved up for a burst.
    debt: f64,
    /// The processes stopped for it.
    stopped: HashSet<u32>,
    /// Whether it has ever been stopped, so that is said once.
    said: bool,
}

impl Account {
    /// Settle one tick: `used` ticks against `allowance`. Whether the
    /// sandbox now owes time.
    fn settle(&mut self, used: u64, allowance: f64) -> bool {
        self.debt = (self.debt + used as f64 - allowance).max(-allowance);
        self.debt > 0.0
    }
}

fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: kill(2) with a pid read from /proc this tick; at worst it has
    // exited and the call fails with ESRCH.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

/// Measure every running namespace sandbox and stop or go on with each.
fn tick(state: &AppState, accounts: &mut HashMap<String, Account>, clock_ticks: f64) {
    let watched: Vec<(String, u32, u32)> = state
        .sandboxes
        .lock()
        .iter()
        .filter_map(|(id, live)| {
            let (pid, _, cpus) = live.vm.namespace_process()?;
            Some((id.clone(), pid, cpus))
        })
        .collect();
    // A sandbox gone (deleted, paused): its processes went with it.
    accounts.retain(|id, _| watched.iter().any(|(w, _, _)| w == id));
    if watched.is_empty() {
        return;
    }
    let all = processes();
    for (id, root, cpus) in watched {
        let (total, workload) = tree(&all, root);
        let account = accounts.entry(id.clone()).or_insert_with(|| Account {
            last: total,
            ..Account::default()
        });
        let used = total.saturating_sub(account.last);
        account.last = total;
        let allowance = f64::from(cpus.max(1)) * WATCH_EVERY.as_secs_f64() * clock_ticks;
        if account.settle(used, allowance) {
            if !account.said {
                account.said = true;
                tracing::info!(
                    "sandbox {id} is over its {cpus} cores; its processes are paused while it is"
                );
            }
            // Including any started since the last tick.
            for pid in workload {
                if account.stopped.insert(pid) {
                    signal(pid, libc::SIGSTOP);
                }
            }
        } else {
            for pid in account.stopped.drain() {
                signal(pid, libc::SIGCONT);
            }
        }
    }
}

/// Run the watch for as long as the daemon runs, on a thread of its own: a
/// tick reads `/proc` and must not wait behind the runtime's other work.
pub(crate) fn start(state: Arc<AppState>) {
    // SAFETY: sysconf has no preconditions.
    let clock_ticks = match unsafe { libc::sysconf(libc::_SC_CLK_TCK) } {
        n if n > 0 => n as f64,
        _ => 100.0,
    };
    let spawned = std::thread::Builder::new()
        .name("cpu-watch".into())
        .spawn(move || {
            let mut accounts = HashMap::new();
            loop {
                std::thread::sleep(WATCH_EVERY);
                tick(&state, &mut accounts, clock_ticks);
            }
        });
    if let Err(e) = spawned {
        tracing::error!("the CPU watch could not start: {e}; sandboxes' cores are not capped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_is_read_past_a_name_with_spaces_and_parentheses() {
        let stat = "4242 (a (b) c) R 17 4242 17 0 -1 4194304 100 0 0 0 \
                    250 30 7 3 20 0 1 0 12345 1000000 200 18446744073709551615";
        assert_eq!(parse_stat(stat), Some((17, 290)));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn the_agent_is_counted_but_never_stopped() {
        // 10 is the root, 11 the agent, 12 and 13 the workload; 99 elsewhere.
        let all: HashMap<u32, (u32, u64)> = [
            (10, (1, 1)),
            (11, (10, 5)),
            (12, (11, 100)),
            (13, (12, 40)),
            (99, (1, 1000)),
        ]
        .into_iter()
        .collect();
        let (total, mut workload) = tree(&all, 10);
        workload.sort_unstable();
        assert_eq!((total, workload), (146, vec![12, 13]));
    }

    #[test]
    fn a_sandbox_over_its_cores_owes_until_it_has_paid_back() {
        // One core at 100 ticks a second, looked at every 100 ms: 10 a tick.
        let mut account = Account::default();
        // Two cores' worth for a tick: 10 over, so stopped.
        assert!(account.settle(20, 10.0));
        // Stopped, it uses nothing, and pays back 10 a tick.
        assert!(!account.settle(0, 10.0));
        // Idle time is not banked beyond one tick: after a long rest, a
        // tick and a half of work is already over.
        for _ in 0..50 {
            account.settle(0, 10.0);
        }
        assert!(!account.settle(15, 10.0));
        assert!(account.settle(16, 10.0));
    }
}
