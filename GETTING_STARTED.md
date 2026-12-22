# Getting Started with IronHypervisor

Welcome to IronHypervisor! This guide will help you get started with the high-performance hypervisor framework designed for AI agents.

## Installation

### From Source

```bash
git clone https://github.com/nervosys/IronHypervisor
cd IronHypervisor
cargo build --release
cargo install --path crates/ih-cli
```

### Using Cargo

```bash
cargo install ih-cli
```

## Quick Start

IronHypervisor uses the `ih` command with `t1` (Type 1 bare-metal) or `t2` (Type 2 hosted) subcommands.

### 1. Create Your First VM (Type 2)

```bash
ih t2 create \
  --name my-first-vm \
  --cpu 2 \
  --memory 4 \
  --network \
  --gpu
```

### 2. Start the VM

```bash
ih t2 start my-first-vm
```

### 3. Check Status

```bash
ih t2 status my-first-vm
```

### 4. Stop the VM

```bash
ih t2 stop my-first-vm
```

### 5. List All VMs

```bash
ih t2 list
```

## Using the API

### Start API Servers

```bash
ih serve --rest-port 8080

# gRPC is disabled in this build: --grpc-port is accepted and ignored.
# `ih serve` starts the REST/MCP HTTP server (--rest-port, default 8080).
```

### REST API Examples

```bash
# Create a VM
curl -X POST http://localhost:8080/api/v1/vms \
  -H "Content-Type: application/json" \
  -d '{
    "name": "api-vm",
    "vcpu_count": 4,
    "memory_gb": 8,
    "enable_gpu": false
  }'

# List VMs
curl http://localhost:8080/api/v1/vms

# Get VM status
curl http://localhost:8080/api/v1/vms/{vm_id}

# Start VM
curl -X POST http://localhost:8080/api/v1/vms/{vm_id}/start
```

## AI Agent Integration

### Basic Script Execution

```bash
ih t2 script my-vm --script "vm_state"
```

### From File

```bash
echo 'print("VM: " + vm_name); vm_state' > script.rhai
ih t2 script my-vm --script script.rhai
```

### Programmatic Usage

```rust
use ih2_agent::AgentVM;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create VM
    let vm = AgentVM::builder()
        .name("agent-vm")
        .cpu_cores(4)
        .memory_gb(8)
        .with_tracing()
        .build()
        .await?;
    
    // Start VM
    vm.start().await?;
    
    // Execute agent script
    let result = vm.execute_agent_script(r#"
        if vm_state == "Running" {
            print("VM is healthy");
            true
        } else {
            print("VM needs attention");
            false
        }
    "#).await?;
    
    println!("Result: {}", result);
    
    // Stop VM
    vm.stop().await?;
    
    Ok(())
}
```

## Configuration

Create a `config.toml`:

```toml
[vm]
name = "my-vm"
vcpus = 4
memory_mb = 8192

[network]
enabled = true
interface = "tap0"

[gpu]
enabled = false

[agent]
enabled = true
script_timeout_seconds = 300

[observability]
tracing = true
metrics = true
```

Load configuration:

```rust
use ih2_core::Config;

let config = Config::from_file("config.toml")?;
```

This file is read by *your* code, at the call above, and by nothing else: no
IronHypervisor binary loads it on startup. It is also a different schema from the
API server's — `ih2 serve` reads `ih2.toml` with `[server]`, `[runtime]` and
`[middleware]`, documented in `docs/src/getting-started/configuration.md`. The
two do not share keys, and `ih2 config check` understands only the second.

## Advanced Features

### GPU Passthrough (Type 2)

```bash
ih t2 create \
  --name gpu-vm \
  --gpu
```

### GPU Passthrough (Type 1 - Planned)

```bash
ih t1 create \
  --name gpu-vm \
  --gpu  # Will use direct VFIO passthrough
```

### Network Configuration

```bash
ih t2 create \
  --name net-vm \
  --network
```

### Custom Script Timeout

```bash
ih t2 script my-vm \
  --script "long_running_task()" \
  --timeout 600
```

## Monitoring and Observability

### Enable Tracing

```rust
let vm = AgentVM::builder()
    .with_tracing()
    .build()
    .await?;
```

### Export Metrics

Set OpenTelemetry endpoint:

```toml
[observability]
tracing = true
metrics = true
otlp_endpoint = "http://localhost:4317"
```

### View Logs

```bash
export RUST_LOG=ih=debug
ih t2 start my-vm
```

## Examples

IronHypervisor includes several examples:

```bash
# Basic VM management
cargo run -p ih2-agent --example basic

# AI agent scripting
cargo run -p ih2-agent --example agent_script
```

## Troubleshooting

### VM Won't Start

- Check virtualization is enabled in BIOS
- Verify KVM/WHPX is available
- Check memory availability
- Review logs: `RUST_LOG=debug ih t2 start my-vm`

### Script Timeout

- Increase timeout: `--timeout 600`
- Optimize script logic
- Check resource limits

### GPU Not Available

- Verify GPU drivers installed
- Check IOMMU configuration
- Review GPU passthrough setup

## Next Steps

- Read the [Architecture Guide](docs/architecture.md)
- Explore the [AI Agent API](docs/agent-api.md)
- Review [GPU Virtualization](docs/gpu.md)
- Check out [examples](examples/)

## Getting Help

- GitHub Issues: Report bugs and request features
- Discussions: Ask questions and share ideas
- Documentation: Comprehensive API docs

## Resources

- [GitHub Repository](https://github.com/nervosys/IronHypervisor)
- [API Documentation](https://docs.rs/ih2-core)
- [Examples](examples/)
- [Contributing Guide](CONTRIBUTING.md)

Happy virtualizing! 🚀
