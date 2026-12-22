# HyperMachine is now IronHypervisor

This release renames the project, and its crates, binaries, environment
variables, HTTP headers, metrics and guest-side paths, in one step. There
are no aliases: a script, unit file or dashboard that uses an old name stops
working. The exceptions are data that already exists, which is still found
and still verifies: see [What did not change](#what-did-not-change). This page
lists what changed, what deliberately did not, and how to move a deployment
across.

## The mapping

Every rename follows one rule, so it can be applied mechanically.

| Was | Now | Covers |
|---|---|---|
| `HyperMachine`, `hypermachine`, `HYPERMACHINE` | `IronHypervisor`, `ironhypervisor`, `IRONHYPERVISOR` | the umbrella crate, Helm charts (`deploy/helm/ironhypervisor`, `deploy/helm/ironhypervisor-sandbox`), the container image, Prometheus metrics (`hypermachine_*` → `ironhypervisor_*`), the SDK packages, the Kubernetes label `ironhypervisor.io/sandbox-node`, the ontology namespace |
| `hm`, `hm-*`, `hm_*`, `HM_*` | `ih`, `ih-*`, `ih_*`, `IH_*` | the `ih` CLI (was `hm`), `ih-cli`, `ih-gui`, `ih-tui`, `IH_*` environment variables, `x-ih-*` headers such as `x-ih-queue-ticket`, the `ih_` prefix of new managed API keys, agent ontology operation ids such as `ih_call_tool` |
| `hv2`, `hv2-*`, `hv2_*`, `Hv2*`, `HV2_*` | `ih2`, `ih2-*`, `ih2_*`, `Ih2*`, `IH2_*` | the Type-2 stack: `ih2-core` and the other `ih2-*` crates, the `ih2`, `ih2-sandboxd`, `ih2-control-plane`, `ih2-native-gateway` binaries, `IH2_*` variables, `X-Ih2-*` headers |
| `hv1`, `hv1-*`, `HV1_*` | `ih1`, `ih1-*`, `IH1_*` | the Type-1 (bare-metal) stack |

The rule is applied to whole tokens only: `hmac`, `HMAC` and longer words that
happen to begin with these letters are untouched.

### Inside guests

The guest ABI moved too, so **images and templates built before this release
must be rebuilt**:

| Was | Now |
|---|---|
| kernel parameter `hv2.varstore=` | `ih2.varstore=` |
| `/etc/hv2/image.json`, `defaults.json`, `build-context.json` | `/etc/ih2/...` |
| `/run/hv2-seed`, `/var/lib/hv2/*-ready` | `/run/ih2-seed`, `/var/lib/ih2/*-ready` |
| `HV2_AGENT_*` (guest agent) | `IH2_AGENT_*` |
| `hv2-guest-agentd`, `hv2-computer` | `ih2-guest-agentd`, `ih2-computer` |

The host only writes `ih2.varstore=`. Firmware that reads only the old key
finds no varstore on a new host until it is rebuilt; IronOS's firmware accepts
both.

## What did not change

These are stored formats, not names. Renaming them would orphan data that
already exists, so they keep their old spelling:

- **The Redis key prefix `hv2:`** and the ACL patterns that grant it
  (`~hv2:<namespace>:*`). A control plane after the rename reads the same keys
  as one before it.
- **The snapshot file magic `HV2SNAP`.** Snapshots taken before the rename
  restore after it.
- **The ACPI OEM table id `HMMICROV`, the MP table's OEM and product ids
  (`HV2`, `HYPERMACHINE`) and the vTPM manufacturer `HMVT`.** A guest sees the same firmware tables and TPM
  identity, so measured boot and sealed secrets are unaffected.
- **Cryptographic domain-separation labels**: the audit chain's MAC domain
  (`HyperMachine audit chain v1`), the access log's sandbox-reference label
  (`HyperMachine access resource v1`), the volume-token derivation
  (`hv2-volume-token`), the seal over each managed API key record
  (`hv2-managed-key-v1`, `hv2-managed-key-tombstone-v1`), the secure-boot
  signing prefix (`HyperMachine secure boot v1`) and the shield's signing
  contexts (`hypermachine shield v1`, `... attestation v1`,
  `... directive v1`). Changing any of them would make existing audit chains
  fail verification, existing keys and volume tokens stop working and images
  and policies signed before the rename stop verifying. They are inputs to a MAC or a signature, not names anyone reads.
- **The quotafs on-disk metadata**: the `user.hv2.stat` extended attribute,
  its `HV2` magic and the `.hv2` private directory, so disks written before
  the rename mount after it.
- **The mTLS trust domain default `hv2.local`**, which certificates already
  issued carry in their SPIFFE ids (`--trust-domain` still overrides it).
- **Managed API keys starting `hm_`.** A key is looked up by its hash, not its
  prefix, so existing keys keep working. New keys start `ih_`. The replay
  log's secret redactor recognises both prefixes.
- **Recorded results** under `docs/benchmarks/`, and the released sections of
  `CHANGELOG.md`, which describe what ran under the old names.
- **Published crates.** crates.io keeps `hypermachine`, `hv2-core` and
  `hm-cli` 1.1.0; nothing has been published under the new names yet, so
  install `ih-cli` from source.

### Sandbox metadata

Sandboxes are named with the metadata key `ih.name`, and compose services are
grouped by `ih.compose.project` and `ih.compose.service`. The old keys
(`hm.name`, `hm.compose.*`) are still accepted, in a create request and on a
record stored before the upgrade, and are turned into the new ones before
anything reads them: a client that sends `hm.name` gets a named sandbox, and
a sandbox created before the upgrade keeps its name and its private network.
Responses show the new keys.

### State left under the old name

Host state directories are named after IronHypervisor now: CLI login
sessions (`<config>/ironhypervisor/sessions.json`), local VMs
(`<data>/ironhypervisor/registry.json`), Type-1 state
(`<config>/ironhypervisor/t1`), agent session records
(`<data>/ironhypervisor/context`) and the job store
(`~/.ironhypervisor/jobs`). Where one of these exists only under the old
`hypermachine` (or `.hypermachine`) name, it is used from there, and the
process logs once where it found it and where it belongs. Nothing is moved
for you; move each one when convenient and the notice stops. `IH_JOBS_DIR`,
when set, is used as it is.

Checkpoints leave out the guest agent's directory under both its new name,
`/.ih2`, and its old one, `/.hv2`, so a guest started before the upgrade does
not export the agent's secret either.

A domain-ownership challenge issued before the upgrade asks for a
`_hypermachine-domain` TXT record, which the new verifier does not read.
Challenges expire after ten minutes, so this only affects one in flight
during the upgrade: request it again.

## Moving a deployment across

1. **Upgrade every node and control plane together.** Headers changed name
   (`X-Hv2-*` → `X-Ih2-*`), so an old node and a new control plane do not
   understand each other. Redis needs nothing: its keys did not move.
2. **Rename environment variables** in unit files, Helm values and scripts.
   For files you own, this does the whole mapping:

   ```sh
   sed -E -i \
     -e 's/(^|[^A-Za-z0-9])HV2_/\1IH2_/g' \
     -e 's/(^|[^A-Za-z0-9])HV1_/\1IH1_/g' \
     -e 's/(^|[^A-Za-z0-9])HM_/\1IH_/g' \
     -e 's/(^|[^A-Za-z0-9])hv2-/\1ih2-/g' \
     -e 's/(^|[^A-Za-z0-9])hv1-/\1ih1-/g' \
     -e 's/(^|[^A-Za-z0-9])hm-/\1ih-/g' \
     -e 's/hypermachine/ironhypervisor/g; s/HyperMachine/IronHypervisor/g' \
     FILE...
   ```

   Read the result before applying it to anything that holds Redis ACLs
   (`hv2:` must stay) or snapshot paths.
3. **Replace the binaries**: `hm` → `ih`, `hv2` → `ih2`, `hv2-sandboxd` →
   `ih2-sandboxd`, `hv2-control-plane` → `ih2-control-plane`. Scripts that
   call `hm sandbox ...` call `ih sandbox ...`; subcommands and MCP tool names
   (`sandbox.gpu.*`, `sandbox.vm.*`) are unchanged.
4. **Rebuild templates and images**, for the guest paths above.
5. **Update dashboards, alerts and integrations**: Prometheus metrics are now
   `ironhypervisor_*` and `ih_*`; OTLP telemetry attributes are
   `ironhypervisor.*` and the service name is `ironhypervisor`. Webhook
   receivers read the signature from `ih2-signature` and
   `ih2-signature-timestamp` (was `hv2-...`). Applications behind sandbox web
   access read the signed-in user from `X-IronHypervisor-User` (was
   `X-HyperMachine-User`). gRPC clients regenerate from package `ih2.v1` (was
   `hv2.v1`). Agents that call ontology operations by
   id (`hm_call_tool` and the like) use the `ih_` ids from
   `docs/ontology-operations.json`.
6. **Kubernetes**: the chart is `deploy/helm/ironhypervisor-sandbox` and nodes
   are selected by `ironhypervisor.io/sandbox-node`. Relabel nodes before
   upgrading the release, or the node pods will not schedule.
7. **The egress CA** a sandbox trusts is generated with the common name
   "IronHypervisor sandbox egress CA". A CA loaded from a file is used as it
   is.

The repository moved from `github.com/nervosys/HyperMachine` to
`github.com/nervosys/IronHypervisor`. GitHub redirects the old URL for
clones, fetches and links, but update pinned URLs anyway: the redirect
breaks if a new repository ever takes the old name.
