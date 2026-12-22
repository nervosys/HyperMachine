# Admission queue: creates that wait for room

By default the control plane refuses a create at once (503) when no live
node has room for it, and the client decides when to try again. Under load,
the sandboxes then go to whoever retries fastest.

`ih2-control-plane --admission-wait SECS` makes such a create wait in line
instead. When room appears, the oldest waiting create tries the nodes first.
Nothing changes while there is room: with nobody in line, a create goes
straight to the nodes as it does without a queue.

```text
ih2-control-plane ... \
    --admission-wait 30 \            # how long one request waits (1 to 600 s)
    [--admission-queue-max 1024] \   # tickets held at once
    [--admission-ticket-ttl 60]      # how long a ticket keeps its place
```

It applies to every create the control plane places: E2B `POST /sandboxes`
and `POST /v2/sandboxes`, and Daytona 0.x (`POST /api/sandbox`) and 2.x
(`POST /api/v2/sandboxes`) creates, which all go through the same path and
honor `x-ih-queue-ticket`.

## CPU units, budgets and impossible requests

Each node advertises its sandbox slot limit (`capacity`, `running`) and,
when configured (`IH2_NODE_CPU_BUDGET` or a Slurm pilot's
`SLURM_CPUS_PER_TASK`), its allocatable core budget (`allocatable_cores`,
`cores_used`). Admission enforces both limits simultaneously.

| Create API | CPU field | Units, rounding and default |
| --- | --- | --- |
| E2B (`POST /sandboxes`, `POST /v2/sandboxes`) | `cpuCount` | Positive integer cores (`1..=64`); omitted or `null` defaults to the template's `cpu_count` (minimum `1`). `0`, negative, non-integer, or `> 64` returns `400`. |
| Daytona 0.x (`POST /api/sandbox`) | `cpu` | Whole or fractional cores, rounded up with `ceil()` and clamped to at least `1`; omitted defaults to the template's `cpu_count` (minimum `1`). Values above `64` return `400`. |
| Daytona 2.x (`POST /api/v2/sandboxes`) | `cpu` (or `cores_max`) | Whole or fractional cores, rounded up with `ceil()` and clamped to at least `1`; omitted defaults to the template's `cpu_count` (minimum `1`). Values above `64` return `400`. |

Before entering the queue or issuing a ticket, `preflight_admission` rejects
malformed or impossible requests at once so they can never stall the line:

- Invalid `cpuCount` or invalid `metadata["ih.name"]`: **400**.
- Unknown or unoffered template: **404**.
- `cpuCount` exceeding every active (`capacity > 0`) offering node's
  `max_request_cores()` (for example requesting 8 cores on a 4-core Slurm
  pilot pool, or >1 core when only single-vCPU wasm nodes offer the
  template): **422**, with no ticket.

## What a client sees

- **Room appears within the wait.** The create waits and then answers as it
  would have: 201 (E2B) or 200 (Daytona) with the descriptor, or the node's
  own refusal.
- **No room within the wait.** 503, with the create's place in line:

  ```json
  {
    "code": 503,
    "message": "no node has room; this create is number 3 in line. Send x-ih-queue-ticket back to keep its place",
    "queueTicket": "6d1f0c2e-...",
    "queuePosition": 3
  }
  ```

  The ticket is also in the `x-ih-queue-ticket` response header, with
  `Retry-After: 1` (including on Daytona 0.x and 2.x creates). Retrying the
  same create with that header resumes the place, ahead of every create that
  arrived after it. Without the header, the retry joins at the back.
- **The line is full** (`--admission-queue-max`). 503 at once with no
  ticket, as without a queue.

Choose `--admission-wait` below your clients' request timeouts. An SDK that
gives up first never sees the ticket, and its place lapses after
`--admission-ticket-ttl`.

## How the line works

- Each waiting create holds a ticket, numbered in arrival order. Only the
  oldest ticket whose request is still open may try the nodes. It looks for
  room every 250 ms and the rest wait behind it.
- A ticket whose request has gone, because it timed out or the client hung
  up, keeps its number but is passed over while nobody waits on it, so an
  absent client cannot stall the line. It is forgotten after
  `--admission-ticket-ttl` seconds.
- A ticket belongs to the principal (or team) that created it. Sent back by
  anyone else, it is a new arrival.
- The line is strict. The oldest waiting create goes first even when it asks
  for more cores (or a template) than currently free while a younger create
  could fit. That is the cost of an order clients can rely on.
- A named create (`metadata["ih.name"]`) waits like any other until a node
  takes it. A node that refuses a named create still ends it at once, as
  without a queue, because its outcome must be reconciled, not retried.

## Several control planes

With a Redis store, replicas in the same namespace share ticket order,
ownership, expiry and atomic per-node capacity reservations via a single
Lua script (`crates/ih2-cluster/src/admission/shared.lua`). Enable admission
on each replica with matching limits. A retry can present its ticket to any
replica.

- **Atomic reservation:** The oldest active ticket atomically reserves
  `(1 slot, cpuCount cores)` on the least-loaded eligible candidate node
  whose `(free_slots - reserved_slots >= 1)` and
  `(free_cores - reserved_cores >= cpuCount)`.
- **Lease renewal and reconciliation:** While the node creates the sandbox,
  the replica renews its placement lease every `lease / 3` (default lease
  15 s; configurable via `IH2_ADMISSION_LEASE_MS` between 500 and 60,000 ms).
  - On create success or definitive refusal, the replica immediately
    releases the reservation (`finish`) so placed cores are never
    double-charged.
  - On node 503 (no room), the replica yields the reservation (`yield`) and
    keeps the ticket at the front to poll again.
  - On wait timeout or client disconnect, the replica detaches (`detach`),
    dropping any reservation while keeping the ticket in line for
    `--admission-ticket-ttl`.
  - On abrupt replica failure (`SIGKILL`), the placement lease expires
    automatically and surviving replicas reclaim the reservation and resume
    FIFO without oversubscription or leaked cores.
  - On node loss, reservations targeting nodes no longer present in the
    store's live node list are dropped on the next script call.

With an in-memory store, tickets live in the replica that issued them.
To keep places across retries in that setup, route a client back to the same
replica, or run one control plane.

## Rollout, rollback and Redis outages

- **Upgrade:** `shared.lua` decodes both the legacy ticket-array JSON
  format and the `{tickets, reservations, expired}` object format, and
  writes the object format on mutation. Drain or upgrade all replicas
  together (or clear the namespace's `hv2:<namespace>:admission:v1` key
  between versions) so an older array-only replica does not read the new
  object format. Run matching `--admission-wait`, `--admission-queue-max`
  and `--admission-ticket-ttl` flags across replicas, and ensure per-role
  Redis ACLs are updated from `tools/redis-acl.py` (which grants
  `ih2-control-plane` access to `admission:v1` and `+time`).
- **Rollback:** Disabling `--admission-wait` immediately restores direct
  503-on-full placement without touching Redis. If rolling back to an older
  control-plane binary that expects the legacy array format, clear the
  namespace's `hv2:<namespace>:admission:v1` Redis key after draining new
  replicas.
- **Shared-store outage:** Admission fails closed when Redis is unreachable:
  queued creates return `503` instead of admitting uncoordinated bursts,
  and `/metrics` omits the shared `ih2_control_admission_*` gauges until
  Redis responds again.

## Metrics

With the queue on, `/metrics` adds:

| Metric | Meaning |
| --- | --- |
| `ih2_control_creates_queued_total{result="queued"}` | Creates that waited in this instance's line, whatever came of it |
| `ih2_control_admission_waiting` | Creates actively waiting in the line now |
| `ih2_control_admission_tickets` | Tickets held, waiting or kept for a retry |
| `ih2_control_admission_oldest_seconds` | Age in seconds of the oldest actively waiting ticket |
| `ih2_control_admission_reserved_cores` | Cores currently held by in-flight placement reservations |
| `ih2_control_admission_expired_total{reason="ttl"}` | Tickets that lapsed past `--admission-ticket-ttl` |

A create that waited and still found no room counts in
`ih2_control_creates_total{result="full"}`, as before.

## Code and tests

`crates/ih2-cluster/src/admission.rs` (local queue and stats),
`crates/ih2-cluster/src/admission/shared.rs` and `shared.lua` (Redis FIFO
and atomic reservations), and `preflight_admission`, `create_with_ticket`
and `admitted_shared` in `crates/ih2-cluster/src/control.rs` (plus ticket
forwarding in `crates/ih2-cluster/src/control/daytona_api.rs`).

Tests: unit tests in `admission.rs` and `admission/shared.rs` (including
live-Redis crash/node-loss/expiry verification), integration tests in
`crates/ih2-cluster/tests/control_plane.rs`
(`creates_past_capacity_wait_in_line_and_land_oldest_first`,
`a_create_out_of_waiting_time_keeps_its_place_with_its_ticket`,
`a_full_admission_queue_refuses_at_once_with_no_ticket`,
`admission_metrics_count_queued_creates`), and live two-replica Slurm pilot
checks in `tools/check-shared-admission.sh` and
`tools/check-shared-admission-recovery.sh`.
