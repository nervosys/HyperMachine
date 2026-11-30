//! Hook shields over jobs: a shield's `hooks` rules, put on each running
//! job's cgroup by a BPF LSM engine the worker holds.
//!
//! Only a worker that runs as root and runs its jobs as another user
//! (`hm jobs worker --run-as USER`) holds one. Loading the programs needs root,
//! and a job that were root could undo them: leave its cgroup (`setns` back
//! out of its cgroup namespace), or detach the engine. A job run as another
//! user cannot: the worker made its cgroup, so the job can neither write it,
//! make one under it, nor move out of it, and it has no capability to touch
//! BPF with. So a rule scoped to exactly that cgroup reaches every process
//! the job starts, and nothing else on the host.
//!
//! The worker learns of a job's cgroup from the sandbox
//! ([`hv2_sandbox::CgroupWatch`]) after the cgroup is made and before the job
//! starts, and puts the rules on it then: a job's first instruction already
//! runs under them. A rule loaded, enforced or removed while jobs run reaches
//! them at the worker's next read of the shield directory.
//!
//! The kernel counts, not the worker: a hook can be reached millions of
//! times, so what the worker records is "N matches of this hook in this job
//! since the last read", one hit standing for N, credited to the shields that
//! name the hook as the guest agent credits them
//! (`hv2_guest_agent::hook_shield::attribute`): the first enforcing shield in
//! registry order takes the refusals as refused, every other one records them
//! as matched, and every one records the monitored matches.

use std::collections::{BTreeMap, HashMap};

use hv2_shield::registry::Mode;
use hv2_shield::Live;
use hv2_shield_bpf::{HookEngine, HookRule, Scope};

/// One hook rule as it was put in force for a job: what its counts are
/// credited to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Applied {
    digest: String,
    hook: String,
    enforce: bool,
}

/// The worker's engine, and the running jobs it scopes rules to.
pub(crate) struct JobHooks {
    engine: HookEngine,
    /// Running jobs' cgroup ids, by job id.
    jobs: BTreeMap<String, u64>,
    /// What each job was given at the last [`JobHooks::apply`], in registry
    /// order.
    applied: BTreeMap<String, Vec<Applied>>,
    /// The rules the engine holds.
    rules: Vec<HookRule>,
    /// The counters last read, by `(hook, cgroup)`.
    seen: HashMap<(String, u64), (u64, u64)>,
}

impl std::fmt::Debug for JobHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobHooks")
            .field("jobs", &self.jobs.len())
            .field("rules", &self.rules.len())
            .finish_non_exhaustive()
    }
}

impl JobHooks {
    /// An engine with nothing attached.
    ///
    /// # Errors
    ///
    /// Where BPF LSM programs cannot be loaded: not Linux, not root, or a
    /// kernel without BPF LSM (`lsm=...,bpf`).
    pub(crate) fn new() -> Result<Self, String> {
        Ok(Self {
            engine: HookEngine::new()?,
            jobs: BTreeMap::new(),
            applied: BTreeMap::new(),
            rules: Vec::new(),
            seen: HashMap::new(),
        })
    }

    /// Job `job` is in cgroup `cgroup` and about to start: put its rules on
    /// it. On an error the job is forgotten again, and must not be started.
    pub(crate) fn enter(
        &mut self,
        live: &Live,
        job: &str,
        cgroup: u64,
        now: u64,
    ) -> Result<(), String> {
        self.jobs.insert(job.to_string(), cgroup);
        if let Err(e) = self.apply(live, now) {
            self.jobs.remove(job);
            if let Err(again) = self.apply(live, now) {
                tracing::warn!("hook shields: putting the rules back: {again}");
            }
            return Err(e);
        }
        Ok(())
    }

    /// Job `job` has ended: record what it matched, and take its rules off.
    pub(crate) fn leave(&mut self, live: &Live, job: &str, now: u64) {
        self.collect(live, now);
        self.jobs.remove(job);
        if let Err(e) = self.apply(live, now) {
            tracing::warn!("hook shields: after job {job} ended: {e}");
        }
    }

    /// Put on every running job's cgroup the hook rules of the shields in
    /// force for that job now. Nothing is written to the kernel when the
    /// rules have not changed.
    pub(crate) fn apply(&mut self, live: &Live, now: u64) -> Result<(), String> {
        let mut rules = Vec::new();
        let mut applied = BTreeMap::new();
        {
            let registry = live.registry();
            for (job, &cgroup) in &self.jobs {
                let mut given = Vec::new();
                for (entry, mode) in registry.in_force(job, now) {
                    let enforce = mode == Mode::Enforce;
                    for rule in &entry.spec().hooks {
                        rules.push(HookRule {
                            hook: rule.hook.clone(),
                            scope: Scope::Cgroup(cgroup),
                            errno: rule.errno,
                            enforce,
                            // The program ends it itself, should the worker
                            // stop reading the directory.
                            expires_at: Some(entry.expires_at),
                        });
                        given.push(Applied {
                            digest: entry.digest.clone(),
                            hook: rule.hook.clone(),
                            enforce,
                        });
                    }
                }
                if !given.is_empty() {
                    applied.insert(job.clone(), given);
                }
            }
        }
        if rules != self.rules {
            // The engine drops the counters of a key no rule names any more:
            // read them first, against what was in force while they counted.
            self.collect(live, now);
            self.engine.set(&rules)?;
            let held = &rules;
            self.seen.retain(|(hook, cgroup), _| {
                held.iter()
                    .any(|r| r.hook == *hook && r.scope == Scope::Cgroup(*cgroup))
            });
            self.rules = rules;
        }
        self.applied = applied;
        Ok(())
    }

    /// Read the kernel's counters and record what is new since the last
    /// read, as hits of the jobs whose cgroups they belong to.
    pub(crate) fn collect(&mut self, live: &Live, now: u64) {
        let counts = match self.engine.counts() {
            Ok(counts) => counts,
            Err(e) => {
                tracing::warn!("hook shields: reading the counters: {e}");
                return;
            }
        };
        for count in counts {
            let Scope::Cgroup(cgroup) = count.scope else {
                continue;
            };
            let key = (count.hook.clone(), cgroup);
            let (monitored, refused) = self.seen.get(&key).copied().unwrap_or((0, 0));
            let new_monitored = count.monitored.saturating_sub(monitored);
            let new_refused = count.refused.saturating_sub(refused);
            self.seen.insert(key, (count.monitored, count.refused));
            if new_monitored == 0 && new_refused == 0 {
                continue;
            }
            let job = self
                .jobs
                .iter()
                .find(|(_, &c)| c == cgroup)
                .map(|(job, _)| job.clone());
            let Some(job) = job else {
                live.record_lost(new_monitored.saturating_add(new_refused));
                continue;
            };
            let given = self.applied.get(&job).map_or(&[][..], Vec::as_slice);
            let (credited, unplaced) = attribute(given, &count.hook, new_monitored, new_refused);
            let what = format!("hook {}", count.hook);
            for (digest, enforced, n) in credited {
                live.record_external(&job, &digest, &what, enforced, now, n);
            }
            if unplaced > 0 {
                live.record_lost(unplaced);
            }
        }
    }
}

/// Credit `monitored` matches and `refused` refusals of `hook` to the shields
/// in `given` that name it: `(digest, enforced, count)`, and how many
/// refusals no enforcing shield was there to take (its rule changed since).
/// The first enforcing shield takes the refusals as refused; every other
/// shield naming the hook takes them as matched, and every shield takes the
/// monitored matches as matched. A shield with two rules naming the hook is
/// credited once.
fn attribute(
    given: &[Applied],
    hook: &str,
    monitored: u64,
    refused: u64,
) -> (Vec<(String, bool, u64)>, u64) {
    let naming: Vec<&Applied> = given.iter().filter(|a| a.hook == hook).collect();
    let decider = naming.iter().find(|a| a.enforce).map(|a| a.digest.as_str());
    let mut out: Vec<(String, bool, u64)> = Vec::new();
    let mut add = |digest: &str, enforced: bool, n: u64| {
        if n == 0 {
            return;
        }
        match out
            .iter_mut()
            .find(|(d, e, _)| d == digest && *e == enforced)
        {
            Some((_, _, count)) => *count = count.saturating_add(n),
            None => out.push((digest.to_string(), enforced, n)),
        }
    };
    let mut seen: Vec<&str> = Vec::new();
    for applied in naming {
        if seen.contains(&applied.digest.as_str()) {
            continue;
        }
        seen.push(applied.digest.as_str());
        if decider.is_some() {
            add(
                &applied.digest,
                decider == Some(applied.digest.as_str()),
                refused,
            );
        }
        add(&applied.digest, false, monitored);
    }
    let unplaced = if decider.is_none() { refused } else { 0 };
    (out, unplaced)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(digest: &str, hook: &str, enforce: bool) -> Applied {
        Applied {
            digest: digest.into(),
            hook: hook.into(),
            enforce,
        }
    }

    #[test]
    fn refusals_go_to_the_first_enforcing_shield_and_matches_to_every_one() {
        let given = [
            rule("a", "socket_create", false),
            rule("b", "socket_create", true),
            rule("b", "socket_create", true),
            rule("c", "socket_create", true),
            rule("d", "bpf", true),
        ];
        let (credited, unplaced) = attribute(&given, "socket_create", 2, 5);
        assert_eq!(unplaced, 0);
        assert_eq!(
            credited,
            vec![
                ("a".to_string(), false, 7),
                ("b".to_string(), true, 5),
                ("b".to_string(), false, 2),
                ("c".to_string(), false, 7),
            ]
        );
    }

    #[test]
    fn a_refusal_no_enforcing_shield_is_left_to_take_is_not_placed() {
        let given = [rule("a", "sb_mount", false)];
        let (credited, unplaced) = attribute(&given, "sb_mount", 1, 3);
        assert_eq!(credited, vec![("a".to_string(), false, 1)]);
        assert_eq!(unplaced, 3);
        assert_eq!(attribute(&given, "bpf", 0, 0), (Vec::new(), 0));
    }
}
