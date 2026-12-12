# Admission queue: creates that wait for room

By default the control plane refuses a create at once (503) when no live
node has room for it, and the client decides when to try again. Under load,
the sandboxes then go to whoever retries fastest.

`hv2-control-plane --admission-wait SECS` makes such a create wait in line
instead. When room appears, the oldest waiting create tries the nodes first.
Nothing changes while there is room: with nobody in line, a create goes
straight to the nodes as it does without a queue.

```text
hv2-control-plane ... \
    --admission-wait 30 \            # how long one request waits (1 to 600 s)
    [--admission-queue-max 1024] \   # tickets held at once
    [--admission-ticket-ttl 60]      # how long a ticket keeps its place
```

It applies to every create the control plane places: E2B `POST /sandboxes`
and `POST /v2/sandboxes`, and Daytona's creates, which go through the same
path.

## What a client sees

- **Room appears within the wait.** The create waits and then answers as it
  would have: 201 with the descriptor, or the node's own refusal.
- **No room within the wait.** 503, with the create's place in line:

  ```json
  {
    "code": 503,
    "message": "no node has room; this create is number 3 in line. Send x-hm-queue-ticket back to keep its place",
    "queueTicket": "6d1f0c2e-...",
    "queuePosition": 3
  }
  ```

  The ticket is also in the `x-hm-queue-ticket` response header, with
  `Retry-After: 1`. Retrying the same create with that header resumes the
  place, ahead of every create that arrived after it. Without the header,
  the retry joins at the back.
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
  for a template only full nodes offer and a younger create could land on
  another node. That is the cost of an order clients can rely on.
- A named create (`metadata["hm.name"]`) waits like any other until a node
  takes it. A node that refuses a named create still ends it at once, as
  without a queue, because its outcome must be reconciled, not retried.

## Several control planes

The line lives in each control plane's memory. With one control plane, it is
the cluster's order. With several replicas behind a load balancer, each keeps
its own line, and the nodes remain the authority on their capacity, as they
are without a queue. Two replicas may each send their front create to the
same freed slot; the node refuses one, which waits again. A ticket is known
only to the replica that issued it: sent to another, it is a new arrival
there. To keep places across retries, route a client back to the same
replica, or run one control plane.

## Metrics

With the queue on, `/metrics` adds:

| Metric | Meaning |
| --- | --- |
| `hv2_control_creates_queued_total{result="queued"}` | Creates that waited in this instance's line, whatever came of it |
| `hv2_control_admission_waiting` | Creates waiting in the line now |
| `hv2_control_admission_tickets` | Tickets held, waiting or kept for a retry |

A create that waited and still found no room counts in
`hv2_control_creates_total{result="full"}`, as before.

## Code

`crates/hv2-cluster/src/admission.rs` (the line) and `create_with_ticket`
and `admitted` in `crates/hv2-cluster/src/control.rs` (where creates use
it). Tests: the unit tests in `admission.rs`, and in
`crates/hv2-cluster/tests/control_plane.rs`
`creates_past_capacity_wait_in_line_and_land_oldest_first`,
`a_create_out_of_waiting_time_keeps_its_place_with_its_ticket`,
`a_full_admission_queue_refuses_at_once_with_no_ticket` and
`admission_metrics_count_queued_creates`.
