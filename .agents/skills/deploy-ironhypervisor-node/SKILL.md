---
name: deploy-ironhypervisor-node
description: Deploy an IronHypervisor sandbox node (microVM/KVM, rootless process, or rootless wasm), a Slurm HPC pilot pool, or a Redis-backed ih2-control-plane cluster with per-role ACLs and shared FIFO admission. Use when setting up, configuring, or troubleshooting IronHypervisor nodes or clusters.
---

# Deploy an IronHypervisor Node or Cluster

Follow this playbook to pick the right `ih2-sandboxd` backend, build or locate the binaries, launch a node or Slurm pilot, wire `ih2-control-plane` with Redis ACLs and shared FIFO admission, and verify health.

## 1. Choose the Node Backend

| Backend flag | Host requirements | Isolation boundary | Best for |
| --- | --- | --- | --- |
| `--backend vm` (default) | `/dev/kvm` (Linux), WHPX (Windows), or HVF (macOS); kernel + initramfs | Hardware microVM + guest Linux kernel | Multi-tenant workloads, Docker-in-sandbox, full network gateway & shields |
| `--backend process` | Linux 5.5+, unprivileged user namespaces, overlayfs, seccomp (no root, no KVM); optional `uidmap` (`newuidmap`/`newgidmap`) + `/dev/fuse` (`ih2-quotafs`) | Shared host kernel + namespaces + seccomp (`process-backend-shares-the-host-kernel`) | Rootless HPC/Slurm compute nodes and trusted single-tenant RL rollouts |
| `--backend wasm` | Linux, no KVM, no root, no user namespaces; external `iu` + `unkernel.wasm` + aarch64 static `ih2-guest-agentd` | Guest Linux kernel in Wasmtime + seccomp-bpf + Landlock (`wasm-backend-is-software-isolation`); 1 vCPU, `linux/arm64` only | Rootless hosts that forbid user namespaces but need guest-kernel isolation and process-preserving pause |

**Security guardrail:** Do not expose `--backend process` to mutually untrusted tenants (shared host kernel). Never expose a standalone `ih2-sandboxd` Daytona main API directly to multiple tenants (`daytona-node-main-api-is-every-tenants`); always place `ih2-control-plane` in front for team isolation and scoped API keys.

## 2. Build the Binaries (Linux)

```sh
cargo build --release -p ih2-sandboxd -p ih2-guest-agent --bin ih2-sandboxd --bin ih2-guest-agentd
cargo build --release -p ih2-cluster --bin ih2-control-plane
cargo build --release -p ih-cli --bin ih
```

For `--backend wasm`, cross-compile the static aarch64 guest agent:

```sh
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes" \
cargo build --release --target aarch64-unknown-linux-musl -p ih2-guest-agent --bin ih2-guest-agentd
```

## 3. Launch a Single Node

### Option A: MicroVM / KVM Node (`--backend vm`)

Build the guest initramfs if needed (`tools/guest-image/build.sh -o /srv/ironhypervisor/initramfs.cpio.gz`), then start:

```sh
IH2_KERNEL=/srv/ironhypervisor/bzImage \
IH2_INITRD=/srv/ironhypervisor/initramfs.cpio.gz \
ih2-sandboxd \
  --backend vm \
  --bind 127.0.0.1 \
  --port 3980 \
  --proxy-port 3981 \
  --capacity 16 \
  --cpu-cores 1 \
  --memory-mb 1024 \
  --guest-kit /srv/ironhypervisor/guest-kit \
  --network --egress-default deny
```

Non-loopback `--bind` refuses to start without `--cluster-token` (`IH2_CLUSTER_TOKEN`) or mTLS unless `--allow-unauthenticated` is passed.

### Option B: Rootless Process Node (`--backend process`)

Requires an unpacked rootfs directory (`--rootfs` or `--template NAME=DIR`) and `ih2-guest-agentd` (`--guest-agent`). Install `uidmap` and verify `/etc/subuid` and `/etc/subgid` entries for the daemon user if sandboxes need multi-UID tools such as `apt`.

```sh
IH2_NODE_CPU_BUDGET=8 \
IH2_PROCESS_IMAGE_CACHE=/srv/ironhypervisor/image-cache \
ih2-sandboxd \
  --backend process \
  --bind 127.0.0.1 \
  --port 3980 \
  --proxy-port 3981 \
  --capacity 8 \
  --cpu-cores 1 \
  --memory-mb 512 \
  --process-dir /tmp/ih2-process \
  --process-disk-mb 1024 \
  --process-disk-fuse auto \
  --process-scope auto \
  --guest-agent /srv/ironhypervisor/ih2-guest-agentd \
  --rootfs /srv/ironhypervisor/rootfs
```

- Set `IH2_PROCESS_BUILD_EGRESS=deb.debian.org,security.debian.org,pypi.org,files.pythonhosted.org` only when declarative image builds need allowlisted HTTPS package egress while runtime sandboxes remain network-isolated.
- Flags refused on `--backend process`: `--network`, `--require-template`, `--warm-pool`, `--disk-slot`, `--template-size`, `--idle-standby-after`, `--auto-checkpoint-every`.

### Option C: Rootless Wasm Node (`--backend wasm`)

```sh
ih2-sandboxd \
  --backend wasm \
  --bind 127.0.0.1 \
  --port 3980 \
  --proxy-port 3981 \
  --capacity 16 \
  --process-dir /tmp/ih2-wasm \
  --wasm-iu /srv/ironhypervisor/iu \
  --wasm-kernel /srv/ironhypervisor/unkernel.wasm \
  --guest-agent /srv/ironhypervisor/ih2-guest-agentd-aarch64 \
  --require-wasm-confinement
```

## 4. Deploy a Multi-Node Cluster with Redis ACLs and FIFO Admission

1. **Generate per-role Redis 7+/Valkey ACLs** (`tools/redis-acl.py`) so nodes cannot read or mutate `managed-keys*` or `admission:v1` (`redis-shared-user-revocation`):

   ```sh
   python3 tools/redis-acl.py --namespace prod
   ```

   Configure three distinct Redis users (`ih2-control-plane`, `ih2-node`, `ih2-gateway`) from the generated ACL rules.

2. **Start one or more `ih2-control-plane` replicas** against Redis:

   ```sh
   IH2_API_KEY="$IH2_API_KEY" \
   IH2_CLUSTER_TOKEN="$IH2_CLUSTER_TOKEN" \
   ih2-control-plane \
     --store "$IH2_CONTROL_PLANE_REDIS_URL" \
     --namespace prod \
     --port 5980 \
     --proxy-port 5981 \
     --admission-wait 30 \
     --admission-queue-max 2048 \
     --admission-ticket-ttl 60
   ```

   - For pools accepting >1,024 simultaneous queued creates, raise `--admission-queue-max` above the default `1024`.
   - Keep `--admission-wait` below the client/harness HTTP request timeout so timed-out creates receive `503` with `x-ih-queue-ticket` and `Retry-After: 1`.
   - Use TLS (`--api-tls-cert`, `--api-tls-key`) and mTLS (`--mtls-ca`, `--mtls-cert`, `--mtls-key`, `--mtls-node-name`) outside loopback.

3. **Register each `ih2-sandboxd` node** with the cluster store:

   ```sh
   IH2_CLUSTER_TOKEN="$IH2_CLUSTER_TOKEN" \
   ih2-sandboxd \
     --backend process \
     --bind 0.0.0.0 \
     --port 3980 \
     --proxy-port 3981 \
     --cluster-store "$IH2_NODE_REDIS_URL" \
     --cluster-namespace prod \
     --node-id node-01 \
     --advertise-api http://10.0.0.11:3980 \
     --advertise-proxy 10.0.0.11:3981 \
     --node-ttl 9 \
     ...
   ```

## 5. Deploy Slurm Pilot Allocations (`deploy/slurm/`)

Use `deploy/slurm/pilot.sh` and `deploy/slurm/pilot.sbatch` on HPC Slurm clusters (non-root user required; `EUID != 0` is enforced).

Required environment variables before `sbatch`:
- `IH2_SLURM_PILOT` — absolute path to `deploy/slurm/pilot.sh`
- `IH2_SLURM_STORE` — Redis URL (`ih2-node` ACL user)
- `IH2_CLUSTER_TOKEN` — shared cluster token matching `ih2-control-plane`
- `IH2_SLURM_ROOTFS` — unpacked base rootfs directory
- `IH2_SLURM_AGENT` — path to `ih2-guest-agentd`

Recommended optional variables:
- `IH2_SLURM_DAEMON` (default `ih2-sandboxd`), `IH2_SLURM_NAMESPACE` (default `default`)
- `IH2_SLURM_IMAGE_CACHE` — shared digest-keyed unpacked OCI cache directory (forwarded to `IH2_PROCESS_IMAGE_CACHE`; pre-warm with pinned `@sha256:` refs)
- `IH2_SLURM_GUEST_CPUS` (`1`), `IH2_SLURM_GUEST_MEMORY_MB` (`512`, even >=256), `IH2_SLURM_GUEST_DISK_MB` (`1024`), `IH2_SLURM_DAEMON_MEMORY_MB` (`256`)
- `IH2_SLURM_ADVERTISE_IP` — explicit non-loopback IPv4 when compute nodes have multiple NICs

Submit a two-node pilot job:

```sh
sbatch deploy/slurm/pilot.sbatch
```

`pilot.sh` automatically sets `IH2_NODE_CPU_BUDGET=$SLURM_CPUS_PER_TASK`, computes sandbox capacity from allocated CPUs and memory, registers `slurm-${SLURM_JOB_ID}-${SLURM_RESTART_COUNT:-0}-${host}`, runs with `--process-scope off` (bounded by Slurm's cgroup), and withdraws placement capacity cleanly on `SIGTERM` (`--signal=B:TERM@60`). See [deploy/slurm/README.md](../../../deploy/slurm/README.md) for NFS/Lustre shared-cache notes.

For Docker Compose or Kubernetes deployments, see `deploy/compose/compose.yaml` and `deploy/helm/ironhypervisor-sandbox`.

## 6. Verify Health and Readiness

```sh
# Node or control plane health
curl -fsS http://127.0.0.1:5980/health

# Control plane Prometheus metrics (nodes, capacity, FIFO admission queue)
curl -fsS http://127.0.0.1:5980/metrics | grep -E 'ih2_(cluster|control_admission)_'
```

Expected healthy checks:
- `ih2_cluster_nodes` matches registered pilots and `ih2_cluster_capacity` reflects total slots.
- `ih2_control_admission_reserved_cores` returns to `0` when idle.
- Run `tools/check-shared-admission.sh` and `tools/check-shared-admission-recovery.sh` to validate two-replica Redis FIFO placement, ticket retries, replica `SIGKILL` recovery, and graceful pilot drain.
