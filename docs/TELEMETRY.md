# Telemetry from a node

A sandbox node (`ih2-sandboxd`) gives its metrics two ways: as Prometheus text
at `/metrics` for a scraper that can reach it, and pushed over OTLP to an
OpenTelemetry collector its operator names. Both are the same numbers, built
once per scrape or push.

## What is measured

| Metric | Kind | What |
|---|---|---|
| `ih2_node_sandboxes_running` | gauge | Sandboxes running on the node |
| `ih2_node_sandboxes_paused` | gauge | Sandboxes suspended to its disk |
| `ih2_node_sandboxes_booting` | gauge | Creations in flight |
| `ih2_node_capacity` | gauge | Sandboxes it will run at once |
| `ih2_node_template` | gauge | Templates sandboxes are restored from |
| `ih2_node_creates_total{result}` | counter | Creations: `ok`, `full`, `rejected`, `error` |
| `ih2_node_sandbox_ends_total{reason}` | counter | Sandboxes ended: `deleted`, `expired` |
| `ih2_node_transitions_total{kind}` | counter | Pauses, resumes, evictions, forks, reboots |
| `ih2_node_create_seconds` | histogram | Request to an answering agent |
| `ih2_node_pause_seconds` | histogram | Suspending a sandbox to disk |
| `ih2_node_resume_seconds` | histogram | Resume request to an answering agent |
| `ih2_node_checkpoint_seconds` | histogram | A fork's source paused for its checkpoint |
| `ih2_node_otlp_pushes_total{result}` | counter | Pushes over OTLP, `ok` or `failed`; only when pushing |

`/metrics` needs no token: it says how many, never whose.

**Not measured here:** anything per sandbox or per machine, or per API key.
Machines are not counted at all yet. A node's numbers are the node's; a
team's own are [pushed by the control plane](#a-teams-own-telemetry).

## Pushing over OTLP

```sh
ih2-sandboxd ... \
  --otlp-endpoint https://collector.example:4318/v1/metrics \
  --otlp-header "Authorization=Bearer $COLLECTOR_TOKEN" \
  --otlp-interval 15
```

Or with OpenTelemetry's own variables, which the flags override:

| | Flag | Variable |
|---|---|---|
| Where | `--otlp-endpoint URL`, the whole URL | `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT`, as it is; or `OTEL_EXPORTER_OTLP_ENDPOINT`, with `/v1/metrics` added |
| Headers | `--otlp-header KEY=VALUE`, repeated | `OTEL_EXPORTER_OTLP_HEADERS` (or `..._METRICS_HEADERS`): `KEY=VALUE,KEY=VALUE`, values percent-encoded |
| How often | `--otlp-interval SECONDS`; 15 unless said, 1 at least | `OTEL_METRIC_EXPORT_INTERVAL`, milliseconds |
| Service | | `OTEL_SERVICE_NAME`; `ih2-sandboxd` unless said |

- **OTLP/HTTP with JSON only.** An `OTEL_EXPORTER_OTLP_PROTOCOL` of anything
  else (`grpc`, `http/protobuf`) stops the node at start, rather than sending
  JSON to a port that expects gRPC. A collector's OTLP HTTP receiver takes
  JSON; its gRPC port, 4317 by convention, does not.
- **Each push is everything, cumulative.** Counters and histograms count from
  when the node started, so a push that fails loses nothing: the next one
  carries it. A failure is logged when pushes start failing and when they
  work again, not every time, and counted in
  `ih2_node_otlp_pushes_total{result="failed"}`.
- **The resource** is `service.name` and `service.instance.id`, the node's
  cluster ID (`local` when it is not in a cluster).
- **Names are OpenTelemetry's.** A counter loses Prometheus's `_total` and a
  histogram its `_seconds`, with its unit `s`; a collector exporting to
  Prometheus puts both back, so the names there are the ones in the table.
- **Header values are not logged**, nor shown when the configuration is.
  Credentials in the URL are refused, since the URL is logged.
- **Only metrics from a node.** A node pushes no logs and no traces. A
  team's destination can also be sent its sandbox events as logs, below.

[Checked against the OpenTelemetry Collector](benchmarks/2026-10-12/otlp-export/README.md):
what it then served as Prometheus was, sample for sample, what the node
served at `/metrics`.

## A team's own telemetry

A team can have the control plane push *its* numbers to a collector it names,
which a node's operator-set push above cannot do:

```sh
# The operator, once: the collectors teams may use.
ih2-control-plane ... --team-otlp-endpoint https://collector.example/teams

# A team (a key with the `telemetry` scope, or `admin`):
curl -X PUT $CONTROL/telemetry -H "x-api-key: $KEY" -H 'content-type: application/json' -d '{
  "endpoint": "https://collector.example/teams/red/v1/metrics",
  "headers": {"Authorization": "Bearer ..."}, "intervalSeconds": 60}'
curl $CONTROL/telemetry -H "x-api-key: $KEY"      # where, header names, how the last push went
curl -X DELETE $CONTROL/telemetry -H "x-api-key: $KEY"
```

| Metric | What |
|---|---|
| `ih_team_sandboxes_running` | The team's sandboxes running now |
| `ih_team_sandboxes_paused` | The team's sandboxes paused |
| `ih_team_vcpus_running` | vCPUs they run with |
| `ih_team_memory_mib_running` | MiB they run with |
| `ih_team_running_seconds_24h` | Running time in the last 24 hours |
| `ih_team_vcpu_seconds_24h` | vCPU-seconds in the last 24 hours |
| `ih_team_memory_gib_seconds_24h` | GiB-seconds in the last 24 hours |

All are gauges, sent as a resource with `service.name` `ironhypervisor`,
`ironhypervisor.team` and `service.instance.id`. The usage figures are a
rolling day, not a running total: a total would mean reading the whole
[usage ledger](USAGE.md), which is never trimmed, on every push.

- **The operator decides where.** The control plane makes the request, from
  inside the operator's network, to an address a team chose. So a
  destination is accepted only under a `--team-otlp-endpoint` prefix (the
  same scheme, host and port, and a path at or below it), and with none
  given a team cannot set one (403) and nothing is sent. It is checked when
  stored and again at each push, so removing a prefix stops what was stored
  under it. **No redirect is followed.**
- **No credentials in the URL, no query.** A key goes in a header: up to 8,
  not the ones that frame a request. Headers are kept as the rest of the
  store is, **unencrypted**, and are never returned or logged; `GET` shows
  their names.
- **Sandbox events as logs.** A destination whose URL ends in `/v1/metrics`
  is also sent the team's sandbox events as OTLP logs, to the same URL with
  `/v1/logs`, under the same operator prefix and with the same headers.
  There is one record for each `sandbox-created`, `-paused`, `-resumed`,
  `-deleted`, `-expired`, `-lost` and `-forked` of the team's sandboxes: its
  `body` and `event.name` the event, its time the event's, `severityText`
  `WARN` for a loss or an expiry and `INFO` otherwise, with
  `ironhypervisor.sandbox`, `.node`, `.template` and `.detail` where there are
  any. Oldest first, at most 500 a push. A push whose logs were refused is
  shown as failed (`logs: 503 ...`) and the same records go again with the
  next. **Nothing from before the destination was stored, or this control
  plane started, is sent**, so a restart replays nothing, and a record
  published while no control plane ran is not sent. Command output is not
  sent.
- **Sandbox lifetimes as traces.** The same destination is sent a span for
  each sandbox that has ended, to `/v1/traces`: named `sandbox`, from its
  `sandbox-created` or `-forked` event to its `-deleted`, `-expired` or
  `-lost`, with its pauses and resumes as the span's events and
  `ironhypervisor.sandbox`, `.node`, `.template` and `.end` as attributes. A
  sandbox is a trace of its own (the trace ID is a hash of its ID); the
  status is OK, or ERROR for a loss. A span goes out when the sandbox ends,
  once, and again after a refused push (`traces: 503 ...`); one whose start
  has aged out of the event tail is not sent. Nothing inside a sandbox
  (commands, requests) is traced.
- **One destination a team**, 15 seconds to an hour between pushes (60
  unless said). A push is sent within 5 seconds of a change, and failures
  are logged when they start and stop, not each time. `GET /telemetry` says
  how the last one went.
- **Each team is sent its own and nobody else's.** A key without a team
  (the operator's) has a destination of its own, for the sandboxes without
  one, labelled `-`.
- **Every control plane given the flag pushes.** With several, a collector
  is sent each team once per instance, told apart by `service.instance.id`.

[Checked on real KVM](benchmarks/2026-10-14/team-telemetry-kvm/README.md).

## Not here

- **A node's numbers per team.** The control plane pushes a team's own;
  `/metrics` on the control plane is still its own, and serves no team's.
- **The `ih2` server and `ih2-core`'s exporter.** `ih2-core` has an OTLP
  exporter of its own behind its `remote-telemetry` feature, which no
  shipped binary turns on. `ih2-core`'s `[observability]` table is
  parsed by nothing either, so `config.example.toml` no longer has one. What is described here is
  the node's.
