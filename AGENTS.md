# AGENTS.md

Instructions and engineering invariants for AI coding agents working in the HyperMachine repository.

## Repository Skills

Task-focused playbooks live under `.agents/skills/` (Agent Skills format):

- [deploy-hypermachine-node](.agents/skills/deploy-hypermachine-node/SKILL.md) — Deploy `hv2-sandboxd` (`--backend vm`, rootless `--backend process`, rootless `--backend wasm`), Slurm pilots (`deploy/slurm/pilot.sh`, `deploy/slurm/pilot.sbatch`), and `hv2-control-plane` with per-role Redis ACLs and shared FIFO admission.
- [connect-agent-harness](.agents/skills/connect-agent-harness/SKILL.md) — Connect Daytona 0.x/2.x Python SDKs (including Harbor and RL harnesses), E2B SDKs, MCP clients (`hm sandbox vm mcp` / `mcp-http`), and Agentic Ontology consumers (`GET /agentic/ontology`).

## Workspace Architecture

`Cargo.toml` defines **30 workspace members** and **4 excluded packages**:

- **Sandbox & Cluster stack:** `hv2-sandboxd` (`hv2-sandboxd` daemon), `hv2-cluster` (`hv2-control-plane`, `hv2-native-gateway`), `hv2-guest-agent` (`hv2-guest-agentd`), `hv2-sandbox`, `hv2-quotafs`, `hv2-dockerfile`, `hv2-replay` (`hv2-replay` episode record/replay/compare CLI), `hv2-shield`, `hv2-shield-bpf`, `hv2-tls`, `hv2-urltrace`.
- **Core Type-2 hypervisor & runtime:** `hv2-core`, `hv2-cpu`, `hv2-gpu`, `hv2-net`, `hv2-agent`, `hv2-agent-proto`, `hv2-api`, `hv2-runtime`, `hv2-jobs`, `hv2-context`, `hv2-swarm`, `hv2-infer`, `hypermachine` (re-export facade).
- **Frontends:** `hm-cli` (`hm`), `hv2-cli` (`hv2`), `hm-gui` (`hypermachine-gui`), `hm-tui` (`hm-tui`).
- **Type-1 bare-metal:** `hv1-core` (`hv1-kernel`, x86_64 only), `hv1-arm` (ARM64 EL2).
- **Excluded from `[workspace]` (`Cargo.toml` `exclude`):**
  - `crates/hv1-boot` — nightly toolchain + `-Zbuild-std`.
  - `crates/hv1-multiboot` — bare-metal target; build from its own directory with `env -u RUSTFLAGS`.
  - `crates/hv2-unikernel` — freestanding `x86_64-unknown-none` guest; build from its own directory with `env -u RUSTFLAGS`.
  - `fuzz/` — standalone `cargo-fuzz` package.

Key design and parity references:
- [docs/PROCESS_BACKEND.md](docs/PROCESS_BACKEND.md) — Rootless process backend isolation, cgroups, and `hv2-quotafs`.
- [docs/WASM_BACKEND.md](docs/WASM_BACKEND.md) — Rootless WebAssembly kernel backend (`iu` + `unkernel.wasm`).
- [docs/DAYTONA.md](docs/DAYTONA.md) — Daytona 0.x and 2.x SDK parity, contexts, builds, and limitations.
- [docs/ADMISSION_QUEUE.md](docs/ADMISSION_QUEUE.md) — Shared Redis FIFO admission queue, core reservations, and rollout/rollback.
- [deploy/slurm/README.md](deploy/slurm/README.md) — Slurm pilot deployment and shared digest-keyed image cache.
- [replay/README.md](replay/README.md) — Episode record, replay without a model, comparison gates, and scale runbook.
- [docs/OPEN_DAYTONA_PARITY.md](docs/OPEN_DAYTONA_PARITY.md) — Feature matrix and gap tracker.
- [docs/ontology-operations.json](docs/ontology-operations.json) & [.well-known/ironstack.json](.well-known/ironstack.json) — Machine-readable API and capability manifests.

## Build, Test, and Verification Commands

Prerequisites: Rust `1.95+` (`rust-toolchain.toml` pins `stable`) and `protoc` (`python3 tools/ci-install-protoc.py`). On Windows + WSL2, keep a separate Linux target directory (`CARGO_TARGET_DIR=/var/tmp/hm-target`) so Linux and Windows builds do not overwrite each other.

### Core Cargo Checks

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps
cargo test --workspace --exclude hv2-core
cargo test -p hv2-core
cargo test --doc --workspace
```

On ARM64 hosts, pass `--exclude hv1-core` to `check`, `clippy`, and `test`.
When modifying excluded bare-metal crates, also format-check them explicitly:

```sh
cargo fmt --manifest-path crates/hv1-multiboot/Cargo.toml -- --check
cargo fmt --manifest-path crates/hv2-unikernel/Cargo.toml -- --check
cargo fmt --manifest-path crates/hv1-boot/Cargo.toml -- --check
```

### Mandatory Pre-PR Policy, Ontology, and Doc Gates

Run every applicable check below before opening or updating a pull request (most are enforced in `.github/workflows/ci.yml` and `.github/workflows/security.yml`):

```sh
python3 tools/check-docs-against-code.py
python3 tools/check-no-local-paths.py
python3 tools/check-ontology-coverage.py
python3 tools/find-unread-controls.py
python3 tools/find-unreachable-states.py
python3 tools/test-agent-skills.py
python3 tools/redis-acl.py --check-file deploy/helm/hypermachine-sandbox/files/redis-acl-table.txt
cargo deny check
```

Full platform sweeps:
- Linux / WSL2: `bash tools/sweep.sh`
- Windows: `pwsh -File tools/sweep.ps1`

### SDK and Chart Tests

```sh
python3 -I -m unittest discover -s sdk/python/tests
(cd sdk/typescript && node --test)
python3 tools/test-sandbox-chart.py
```

### Live Linux Acceptance Scripts

- Daytona 0.190.0 Python SDK on rootless process node: `tools/check-daytona-sdk-process.sh`
- Daytona 0.x/2.x build contexts, multi-stage builds, and two-team WS: `tools/check-daytona-contexts-and-multistage.sh`
- Daytona KVM node & cluster checks: `tools/check-daytona-api-kvm.py`, `tools/check-daytona-cluster-kvm.py`
- Shared Redis FIFO admission & failure recovery: `tools/check-shared-admission.sh`, `tools/check-shared-admission-recovery.sh`

## Engineering Invariants

1. **Honesty over silent fallback.** Never silently downgrade isolation or enforcement controls. `hv2-sandbox` refuses unenforceable controls unless the caller explicitly requests `best_effort`; `hv2-sandboxd` refuses incompatible backend flags; `Admin` never implies `HostExec`.
2. **Every HTTP route must be in the ontology.** Whenever you add, rename, or remove an Axum route in `hv2-api`, `hv2-cluster`, `hv2-sandboxd`, `hm-cli`, or `hv2-jobs`, declare it in `crates/hv2-api/src/ontology.rs` (or its submodules), regenerate `docs/ontology-operations.json` with:
   ```sh
   UPDATE_ONTOLOGY_OPERATIONS=1 cargo test -p hv2-api --test ontology_tests
   ```
   and confirm `python3 tools/check-ontology-coverage.py` reports 0 missing and 0 allowlisted routes.
3. **Keep `unsafe` strictly confined.** `hv2-api`, `hv2-agent`, `hv2-jobs`, `hv2-runtime`, and `hm-cli` stay `unsafe`-free; isolate `unsafe` to OS and hardware boundaries (`hv2-core`, `hv2-sandbox`, `hv2-guest-agent`, `hv2-sandboxd` 9P/volumes).
4. **Preserve TLS and crypto pinning.** All TLS crypto is IronCrypto's, through `ic-rustls`, configured in `hv2-tls` (TLS 1.3 only). Keep `rustls`, `tokio-rustls`, and `reqwest` at `default-features = false` with no provider feature, and never enable `ring` or `aws-lc-rs` (CI checks). Build every reqwest client with `hv2_tls::http_client_builder()`/`http_client_new()`, which install the provider. FIPS builds (`--features fips`) offer only approved algorithms; IronCrypto is not CMVP-validated (`docs/FIPS.md`). Do not pull OpenSSL or `wasmtime` into workspace dependencies (`--backend wasm` spawns external `iu`).
5. **Do not leak `RUSTFLAGS` into bare-metal subcrates.** Environment `RUSTFLAGS` overrides `.cargo/config.toml` linker flags (`-Tlink.ld`); run `env -u RUSTFLAGS` inside `crates/hv1-multiboot` and `crates/hv2-unikernel`.
6. **Keep Redis ACL tables synchronized.** Any new Redis key prefix or command used by `hv2-cluster` or `hv2-sandboxd` must be added to `tools/redis-acl.py` and mirrored into `deploy/helm/hypermachine-sandbox/files/redis-acl-table.txt`.
7. **Doc & secret hygiene.**
   - Every documented HTTP route (`/api...`, `/agentic...`, `/mcp...`, `/health`) and backticked dotted tool name (`vm.*`, `snapshot.*`, `gpu.*`, `agent.*`, `context.*`, `image.*`, `guest.*`, `fleet.*`) in any `.md` file is checked by `tools/check-docs-against-code.py`. Use exact Axum route templates and avoid backticking arbitrary single-dot filenames matching those namespaces.
   - Never commit personal home paths (`tools/check-no-local-paths.py`); use `$HOME/...`, `/home/user/...`, or `/srv/...`.
   - Never put literal placeholder tokens after `Authorization: Bearer` or next to `key`/`token`/`secret` (triggers Gitleaks in `.gitleaks.toml`); use environment variables (`"$HV2_API_KEY"`) or `<API_KEY>`.
   - Keep all Markdown files LF-terminated (`.gitattributes`).
8. **Evidence discipline.** Distinguish single-host/simulated runs from physical multi-host hardware validation; record exact revisions, commands, and skipped tests; never fabricate benchmark numbers.
