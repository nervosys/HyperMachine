# Slurm pilot jobs

The batch script launches one rootless process node per allocated compute
node. Each pilot has local scratch and a node ID derived from the job ID,
restart count and hostname. The CPU budget comes from `SLURM_CPUS_PER_TASK`.
The sandbox count is bounded by that CPU budget and the allocation's
memory, leaving 256 MiB for daemon overhead by default. The Slurm cgroup
continues to bound the allocation as a whole.

Set these environment variables before submission.

| Variable | Value |
| --- | --- |
| `IH2_SLURM_PILOT` | Absolute path to `pilot.sh` on the compute nodes |
| `IH2_SLURM_DAEMON` | Path to `ih2-sandboxd` if it is outside `PATH` |
| `IH2_SLURM_AGENT` | Path to the guest agent binary |
| `IH2_SLURM_ROOTFS` | Path to the base guest filesystem |
| `IH2_SLURM_STORE` | Redis URL reachable from the compute nodes |
| `IH2_SLURM_NAMESPACE` | Control-plane namespace, default `default` |
| `IH2_CLUSTER_TOKEN` | Same token used by the control plane |
| `IH2_SLURM_IMAGE_CACHE` | Optional trusted shared directory for unpacked images |

```sh
sbatch deploy/slurm/pilot.sbatch
```

The control plane must be able to reach the advertised node API and proxy
ports. The pilot resolves the Slurm hostname to IPv4. Set
`IH2_SLURM_ADVERTISE_IP` per node when that address differs from the
control-plane route. Defaults are 3980 for the API and 3981 for the proxy.
Set `IH2_SLURM_API_PORT` and `IH2_SLURM_PROXY_PORT` if other jobs use those
ports on the same host.

The cache publishes unpacked OCI images keyed strictly by the verified
`sha256:<hex>` SHA-256 digest of the fetched platform manifest bytes, using
a completion marker (`etc/ih2/.image-complete`), cross-process lock files
(`.lock-<key>`) with periodic lock/staging heartbeats and inode-verified
cleanup to coordinate concurrent unpacks, clock-skew-safe recovery of stale
locks or interrupted staging directories, and atomic directory renames.
References pinned to a platform manifest digest (`@sha256:...`) reuse a
verified cached directory after checking `--registry-allow` without
re-pulling layers; unpinned tags and multi-arch index digests verify the
platform manifest digest before reusing or populating the unpacked cache
directory. Pilots sharing the cache need a common trusted writer identity
and a filesystem with atomic directory renames. Local builds, authenticated
pulls and guest changes use node-local scratch.

On SIGTERM the daemon closes admissions, advertises zero placement
capacity and shuts down its listeners before ending process guests. Process
guest state is local to the allocation. If Slurm kills the job before
shutdown finishes, the node's last heartbeat expires in Redis. The next
allocation starts with a new node ID after requeue.

### Site notes from Slurm 24.11 verification

- Pair `--signal=B:TERM@<seconds>` (for example `--signal=B:TERM@20` or
  `@60`) with the job's `--time` limit so Slurm delivers `SIGTERM` to the
  batch shell before hard wall-clock termination and the daemon drains
  cleanly with zero stale nodes.
- `scontrol requeue <jobid>` increments `SLURM_RESTART_COUNT` (registering
  a fresh `slurm-<job>-<restart>-<host>` node ID) and may apply a site
  `BeginTime` defer before restarting unless released (`scontrol update
  JobId=<id> StartTime=now`).
- `scontrol reconfigure` preserves running pilots and active sandboxes; set
  an adequate `MessageTimeout` if `slurmd` runs foregrounded.
- For shared `IH2_SLURM_IMAGE_CACHE` across multiple physical compute
  hosts, verify the site's parallel filesystem (NFS/Lustre/GPFS) supports
  atomic directory renames and cross-host `O_CREAT|O_EXCL` lock files
  under a common trusted writer identity (our live two-node Slurm 24.11.5
  acceptance run exercised two isolated network/UTS compute-node
  namespaces on a single WSL2 host sharing a local ext4 directory).

Run the local acceptance checks with built Linux binaries, static BusyBox,
an available Redis instance and the host's reachable IPv4 address.
[Two-replica acceptance script](../../tools/check-shared-admission.sh) and
[Admission recovery and pilot-drain script](../../tools/check-shared-admission-recovery.sh):

```sh
bash tools/check-shared-admission.sh target/debug /usr/bin/busybox \
  redis://127.0.0.1:6379 "$NODE_IP"
bash tools/check-shared-admission-recovery.sh target/debug /usr/bin/busybox \
  redis://127.0.0.1:6379 "$NODE_IP"
```
