#!/usr/bin/env bash
# Run once per allocated node with srun.
set -euo pipefail

: "${SLURM_JOB_ID:?run within a Slurm allocation}"
: "${SLURM_CPUS_PER_TASK:?set --cpus-per-task}"
: "${IH2_SLURM_STORE:?set the cluster store URL}"
: "${IH2_CLUSTER_TOKEN:?set the cluster token}"
: "${IH2_SLURM_ROOTFS:?set the base root filesystem directory}"
: "${IH2_SLURM_AGENT:?set the guest agent executable}"

fail() { printf '%s\n' "$*" >&2; exit 2; }
positive() { [[ $1 =~ ^[1-9][0-9]{0,8}$ ]]; }
[[ $EUID != 0 ]] || fail 'Run pilots as an unprivileged user'
positive "$SLURM_CPUS_PER_TASK" || fail 'Invalid Slurm CPU count'

if positive "${SLURM_MEM_PER_NODE:-}"; then
    memory=$SLURM_MEM_PER_NODE
elif positive "${SLURM_MEM_PER_CPU:-}"; then
    memory=$((SLURM_MEM_PER_CPU * SLURM_CPUS_PER_TASK))
else
    fail 'Set --mem or --mem-per-cpu for the allocation'
fi
guest_memory=${IH2_SLURM_GUEST_MEMORY_MB:-512}
guest_cpus=${IH2_SLURM_GUEST_CPUS:-1}
overhead=${IH2_SLURM_DAEMON_MEMORY_MB:-256}
positive "$guest_memory" && positive "$guest_cpus" && positive "$overhead" ||
    fail 'Guest and daemon resource settings must be positive integers'
((guest_memory >= 256 && guest_memory % 2 == 0)) ||
    fail 'Guest memory must be an even number of MiB and at least 256'
cpu_slots=$((SLURM_CPUS_PER_TASK / guest_cpus))
memory_slots=$(((memory - overhead) / guest_memory))
capacity=$((cpu_slots < memory_slots ? cpu_slots : memory_slots))
((capacity > 0)) || fail 'The allocation cannot hold a guest and the daemon'

host=${SLURMD_NODENAME:-$(hostname -s)}
if [[ -n ${IH2_SLURM_ADVERTISE_IP:-} ]]; then
    address=$IH2_SLURM_ADVERTISE_IP
else
    address=$(
        getent ahostsv4 "$host" 2>/dev/null \
            | awk '$1 !~ /^127\./ && $1 != "0.0.0.0" { print $1; exit }' \
            || true
    )
fi
[[ $address =~ ^[0-9]+(\.[0-9]+){3}$ && $address != 127.* && $address != 0.0.0.0 ]] ||
    fail 'Set IH2_SLURM_ADVERTISE_IP to a reachable IPv4 address'
api_port=${IH2_SLURM_API_PORT:-3980}
proxy_port=${IH2_SLURM_PROXY_PORT:-3981}
positive "$api_port" && positive "$proxy_port" &&
    ((api_port <= 65535 && proxy_port <= 65535 && api_port != proxy_port)) ||
    fail 'Set distinct valid API and proxy ports'

pid=""
signaled=0
scratch=""
cleanup() {
    [[ -n $scratch ]] && rm -rf -- "$scratch"
}
forward_term() {
    signaled=1
    [[ -n $pid ]] && kill -TERM "$pid" 2>/dev/null || true
}
trap cleanup EXIT
trap forward_term TERM INT

scratch=$(mktemp -d "${SLURM_TMPDIR:-${TMPDIR:-/tmp}}/ih2-pilot.XXXXXXXX")
export IH2_NODE_CPU_BUDGET=$SLURM_CPUS_PER_TASK
if [[ -n ${IH2_SLURM_IMAGE_CACHE:-} ]]; then
    export IH2_PROCESS_IMAGE_CACHE="$IH2_SLURM_IMAGE_CACHE"
fi
daemon=${IH2_SLURM_DAEMON:-ih2-sandboxd}
"$daemon" --backend process --rootfs "$IH2_SLURM_ROOTFS" \
    --guest-agent "$IH2_SLURM_AGENT" --process-dir "$scratch/process" \
    --process-scope off --process-disk-mb "${IH2_SLURM_GUEST_DISK_MB:-1024}" \
    --cpu-cores "$guest_cpus" --memory-mb "$guest_memory" --capacity "$capacity" \
    --bind "$address" --port "$api_port" --proxy-port "$proxy_port" \
    --cluster-store "$IH2_SLURM_STORE" --cluster-namespace "${IH2_SLURM_NAMESPACE:-default}" \
    --node-id "slurm-${SLURM_JOB_ID}-${SLURM_RESTART_COUNT:-0}-$host" \
    --advertise-api "http://$address:$api_port" --advertise-proxy "$address:$proxy_port" "$@" &
pid=$!
if ((signaled)); then
    kill -TERM "$pid" 2>/dev/null || true
fi
# Re-enter wait when interrupted by a trapped signal so bash collects the
# daemon's true exit status (0 on clean drain) rather than 128+SIGTERM.
while :; do
    signaled=0
    status=0
    wait "$pid" || status=$?
    if ((signaled)); then
        continue
    fi
    exit "$status"
done
