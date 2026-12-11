# Block disks

A disk is a persistent ext4 block device that one sandbox holds at a time. The
guest sees it as `/dev/vda` (`/dev/wda` in a [wasm machine](WASM_BACKEND.md#disks)),
mounted at the path the sandbox asked for. When that
sandbox ends, the disk is free, and the next sandbox that asks for it gets the
same files. This is the counterpart to [volumes](VOLUMES.md). A volume is a
directory that many guests share live over 9P. A disk is exclusive and is served
at block-device speed.

Disks are served by Linux sandbox nodes (`hv2-sandboxd`). The control plane does
not route them yet; see [Limits](#limits).

## Using one

```sh
# On the node: a 1 GiB disk, formatted on creation
curl -s -X POST localhost:3980/disks -d '{"name":"workspace","sizeMiB":1024}'

# A sandbox holding it, mounted at /data
curl -s -X POST localhost:3980/sandboxes \
  -d '{"timeout":600,"diskMount":{"name":"workspace","path":"/data"}}'

# Which sandbox holds which disk
curl -s localhost:3980/disks
```

With `hm`: `hm vm disk create workspace --size-mib 1024`, `hm vm disk list`,
`hm vm disk inspect <diskID>`, `hm vm disk delete <diskID>`, and
`hm vm create --disk workspace:/data`.

| Route | What it does |
|---|---|
| `POST /disks` | `{"name","sizeMiB"}`. Creates a sparse image of 16 MiB to 1 TiB and formats it ext4 on the host with `mkfs.ext4`, which the node must have (e2fsprogs). The response is 201 with `diskID`, or 409 if the name is taken. |
| `GET /disks`, `GET /disks/{diskID}` | Each disk with `diskID`, `name`, `sizeMiB` and `attachedTo` (the sandbox holding it, or `null`). |
| `DELETE /disks/{diskID}` | Deletes the disk and its image. Refused with 409 while a sandbox holds it. |
| `"diskMount": {"name","path"}` on `POST /sandboxes` | Attaches the disk and mounts it at `path`. The response is 404 if no disk has that name, and 409 if another sandbox holds it. |

The ID is derived from the name (`disk-…`), as a volume's is, and from the team
too, so two teams can each have a disk of one name.

## Whose a disk is

A disk made for a team belongs to it, as a volume does. The control plane sends
the team in the `x-hv2-sandbox-team` header, which the node reads only on a
clustered node with a cluster token (a node without one refuses the header with
503):

- `GET /disks`, `GET` and `DELETE /disks/{diskID}`: a team sees and deletes only
  its own disks. Another team's disk is 404, and is not removed.
- `POST /disks` makes the disk for the caller's team, and `diskMount` on create
  finds only that team's disk of the name. A request with no header (an
  administrator's) sees every disk, and its sandbox attaches only a disk with no
  team.
- A disk made before teams has no team, so only an administrator sees or attaches
  it.
- A checkpoint restore or a fork makes its copy for the same team as the disk.

The control plane has no `/disks` route, so these are the node's own routes, and
the cluster token is what makes the team header believable: whoever holds it can
send any team.

## What holds a disk

Each disk is a directory `<disk-dir>/<diskID>/` holding `disk.img` and
`meta.json`. `attachedTo` is written into `meta.json` with an atomic rename
under a lock, so two sandboxes asking for one disk at once cannot both be told
yes. A claim counts only while the daemon that made it is running. If the daemon
dies, its VMs die with it, and a restarted daemon treats their claims as free
rather than leaving the disk held forever.

That is why a disk directory belongs to one node. It is `--disk-dir`, or
`<temp>/hv2-sandboxd-disks` by default, and never the shared snapshot store:
two daemons sharing one directory would each treat the other's claims as stale.

A guest's writes go to the image on the vCPU thread that issued them, before the
guest sees them complete. A guest flush is an `fsync` of the image. Write-back
caching, discard and write-zeroes are not offered.

## The disk slot: restoring a sandbox with a disk

By default a sandbox that asks for a disk cold-boots, because the template's
guest booted with no disk and virtio-mmio cannot add one later. That makes it
slower to create, and its pause and fork write the whole of its memory.

Start the node with `--disk-slot` and every template guest boots with a small
empty placeholder disk instead. A sandbox that asks for a disk is then restored
from the template like any other, or taken from the [warm pool](WARM_POOL.md),
and the placeholder is swapped for the real disk: the guest is told its disk
changed size, drops what it had cached of the placeholder, and mounts it. Its
pause and fork then write only what it changed.

On the host this was measured on, with a 64 MiB disk (medians, release build):

| | Without the slot | With `--disk-slot` |
|---|---:|---:|
| Create with a disk | 262 ms | 61 ms |
| Pause | 179 ms | 5.6 ms |
| Resume | 53 ms | 17.6 ms |
| Fork, one way, with its disk | 233 ms | 29 ms |

What it costs and changes:

- **Every sandbox on the node has a `/dev/vda`,** whether it asked for a disk or
  not. Without one it is a 1 MiB empty disk of that sandbox's own: anonymous,
  private, and gone with the sandbox.
- **Templates are rebuilt.** A guest that booted with the slot is a different
  template from one that did not, so the node makes its own on first start with
  the flag. A named snapshot taken before the flag was set has no slot, and a
  create from it with a disk fails at the mount.
- **A copy is a reflink where the filesystem has them.** Checked on XFS (see the 2026-10-25 reflink evidence under benchmarks); the fork's copy is a block-by-block copy where
  the filesystem has no reflinks.

Evidence: [real KVM: the disk slot, with timings against the same build without it](benchmarks/2026-10-08/disk-slot-kvm/README.md).

## Pausing a sandbox with a disk

A sandbox holding a disk can be paused and resumed, by request, by `autoPause`,
or when idle. Its memory goes to the node's disk as any pause does, and it comes
back as the same guest: its processes running, the disk still mounted, and
anything it had written but not yet flushed still in its page cache.

- **The disk stays claimed** while the sandbox is paused, so no other sandbox
  can attach it and change it underneath. Ending the paused sandbox gives the
  disk back.
- **Only this node resumes it.** The disk is on this node, so the pause is not
  published to a shared snapshot store, and a paused sandbox with a disk does
  not survive the daemon restarting.

Evidence: [real KVM: a sandbox with a disk paused and resumed, with unflushed writes](benchmarks/2026-10-08/disk-pause-kvm/README.md).

## Forking a sandbox with a disk

`POST /sandboxes/{id}/fork` works for a sandbox holding a disk. Each fork is the
source as it was at that moment, memory and disk: its processes running, the
disk mounted, and writes it had not yet flushed still in its page cache.

- **Each fork gets its own disk,** a copy of the source's made while the source
  is paused, just after its memory is written. So the copy is exactly the disk
  that memory describes. Source and forks are independent from then on.
- **The copies are ordinary disks,** named `<source disk>-fork-<fork ID>`. A
  fork's disk outlives the fork, and can be attached to another sandbox by that
  name, or deleted.
- **How long the source is paused** depends on the filesystem under
  `--disk-dir`. Where it has reflinks (XFS, Btrfs) a copy shares the source's
  blocks until they diverge and takes no time. Elsewhere (ext4) every allocated
  block is copied, once per fork, and the source waits for all of them.
- **At most 8 forks in one request,** for that reason. A larger count is refused
  before anything is paused.
- **The whole of the source's memory is written,** as for a pause, since a
  sandbox with a disk booted and was not restored from a template.
- **A fork [of another size](REBOOT.md#on-a-fork)** has no memory of its
  source, so none is written; the source is paused only for the copy. Its
  disk is then as after a power cut: writes the source had not flushed are
  not on it. Run `sync` in the source first.

Evidence: [real KVM: a sandbox forked with its disk, unflushed writes included](benchmarks/2026-10-08/disk-fork-kvm/README.md).

## Checkpoints of a sandbox with a disk

`POST /sandboxes/{id}/checkpoints` with a `name` works for a sandbox that
holds a disk. While its guest is paused, just after its memory is written,
the node copies the disk's image beside the checkpoint (a reflink where the
filesystem has them, which costs nothing until the two diverge; elsewhere
every allocated block, with the guest waiting; the copy shared extents with the disk on a loop-mounted XFS and Btrfs and not on ext4, [one run each](benchmarks/2026-10-25/disk-checkpoint-reflink-kvm/README.md)). Memory and disk are of the
same moment.

Restoring (`POST .../checkpoints/{name}/restore`) **never writes to the disk
the sandbox holds**. It makes a **new disk** from the copy, named for the old
(`NAME-restored-NNNNNNNN`), starts the replacement guest on it, and only then
swaps. The disk the sandbox held until then is let go, unchanged and with
everything written since the checkpoint, to attach to another sandbox by name
or delete. If the replacement does not come up, the new disk is deleted and
the sandbox keeps what it had. Restoring the same checkpoint again makes
another new disk from the same copy.

So: a checkpoint of a sandbox with a disk costs the disk's allocated size
again on the node, up to the limit per sandbox; deleting the checkpoint, or
the sandbox ending, removes the copy; restoring leaves the earlier disks
behind for you to delete. The copy is as after a power cut for anything the
guest had not flushed, as a fork's is: run `sync` first. Checkpoints are kept
in the node's memory, as they are for any sandbox, so a node restart forgets
them.

Evidence: [real KVM, memory and disk back as they were, the old disk kept, a
failed restore leaving nothing](benchmarks/2026-10-23/disk-checkpoint-kvm/README.md).

## What a sandbox with a disk cannot do

- **Restore from a template, unless the node has `--disk-slot`.** virtio-mmio
  has no hot-plug, and a template's guest booted with no disk has no driver
  bound to one. Without the [disk slot](#the-disk-slot-restoring-a-sandbox-with-a-disk)
  a sandbox with a disk cold-boots, which is slower to create than a template
  restore. Sandboxes without a disk are unaffected.
- **Snapshot, or an automatic checkpoint.** A template baked from it would
  boot guests against a disk that has moved on, and the node will not copy a
  disk on a timer. Both answer 409. A checkpoint **by name** is allowed; see
  below.
- **Start from a snapshot.** This is refused with 400 for the same reason.

## Limits

- **Node-local.** The control plane neither forwards `/disks` nor places a
  sandbox on the node that holds its disk. Use the node API directly. The
  control plane's rendezvous placement suits volumes on shared storage. It is
  wrong for disks, whose image is on one node, and is not reused for them.
- **Moving between nodes** is not supported. A disk moves between sandboxes on
  the node that holds it.
- **Raw images only.** The image is not copy-on-write and has no snapshots of
  its own.
- **Power-loss durability** has not been tested beyond `fsync` on a guest flush.

Evidence: [real KVM move between sandboxes, and daemon restart](benchmarks/2026-10-06/block-disk-kvm/README.md).
