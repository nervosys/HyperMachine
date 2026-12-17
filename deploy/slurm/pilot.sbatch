#!/usr/bin/env bash
#SBATCH --nodes=2
#SBATCH --ntasks-per-node=1
#SBATCH --cpus-per-task=4
#SBATCH --mem=4G
#SBATCH --time=01:00:00
#SBATCH --signal=B:TERM@60
set -euo pipefail

: "${HV2_SLURM_PILOT:?set the absolute path to deploy/slurm/pilot.sh}"
srun --kill-on-bad-exit=1 --nodes="$SLURM_JOB_NUM_NODES" \
    --ntasks="$SLURM_JOB_NUM_NODES" --ntasks-per-node=1 \
    --cpus-per-task="$SLURM_CPUS_PER_TASK" bash "$HV2_SLURM_PILOT" "$@" &
step=$!
trap 'kill -TERM "$step" 2>/dev/null || true' TERM INT
while :; do
    status=0
    wait "$step" || status=$?
    kill -0 "$step" 2>/dev/null || exit "$status"
done
