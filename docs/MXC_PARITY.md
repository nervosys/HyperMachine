# IronHypervisor against mxc

[mxc](https://github.com/microsoft/mxc) (Microsoft eXecution Container) is "a
sandboxed code execution system for running untrusted code (model output,
plugins, and tools) on Windows, Linux, and macOS". It is an SDK that builds into
an application: the application gives a JSON request naming a command and its
containment rules, and mxc picks a backend and runs it.

IronHypervisor's part that plays the same game is [`ih2-sandbox`](SANDBOXES.md): a
Rust library, in the caller's process, that runs a program under limits the
operating system enforces, with `ih sandbox run` as its command-line executor.
This page tracks one against the other. [boat](BOAT_PARITY.md), and
[boxd and exe.dev](PLATFORM_PARITY.md), are tracked apart: they are hosted
services of whole virtual machines, a different game.

mxc's column is from its README, read on 2026-10-09. It is a reading of what the
project says, not a test of it. IronHypervisor's column is from its code and its
tests. mxc publishes no performance figures, so there are none to compare.

## The rule IronHypervisor is built around

A sandbox that silently drops a control is worse than no sandbox. `ih2-sandbox`
reports which controls this host can enforce, and a request for one it cannot
is refused with the reason, unless the caller asked for best effort, in which
case the dropped controls are reported back. Whether mxc does the same is not
something its README settles, so this is stated as IronHypervisor's property and
not as a difference.

## The matrix

| | mxc | IronHypervisor |
|---|---|---|
| In-process SDK | Rust, .NET, Node | Rust in-process. For Node, [a client of the executor](../sdk/node/README.md), not an in-process binding, and not on npm. **No .NET** |
| Standalone executor | `wxc-exec`, taking a JSON request | `ih sandbox exec`, [one JSON request in and one response out](SANDBOXES.md#one-json-request); `ih sandbox run` for flags and live output |
| Versioned request and policy schema | yes, in `schemas/stable` | version 1, with a [JSON Schema](schemas/sandbox-request-v1.schema.json). One version so far, so nothing yet shows how a change is carried |
| Linux process backend | bubblewrap (default), lxc | own: user, PID, mount, network and IPC namespaces, `pivot_root`, cgroup v2, `no_new_privs`. No external tool |
| Linux VM backend | microvm, hyperlight | microVM on IronHypervisor's own VMM |
| Windows process backend | process container (default), plus Windows Sandbox, WSL container, microVM, Hyperlight and isolation session, several marked experimental | job object for memory, process count and CPU time; AppContainer for no-network and for path confinement. Nothing else |
| macOS backend | seatbelt | seatbelt too, [through `sandbox-exec`](SANDBOXES.md#containment-on-macos): no network, confinement to granted paths, denied paths. CPU time and deadline besides. No memory or process-count limit |
| Filesystem policy | read-only, read-write and denied path lists | Read-only and read-write [path grants](SANDBOXES.md#path-grants), and [`confine`](SANDBOXES.md#only-the-granted-paths) to make them the whole list. Linux: an empty root made for the run holds the grants and nothing else. Windows: an AppContainer denies everything else outside the system directories. A [denied list](SANDBOXES.md#denied-paths) on Linux, Windows and macOS, which closes a path under a grant; on Linux and macOS also on the host's filesystem with nothing else taken away, where on Windows a denial brings the container with it |
| Network policy | outbound controls, proxy support, host filtering on some backends | process backends: none, the host's, or [one port where the caller's proxy listens](SANDBOXES.md#one-port-and-a-proxy) on Linux and macOS, so that the proxy decides which hosts are reached; and [a list of allowed hosts](SANDBOXES.md#allowed-hosts), for which `ih` is that proxy. **Windows has only none or the host's**, and only what a program sends through a proxy is carried: HTTPS and HTTP, not other protocols. MicroVM sandboxes have an egress gateway with allow and deny lists |
| UI policy | clipboard, display and GUI controls | Windows: [all of a job object's user-interface restrictions](SANDBOXES.md#ui-isolation-on-windows), as one switch. **Not selectable one by one, and nothing on Linux or macOS** |
| One-shot run | yes | yes |
| Stateful lifecycle (provision, start, exec, stop, deprovision) | yes, in the SDK | through the node daemon's API, not in-process |
| Access-denied diagnostics | yes, and an audit mode that records accesses to help write a policy | a refusal names the control and why; **no audit mode** |
| Streaming output, cancellation, deadline | streaming stdio sample | yes, all three |

## Where IronHypervisor is behind

In rough order of how much they matter for the same use:

1. **Other languages.** mxc ships .NET and Node SDKs. IronHypervisor has a Rust
   library, a JSON request any language can send to `ih sandbox exec`, and a
   Node package that sends it. That package starts the `ih` binary for each
   run, is not published to npm, and does not stream. There is no .NET
   package.
2. **Finer network policy for a process, on Windows and past HTTP.** Linux
   and macOS have a list of allowed hosts. Windows has none or the host's.
   The list is enforced by a proxy, so a program that does not use one, or a
   protocol that is not HTTP or carried over `CONNECT`, gets nothing rather
   than a filtered connection; and there is no deny list beside the allow
   list, and no record of refusals in an `exec` response.
3. **A denied path on Windows without the container.** A denial there runs
   the workload in an AppContainer, so it cannot mean "everything of mine
   except this".
4. **UI controls one by one, and off Windows.** Windows has one switch for
   all of them; mxc's policy names clipboard, display and GUI separately.
5. **An audit mode.**
6. **macOS limits.** No memory or process-count limit there, and no test on
   more than the one macOS version CI runs.

## Where IronHypervisor has something mxc's README does not claim

- **A hypervisor of its own** behind the microVM backend, on KVM, with
  [sandboxes created in under a millisecond from a warm pool](WARM_POOL.md),
  [standby](STANDBY.md), forks with memory and disk, and an egress gateway.
  mxc's VM backends are other projects' (and experimental on Windows).
- **No external sandboxing tool on Linux.** The namespaces and cgroups are set
  up by the library itself.

Neither of these is a measured win over mxc: mxc was not run.

## What has been verified, and where

| Claim | Evidence |
|---|---|
| Linux process controls | `crates/ih2-sandbox` tests, run in CI with the capability they need |
| Windows job-object limits | `crates/ih2-sandbox` tests on Windows |
| Windows path grants | `process::windows::tests` on the same host: a granted file is readable inside the container and an ungranted one is not, a read-only grant refuses a write, a read-write grant's file is on the host afterwards, and the path's access-control list names no container once the run ends. `ih sandbox run --ro/--rw` was also run by hand |
| Only the granted paths, Linux | `process::tests::a_workload_confined_to_its_grants_reaches_them_and_nothing_else`, run as root under WSL2: `/etc/passwd` and an ungranted file are absent, a read-only grant refuses a write, a read-write grant's file is on the host afterwards, and the run's root is gone. Not yet seen in CI |
| Only the granted paths, Windows | `process::windows::tests::a_workload_confined_to_its_grants_cannot_read_the_users_other_files` on a Windows 11 host. `ih sandbox run --confine-paths --net host` was also run by hand: `curl` to the Internet answers 200, a granted file is read, and a file beside it is refused |
| Denied paths, Linux | `process::tests::a_denied_path_is_closed_on_the_hosts_filesystem` and `a_denied_path_is_carved_out_of_a_grant`, run as root under WSL2: a denied directory cannot be listed or read into, a denied file reads empty and a write to it leaves the host's file alone, and what is beside them is open. `ih sandbox run --deny` was also run by hand. Not yet seen in CI |
| Denied paths, Windows | `process::windows::tests::a_denied_path_is_carved_out_of_a_grant` on a Windows 11 host: under a read-write grant, a file in the denied directory is read without the denial and not with it, a write into it is refused, the file beside it is read, and afterwards `icacls` prints the same list for the path as before and names no container. Also on CI's `windows-latest`, as an administrator, where the path's entries begin as its own and come back marked inherited; the test shows a grant alone leaves the same list, and compares it with the start apart from that mark. Which way the runner took the system-directory case, refused or closed, is not recorded. The first implementation, a deny entry for the container's SID, failed the same assertions: the file was read |
| Node client | `sdk/node` tests against the real binary: Windows 11 with Node 22 and WSL2 with Node 20, 8 of 8. CI runs them on Linux, Windows and macOS after building `ih`. Not yet seen in CI |
| Windows UI isolation | `process::windows::tests::a_ui_isolated_workload_cannot_change_the_desktop_it_runs_on` on a Windows 11 host: the same program sets a system parameter outside the restrictions and is refused inside them. By hand, `ih sandbox run --isolate-ui` running `clip` got "Access is denied". The test tries reading and emptying the clipboard only under CI, where losing its contents costs nothing; the other restrictions are set by the same call and not tried one by one |
| Network through a proxy, Linux | `process::tests::a_proxied_workload_reaches_its_one_port_and_no_other` in WSL2 and in CI's containment job: the workload talks to a listener on the port, does not reach a second listener on the host's loopback, and sees one interface; by itself, with processes isolated, and confined to granted paths. By hand with `ih sandbox run --net proxy:PORT`, `curl` and a proxy allowing one name: see [`ih sandbox run`](SANDBOXES.md#from-the-command-line-ih-sandbox-run) |
| Allowed hosts, Linux | `ih2_net::forward_proxy::tests` for the proxy's decisions against local listeners, on Linux and Windows. `sandbox_exec::allowed_hosts_are_a_proxy_that_refuses_the_rest` for the whole path in WSL2: a workload under `ih sandbox exec` finds the proxy from its environment, is told 403 for a name not listed, and cannot reach another port. An allowed name reaching a real host was checked by hand only, with `curl`; no test reaches the Internet |
| Network through a proxy, macOS | `seatbelt::tests::a_proxied_workload_reaches_its_one_port_and_no_other`, which can run only on CI's `macos-latest` |
| Windows no-network | `process::windows::tests`, on a Windows 11 host: a request that reaches a loopback listener with the host's network does not reach it from the container, and the listener sees no connection. `ih sandbox run` was also run by hand: `curl` to the Internet fails by default and succeeds with `--net host` |
| macOS | `process::unix_fallback::seatbelt::tests`, which can run only on CI's `macos-latest`; there is no Mac among the development hosts. They fail, not skip, where a profile cannot be applied. First run, on `macos-latest`: no network, a denied path, a missing program and the profile text passed; confinement held (an ungranted file hidden, a read-only grant not written, a read-write one written) but a denied path under a grant was read. The denial rule was changed to name reading a file's data, and on the second run (`macos-26-arm64`) all five passed, the denied path under a read-only grant closed. A denied path under a read-write grant, closed to reading and to writing, was added to the confinement test after that run |
