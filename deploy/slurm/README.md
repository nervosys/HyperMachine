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
| `HV2_SLURM_PILOT` | Absolute path to `pilot.sh` on the compute nodes |
| `HV2_SLURM_DAEMON` | Path to `hv2-sandboxd` if it is outside `PATH` |
| `HV2_SLURM_AGENT` | Path to the guest agent binary |
| `HV2_SLURM_ROOTFS` | Path to the base guest filesystem |
| `HV2_SLURM_STORE` | Redis URL reachable from the compute nodes |
| `HV2_SLURM_NAMESPACE` | Control-plane namespace, default `default` |
| `HV2_CLUSTER_TOKEN` | Same token used by the control plane |
| `HV2_SLURM_IMAGE_CACHE` | Optional trusted shared directory for unpacked images |

```sh
sbatch deploy/slurm/pilot.sbatch
```

The control plane must be able to reach the advertised node API and proxy
ports. The pilot resolves the Slurm hostname to IPv4. Set
`HV2_SLURM_ADVERTISE_IP` per node when that address differs from the
control-plane route. Defaults are 3980 for the API and 3981 for the proxy.
Set `HV2_SLURM_API_PORT` and `HV2_SLURM_PROXY_PORT` if other jobs use those
ports on the same host.

The cache publishes unpacked OCI images keyed strictly by `sha256:<hex>`
digest using a completion marker (`etc/hv2/.image-complete`), cross-process
lock files (`.lock-<key>`) to coordinate concurrent pulls, automatic
recovery of stale locks or interrupted staging directories, and atomic
directory renames. Pinned digest references (`@sha256:...`) reuse a verified
cached directory without re-pulling layers; unpinned tags still resolve the
manifest digest before reusing or populating the cache. Pilots sharing the
cache need a common trusted writer identity and a filesystem with atomic
directory renames. Local builds, authenticated pulls and guest changes use
node-local scratch.

On SIGTERM the daemon closes admissions, advertises zero placement
capacity and shuts down its listeners before ending process guests. Process
guest state is local to the allocation. If Slurm kills the job before
shutdown finishes, the node's last heartbeat expires in Redis. The next
allocation starts with a new node ID after requeue.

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
