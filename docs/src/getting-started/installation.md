# Installation

This guide covers installing IronHypervisor on various platforms.

## Requirements

### System Requirements

| Component | Minimum                             | Recommended                 |
| --------- | ----------------------------------- | --------------------------- |
| CPU       | x86_64 with VT-x/AMD-V              | Modern CPU with VT-d/AMD-Vi |
| RAM       | 8 GB                                | 32 GB+                      |
| Storage   | 20 GB                               | 100 GB+ SSD                 |
| OS        | Linux 5.10+, Windows 10+, macOS 12+ | Latest stable               |

### Platform-Specific Requirements

**Linux:**
- KVM kernel module (`kvm`, `kvm_intel` or `kvm_amd`)
- `/dev/kvm` access (add user to `kvm` group)

**Windows:**
- Windows Hypervisor Platform (WHPX) enabled
- Hyper-V capabilities

**macOS:**
- Hypervisor.framework support (Apple Silicon or Intel)

## Installation Methods

### From Source (Recommended)

```bash
# Clone the repository
git clone https://github.com/nervosys/IronHypervisor
cd IronHypervisor

# Build release binaries
cargo build --release

# Install to system path
cargo install --path crates/ih-cli
```

### Pre-built Binaries

Download from [GitHub Releases](https://github.com/nervosys/IronHypervisor/releases):

```bash
# Linux
curl -LO https://github.com/nervosys/IronHypervisor/releases/latest/download/ih-linux-x86_64.tar.gz
tar xzf ih-linux-x86_64.tar.gz
sudo mv ih /usr/local/bin/

# macOS
curl -LO https://github.com/nervosys/IronHypervisor/releases/latest/download/ih-darwin-arm64.tar.gz
tar xzf ih-darwin-arm64.tar.gz
sudo mv ih /usr/local/bin/

# Windows (PowerShell)
Invoke-WebRequest -Uri "https://github.com/nervosys/IronHypervisor/releases/latest/download/ih-windows-x86_64.zip" -OutFile ih.zip
Expand-Archive ih.zip -DestinationPath C:\Program Files\IronHypervisor
```

### Cargo Install

```bash
cargo install ironhypervisor
```

## Verify Installation

```bash
# Check version
ih --version

# Verify hypervisor support
ih doctor

# Expected output:
# ✓ Hypervisor support: KVM
# ✓ CPU virtualization: Intel VT-x
# ✓ IOMMU support: Intel VT-d
# ✓ GPU passthrough: Available
```

## Post-Installation Setup

### Linux: KVM Permissions

```bash
# Add user to kvm group
sudo usermod -aG kvm $USER

# Verify access
ls -la /dev/kvm
```

### Windows: Enable WHPX

```powershell
# Enable Windows Hypervisor Platform
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform

# Restart required
Restart-Computer
```

### macOS: Hypervisor Entitlements

For development builds, you may need to sign with hypervisor entitlements:

```bash
codesign --entitlements entitlements.plist --force -s - ./target/release/ih
```

## Next Steps

- [Quick Start](./quick-start.md) - Create your first VM
- [Configuration](./configuration.md) - Configure IronHypervisor settings
