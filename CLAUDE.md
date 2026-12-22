# CLAUDE.md

Read [AGENTS.md](AGENTS.md) first — it is the canonical repository guide covering the 30-member workspace layout, build/test commands, pre-PR verification gates, and engineering invariants.

## Skills

Before deploying nodes, configuring Slurm/Redis clusters, or connecting an RL/agent harness, read the matching playbook:

- [Deploy an IronHypervisor node or cluster](.agents/skills/deploy-ironhypervisor-node/SKILL.md)
- [Connect an agent or RL harness](.agents/skills/connect-agent-harness/SKILL.md)

## Quick Reminders for Claude Code Sessions

- **Target dir hygiene (Windows + WSL2):** In WSL2 Linux builds, export `CARGO_TARGET_DIR=/var/tmp/ih-target` so Linux artifacts do not collide with Windows `target/`.
- **Minimum pre-PR gates:** Always run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `python3 tools/check-docs-against-code.py`, `python3 tools/check-no-local-paths.py`, `python3 tools/check-ontology-coverage.py`, `python3 tools/find-unread-controls.py`, `python3 tools/find-unreachable-states.py`, and `python3 tools/test-agent-skills.py`.
- **Route changes:** Update `crates/ih2-api/src/ontology.rs` (or its submodules) and run `UPDATE_ONTOLOGY_OPERATIONS=1 cargo test -p ih2-api --test ontology_tests` so `docs/ontology-operations.json` stays in sync.
- **No fabricated claims:** State explicitly when a check ran in WSL2, a single-host namespace simulation, or without delegated cgroups/KVM/multi-host shared storage.
