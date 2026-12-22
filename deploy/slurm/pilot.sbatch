#!/usr/bin/env bash
#SBATCH --nodes=2
#SBATCH --ntasks-per-node=1
#SBATCH --cpus-per-task=4
#SBATCH --mem=4G
#SBATCH --time=01:00:00
#SBATCH --signal=B:TERM@60
set -euo pipefail

: "${IH2_SLURM_PILOT:?set the absolute path to deploy/slurm/pilot.sh}"
step=""
signaled=0
forward_term() {
    signaled=1
    [[ -n $step ]] && kill -TERM "$step" 2>/dev/null || true
}
trap forward_term TERM INT

srun --kill-on-bad-exit=1 --nodes="$SLURM_JOB_NUM_NODES" \
    --ntasks="$SLURM_JOB_NUM_NODES" --ntasks-per-node=1 \
    --cpus-per-task="$SLURM_CPUS_PER_TASK" bash "$IH2_SLURM_PILOT" "$@" &
step=$!
if ((signaled)); then
    kill -TERM "$step" 2>/dev/null || true
fi
while :; do
    signaled=0
    status=0
    wait "$step" || status=$?
    if ((signaled)); then
        continue
    fi
    exit "$status"
done
