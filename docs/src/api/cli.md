# CLI Reference

The `ih` command-line interface for managing IronHypervisor.

## Global Options

```bash
ih [OPTIONS] <COMMAND>

Options:
  -v, --verbose  Enable verbose logging
  -h, --help     Print help
  -V, --version  Print version
```

Commands: `t1`, `t2`, `serve`, `completions`, `info`.

`--config`, `--log-level`, `--quiet` and `--json` were documented here and do
not exist. `ih` reads no configuration file at all, and its verbosity is
`--verbose` or `RUST_LOG`.

## Commands

### Type-2 (Hosted) Hypervisor

#### Create VM

```bash
ih t2 create [OPTIONS] --name <NAME>

Options:
  --name <NAME>       VM name (required)
  --cpu <N>           CPU cores [default: 2]
  --memory <SIZE>     Memory (e.g., 4G, 4096M) [default: 4G]
  --disk <SIZE>       Disk size [default: 20G]
  --gpu               Enable GPU
  --network <MODE>    Network mode (nat, bridge, host) [default: nat]
  --image <IMAGE>     Base image

Examples:
  ih t2 create --name dev --cpu 4 --memory 8G
  ih t2 create --name ml --cpu 8 --memory 32G --gpu --disk 100G
```

#### List VMs

```bash
ih t2 list [OPTIONS]

Options:
  --status <STATUS>   Filter by status (running, stopped, paused)
  --format <FORMAT>   Output format (table, json, yaml)

Examples:
  ih t2 list
  ih t2 list --status running
  ih t2 list --json
```

#### Start VM

```bash
ih t2 start <NAME|ID>

Examples:
  ih t2 start my-vm
  ih t2 start vm-550e8400
```

#### Stop VM

```bash
ih t2 stop [OPTIONS] <NAME|ID>

Options:
  --force    Force stop (don't wait for graceful shutdown)

Examples:
  ih t2 stop my-vm
  ih t2 stop --force my-vm
```

#### Delete VM

```bash
ih t2 delete [OPTIONS] <NAME|ID>

Options:
  --force    Don't prompt for confirmation

Examples:
  ih t2 delete my-vm
  ih t2 delete --force my-vm
```

#### Execute a Script

The subcommand is `script`, and it runs an agent script rather than an
arbitrary command line. There is no `ih t2 exec`.

```bash
ih t2 script [OPTIONS] --script <SCRIPT> <NAME>

Options:
  -s, --script <SCRIPT>    Script content or file path
  -t, --timeout <TIMEOUT>  Timeout in seconds [default: 300]

Examples:
  ih t2 script my-vm --script "print('hello')"
  ih t2 script my-vm --script ./provision.rhai
```

#### Status

```bash
ih t2 status <NAME>
```

#### Console and snapshots

Neither has a CLI subcommand. `ih t2 console` and `ih t2 snapshot` were
documented here and do not exist.

Both are reachable over the REST API instead:

```bash
curl http://localhost:8080/api/v1/vms/{id}/console
curl -X POST http://localhost:8080/api/v1/vms/{id}/snapshots
```


### MCP Server

#### Start Server

There is no `ih mcp` subcommand. `ih serve` runs the MCP server, alongside the
REST and gRPC surfaces:

```bash
ih serve [OPTIONS]

Options:
      --grpc-port <GRPC_PORT>        gRPC port [default: 50051]
      --rest-port <REST_PORT>        REST API port [default: 8080]
      --bind <ADDR>                  Address to bind [default: 127.0.0.1]
      --allow-unauthenticated        Serve a non-loopback address with no IH_API_KEY
      --trusted-proxy <ADDR>         Proxy whose X-Forwarded-For is honoured for rate limiting (repeatable)
  -v, --verbose                      Enable verbose logging

Examples:
  ih serve                                          # 127.0.0.1:8080, no key needed
  IH_API_KEY="$(openssl rand -hex 32)" ih serve --bind 0.0.0.0
  ih serve --bind 0.0.0.0 --allow-unauthenticated   # refused unless you opt in
```

`ih serve` is plain HTTP with no TLS. It binds loopback by default. If you expose it, set `IH_API_KEY` and put a TLS-terminating proxy in front of it, and have that proxy append the client address to `X-Forwarded-For`.

- With `IH_API_KEY` set, every route except `GET /health` requires `Authorization: Bearer <IH_API_KEY>`.
- With no key, a non-loopback `--bind` is refused at startup unless `--allow-unauthenticated` is passed, which prints a warning.
- The rate limit (100 requests per minute per client) is keyed on the socket peer. `X-Forwarded-For` is read only from peers listed in `--trusted-proxy`, so a client cannot change its bucket by changing the header.

#### List Tools

No CLI subcommand; `ih mcp tools` was documented here and does not exist. The
running server lists them over HTTP, and the API server `ih2` serves the
per-vendor schemas:

```bash
curl http://localhost:8080/mcp/tools              # ih serve
curl http://localhost:8080/agentic/tools/openai   # ih2 serve
curl http://localhost:8080/agentic/tools/anthropic
curl http://localhost:8080/agentic/tools/gemini
```

### System

#### Info

```bash
ih info
```

Version and system information. There is no `ih version` subcommand; `ih
--version` prints the version alone.

`ih doctor` was documented here and does not exist. Nothing checks hypervisor
support, VT-x, IOMMU or GPU passthrough from the command line.

## Environment Variables

| Variable     | Description                                     |
| ------------ | ----------------------------------------------- |
| `IH_API_KEY` | MCP server API key; without it, it runs unauthenticated |
| `RUST_LOG`   | Log filter, e.g. `RUST_LOG=info`                 |

`IH_LOG_LEVEL`, `IH_CONFIG_FILE` and `IH_DATA_DIR` were documented here and are
read by nothing. The API server `ih2` has its own variables, all prefixed
`IH2_` — see `docs/src/getting-started/configuration.md`.

## Completion

Generate shell completions:

The subcommand is `completions`, plural:

```bash
# Bash
ih completions bash > /etc/bash_completion.d/ih

# Zsh
ih completions zsh > ~/.zsh/completions/_ih

# Fish
ih completions fish > ~/.config/fish/completions/ih.fish

# PowerShell
ih completions powershell > $PROFILE.d/ih.ps1
```
