# The guest variable store

A VM can be given a variable store: a 4 MiB file that the guest sees as memory and that survives VM restarts. It is meant for a guest's own boot firmware. IronOS's IronBoot keeps its Secure Boot variables in it: keys, revocations, and the counters that stop an old image from being booted again.

The firmware writes its variables, makes them durable, and locks them. It then hands over to a kernel that can still read them but can no longer change them.

The code is `hv2_core::devices::varstore`; its operator commands are `hm varstore`.

## Attaching one

```rust
let vm = VM::new(config)?;
vm.attach_varstore("/var/lib/hm/guest-a/varstore.img")?; // before provision
vm.provision().await?;
```

- **A missing file** is created full of `0xFF`, which is what erased flash reads as.
- **An existing file** must be exactly 4 MiB.
- **One VM at a time:** the file is locked to the VM until the VM is dropped, so a second VM, or `hm varstore`, cannot open it meanwhile.
  - On Unix this is an advisory lock that every opener takes.
  - On Windows the file is opened without sharing.

## What the guest sees

| Guest-physical | Size | What |
|---|---|---|
| `0xFE000000` | 4 MiB | The store, as ordinary memory: reads and writes cause no exits. The layout inside belongs to the guest. |
| `0xFE400000` | 4 KiB | The control page: MMIO, aligned 32-bit accesses only. |

The guest learns where both are in two ways:
- the kernel command-line token `hv2.varstore=0xfe000000,0x400000,0xfe400000`;
- under PVH, reserved entries in its memory map.

### The control page

| Offset | Register | |
|---|---|---|
| `0x00` | `FLUSH` | Write 1: the region is written back and the file synced before the write completes. |
| `0x04` | `STATUS` | 0 if the last flush or lock succeeded. Otherwise 1 (write-back failed), 2 (sync failed) or 3 (lock failed). |
| `0x08` | `FLUSHES` | Durable flushes since the VM started. |
| `0x0C` | `LOCK` | Write `0x4C4F434B`: the first 2 MiB become read-only until the VM ends. |
| `0x10` | `LOCKED` | 1 once locked. |
| `0x14` | `DROPPED` | Guest writes to the locked half, discarded. |

The hypervisor enforces the lock by mapping the first half again, read-only:
- **On KVM** the memory slot is deleted and re-added with `KVM_MEM_READONLY`.
- **On WHPX** the range is unmapped and mapped again read-only.

A write to the locked half then exits to the host, where it is counted and dropped. On WHPX only a plain `mov` is decoded; any other form of write stops the VM rather than getting through. An 8-byte store reaches the device as two 4-byte ones and counts twice.

A guest reset here ends the VM, so a lock lasts until the VM ends. The next VM maps the file writable again, and its firmware locks it again.

## Snapshots

A snapshot never contains the store: it saves RAM, and the store is not RAM. A guest restored from a snapshot therefore finds the store as it is now. A revocation or counter recorded since the snapshot is kept, so restoring an old snapshot cannot roll Secure Boot state back.

A snapshot records two things about the store: its SHA-256 and whether the guest had locked it. A restore uses them, before it touches guest memory, to:
- **Report** whether the store differs from what the snapshot recorded (`VM::varstore_restore_report()`). It also logs "variable store … differs from snapshot". A difference is expected rather than an error, but the restored guest may hold copies of variables that are no longer true.
- **Put the lock back** if the snapshot's guest had locked the store. A guest restored after its firmware's lock must not find the store writable. A restore never takes a lock away.
- **Refuse a VM with no store.** The restored guest would otherwise write to memory that isn't there.

## Operator commands

`hm varstore` works on a store that no VM has open. It takes the same lock a VM does, and it never creates a store, so a mistyped path is refused rather than turned into a new one.

| Command | Does |
|---|---|
| `hm varstore inspect FILE` | Prints the SHA-256 and how many bytes of each half are still erased, as JSON. |
| `hm varstore export FILE --to COPY` | Copies the store to a new file. On Unix only its owner can read the copy. Refuses to overwrite. |
| `hm varstore erase FILE --yes` | Resets every byte to `0xFF`. |
| `hm varstore import FILE --from COPY --yes` | Replaces the store with a 4 MiB file, such as an export. |

Erasing and importing rewrite a guest's Secure Boot state, and the guest cannot tell. Importing an older export rolls revocations and counters back, which snapshots are designed never to do. So:
- **Both are operator-only.** No route, tool or agent transport serves them, and none should (ontology guardrail `varstore-erase-and-import-are-operator-only`).
- **Both ask for `--yes`.** Without it they say what would happen and change nothing.
- **An import is written in place,** not swapped in, so no VM can open the old file while it is replaced. An import that fails part way leaves part of each; inspect the SHA-256 afterwards.

If a store is ever served to an agent, reading it is an observation and exporting it needs a grant. Erasing and importing stay with the operator.
