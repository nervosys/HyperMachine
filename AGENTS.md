# AGENTS.md

Instructions and engineering invariants for AI coding agents working in the IronHypervisor repository.

## Repository Skills

Task-focused playbooks live under `.agents/skills/` (Agent Skills format):

- [deploy-ironhypervisor-node](.agents/skills/deploy-ironhypervisor-node/SKILL.md) — Deploy `ih2-sandboxd` (`--backend vm`, rootless `--backend process`, rootless `--backend wasm`), Slurm pilots (`deploy/slurm/pilot.sh`, `deploy/slurm/pilot.sbatch`), and `ih2-control-plane` with per-role Redis ACLs and shared FIFO admission.
- [connect-agent-harness](.agents/skills/connect-agent-harness/SKILL.md) — Connect Daytona 0.x/2.x Python SDKs (including Harbor and RL harnesses), E2B SDKs, MCP clients (`ih sandbox vm mcp` / `mcp-http`), and Agentic Ontology consumers (`GET /agentic/ontology`).

## Workspace Architecture

`Cargo.toml` defines **30 workspace members** and **4 excluded packages**:

- **Sandbox & Cluster stack:** `ih2-sandboxd` (`ih2-sandboxd` daemon), `ih2-cluster` (`ih2-control-plane`, `ih2-native-gateway`), `ih2-guest-agent` (`ih2-guest-agentd`), `ih2-sandbox`, `ih2-quotafs`, `ih2-dockerfile`, `ih2-replay` (`ih2-replay` episode record/replay/compare CLI), `ih2-shield`, `ih2-shield-bpf`, `ih2-tls`, `ih2-urltrace`.
- **Core Type-2 hypervisor & runtime:** `ih2-core`, `ih2-cpu`, `ih2-gpu`, `ih2-net`, `ih2-agent`, `ih2-agent-proto`, `ih2-api`, `ih2-runtime`, `ih2-jobs`, `ih2-context`, `ih2-swarm`, `ih2-infer`, `ironhypervisor` (re-export facade).
- **Frontends:** `ih-cli` (`ih`), `ih2-cli` (`ih2`), `ih-gui` (`ironhypervisor-gui`), `ih-tui` (`ih-tui`).
- **Type-1 bare-metal:** `ih1-core` (`ih1-kernel`, x86_64 only), `ih1-arm` (ARM64 EL2).
- **Excluded from `[workspace]` (`Cargo.toml` `exclude`):**
  - `crates/ih1-boot` — nightly toolchain + `-Zbuild-std`.
  - `crates/ih1-multiboot` — bare-metal target; build from its own directory with `env -u RUSTFLAGS`.
  - `crates/ih2-unikernel` — freestanding `x86_64-unknown-none` guest; build from its own directory with `env -u RUSTFLAGS`.
  - `fuzz/` — standalone `cargo-fuzz` package.

Key design and parity references:
- [docs/PROCESS_BACKEND.md](docs/PROCESS_BACKEND.md) — Rootless process backend isolation, cgroups, and `ih2-quotafs`.
- [docs/WASM_BACKEND.md](docs/WASM_BACKEND.md) — Rootless WebAssembly kernel backend (`iu` + `unkernel.wasm`).
- [docs/DAYTONA.md](docs/DAYTONA.md) — Daytona 0.x and 2.x SDK parity, contexts, builds, and limitations.
- [docs/ADMISSION_QUEUE.md](docs/ADMISSION_QUEUE.md) — Shared Redis FIFO admission queue, core reservations, and rollout/rollback.
- [deploy/slurm/README.md](deploy/slurm/README.md) — Slurm pilot deployment and shared digest-keyed image cache.
- [replay/README.md](replay/README.md) — Episode record, replay without a model, comparison gates, and scale runbook.
- [docs/OPEN_DAYTONA_PARITY.md](docs/OPEN_DAYTONA_PARITY.md) — Feature matrix and gap tracker.
- [docs/ontology-operations.json](docs/ontology-operations.json) & [.well-known/ironstack.json](.well-known/ironstack.json) — Machine-readable API and capability manifests.

## Build, Test, and Verification Commands

Prerequisites: Rust `1.95+` (`rust-toolchain.toml` pins `stable`) and `protoc` (`python3 tools/ci-install-protoc.py`). On Windows + WSL2, keep a separate Linux target directory (`CARGO_TARGET_DIR=/var/tmp/ih-target`) so Linux and Windows builds do not overwrite each other.

### Core Cargo Checks

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps
cargo test --workspace --exclude ih2-core
cargo test -p ih2-core
cargo test --doc --workspace
```

On ARM64 hosts, pass `--exclude ih1-core` to `check`, `clippy`, and `test`.
When modifying excluded bare-metal crates, also format-check them explicitly:

```sh
cargo fmt --manifest-path crates/ih1-multiboot/Cargo.toml -- --check
cargo fmt --manifest-path crates/ih2-unikernel/Cargo.toml -- --check
cargo fmt --manifest-path crates/ih1-boot/Cargo.toml -- --check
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
python3 tools/redis-acl.py --check-file deploy/helm/ironhypervisor-sandbox/files/redis-acl-table.txt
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

1. **Honesty over silent fallback.** Never silently downgrade isolation or enforcement controls. `ih2-sandbox` refuses unenforceable controls unless the caller explicitly requests `best_effort`; `ih2-sandboxd` refuses incompatible backend flags; `Admin` never implies `HostExec`.
2. **Every HTTP route must be in the ontology.** Whenever you add, rename, or remove an Axum route in `ih2-api`, `ih2-cluster`, `ih2-sandboxd`, `ih-cli`, or `ih2-jobs`, declare it in `crates/ih2-api/src/ontology.rs` (or its submodules), regenerate `docs/ontology-operations.json` with:
   ```sh
   UPDATE_ONTOLOGY_OPERATIONS=1 cargo test -p ih2-api --test ontology_tests
   ```
   and confirm `python3 tools/check-ontology-coverage.py` reports 0 missing and 0 allowlisted routes.
3. **Keep `unsafe` strictly confined.** `ih2-api`, `ih2-agent`, `ih2-jobs`, `ih2-runtime`, and `ih-cli` stay `unsafe`-free; isolate `unsafe` to OS and hardware boundaries (`ih2-core`, `ih2-sandbox`, `ih2-guest-agent`, `ih2-sandboxd` 9P/volumes).
4. **Preserve TLS and crypto pinning.** All TLS crypto is IronCrypto's, through `ic-rustls`, configured in `ih2-tls` (TLS 1.3 only). Keep `rustls`, `tokio-rustls`, and `reqwest` at `default-features = false` with no provider feature, and never enable `ring` or `aws-lc-rs` (CI checks). Build every reqwest client with `ih2_tls::http_client_builder()`/`http_client_new()`, which install the provider. FIPS builds (`--features fips`) offer only approved algorithms; IronCrypto is not CMVP-validated (`docs/FIPS.md`). Do not pull OpenSSL or `wasmtime` into workspace dependencies (`--backend wasm` spawns external `iu`).
5. **Do not leak `RUSTFLAGS` into bare-metal subcrates.** Environment `RUSTFLAGS` overrides `.cargo/config.toml` linker flags (`-Tlink.ld`); run `env -u RUSTFLAGS` inside `crates/ih1-multiboot` and `crates/ih2-unikernel`.
6. **Keep Redis ACL tables synchronized.** Any new Redis key prefix or command used by `ih2-cluster` or `ih2-sandboxd` must be added to `tools/redis-acl.py` and mirrored into `deploy/helm/ironhypervisor-sandbox/files/redis-acl-table.txt`.
7. **Doc & secret hygiene.**
   - Every documented HTTP route (`/api...`, `/agentic...`, `/mcp...`, `/health`) and backticked dotted tool name (`vm.*`, `snapshot.*`, `gpu.*`, `agent.*`, `context.*`, `image.*`, `guest.*`, `fleet.*`) in any `.md` file is checked by `tools/check-docs-against-code.py`. Use exact Axum route templates and avoid backticking arbitrary single-dot filenames matching those namespaces.
   - Never commit personal home paths (`tools/check-no-local-paths.py`); use `$HOME/...`, `/home/user/...`, or `/srv/...`.
   - Never put literal placeholder tokens after `Authorization: Bearer` or next to `key`/`token`/`secret` (triggers Gitleaks in `.gitleaks.toml`); use environment variables (`"$IH2_API_KEY"`) or `<API_KEY>`.
   - Keep all Markdown files LF-terminated (`.gitattributes`).
8. **Evidence discipline.** Distinguish single-host/simulated runs from physical multi-host hardware validation; record exact revisions, commands, and skipped tests; never fabricate benchmark numbers.
