# Testing

Guidelines for writing and running tests in IronHypervisor.

## Test Structure

```
crates/
  ih2-core/
    src/             # Unit tests in-module (#[cfg(test)])
    tests/           # Integration tests
    benches/         # Benchmarks
      crypto_bench.rs
      vm_bench.rs
      vswitch_bench.rs
  ih2-api/
    benches/
      api_bench.rs
  ih-gui/
    tests/           # State and API type tests
  ih2-cli/
    src/main.rs      # CLI parsing tests
```

## Unit Tests

```rust
#[cfg(test)]
mod tests {
    use super::*;
    
    #[test]
    fn test_vm_creation() {
        let config = VmConfig {
            name: "test".into(),
            cpu_cores: 2,
            memory_mb: 4096,
        };
        
        let vm = Vm::create(config).unwrap();
        assert_eq!(vm.name(), "test");
        assert_eq!(vm.status(), VmStatus::Created);
    }
    
    #[test]
    fn test_vm_not_found() {
        let result = Vm::get("nonexistent");
        assert!(matches!(result, Err(VmError::NotFound(_))));
    }
}
```

## Integration Tests

```rust
// tests/integration.rs
use ironhypervisor::prelude::*;

#[test]
fn test_full_vm_lifecycle() {
    let ih = IronHypervisor::new_local().unwrap();
    
    // Create
    let vm = ih.create_vm("integration-test", 2, 4096).unwrap();
    assert_eq!(vm.status(), VmStatus::Created);
    
    // Start
    vm.start().unwrap();
    assert_eq!(vm.status(), VmStatus::Running);
    
    // Execute
    let result = vm.exec("echo hello").unwrap();
    assert_eq!(result.stdout.trim(), "hello");
    
    // Stop
    vm.stop().unwrap();
    assert_eq!(vm.status(), VmStatus::Stopped);
    
    // Delete
    vm.delete().unwrap();
}
```

## Running Tests

```bash
# All tests (excludes nightly-only crates)
cargo test --workspace --exclude ih1-boot --exclude ih1-core

# Specific crate
cargo test -p ih2-core

# Specific test
cargo test test_vm_creation

# With output
cargo test -- --nocapture

# Ignored tests (require hardware)
cargo test -- --ignored
```

## Benchmarks

```bash
# All ih2-core benchmarks
cargo bench -p ih2-core

# Individual benchmark suites
cargo bench -p ih2-core --bench crypto_bench    # FIPS crypto (AES, SHA, HMAC, HKDF)
cargo bench -p ih2-core --bench vm_bench        # Guest memory, snapshots, registers
cargo bench -p ih2-core --bench vswitch_bench   # MAC table, VLAN sets, packet forwarding

# API benchmarks
cargo bench -p ih2-api --bench api_bench        # Ontology, tool formats, request parsing
```
