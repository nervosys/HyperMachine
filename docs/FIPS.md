# FIPS 140-3

Every TLS connection IronHypervisor makes or accepts runs rustls for the protocol
and IronCrypto for every algorithm under it, through the `ic-rustls` provider.
There is no `ring` and no AWS-LC in any build. CI fails if any crate feature
brings either back.

Both builds speak **TLS 1.3 only**, so a peer that offers only TLS 1.2 is
refused. Both offer **post-quantum hybrid key exchange first**:
SecP384r1MLKEM1024, X25519MLKEM768 and SecP256r1MLKEM768, ahead of the classical
P-384, X25519 and P-256. A peer with a hybrid gets one. A TLS 1.3 peer with only
classical groups still connects, with classical key exchange. The Python and
Node SDKs on OpenSSL before 3.5 are such peers.

TLS 1.2 is refused on the sandbox egress paths too, by choice:
- **Guests with TLS 1.2-only clients.** A guest program that speaks only TLS 1.2
  cannot handshake with the egress relay that substitutes secrets into a
  sandbox's HTTPS. BusyBox 1.37's `wget` and `ssl_client` are such programs; the
  wasm backend's guests use them.
- **Upstreams that speak only TLS 1.2.** The egress relay cannot reach them, and
  neither can `ih2-urltrace`'s fetch of an untrusted URL.

A guest that needs such a server must reach it without interception.

IronHypervisor has two builds:

- **The default build** offers all of the above, including ChaCha20-Poly1305.
- **The FIPS build** (`--features fips`) offers only FIPS 140-3 approved
  algorithms:
  - AES-GCM suites only;
  - the SecP384r1MLKEM1024, SecP256r1MLKEM768, P-384 and P-256 groups.

  ChaCha20-Poly1305, X25519 and X25519MLKEM768 are not offered, so they cannot
  be negotiated.

The choice is made in exactly one place, the `ih2-tls` crate. Every TLS endpoint
and HTTPS client listed below asks it.

## What the FIPS build is, and is not

**IronCrypto holds no CMVP certificate.** The FIPS build gives FIPS 140-3
*approved algorithms*, run by a module that:
- performs its pre-operational self-tests;
- latches into an error state when one fails;
- refuses non-approved algorithms in approved mode.

It is **not** a *validated module*. Where a contract or an authorization (FedRAMP
High on AWS GovCloud, for example) requires CMVP-validated cryptography, this
build does not meet it today. Until IronCrypto is validated, that requirement
is not met by IronHypervisor. Earlier releases used AWS-LC's validated module for
TLS; that was removed on 2026-12-20, when all TLS moved to IronCrypto.

## Building and running it

The FIPS build is pure Rust, like the default one. It needs no CMake, Go or C
compiler:

```sh
cargo build --release -p ih2-sandboxd --features ih2-sandboxd/fips
cargo build --release -p ih2-cluster --bin ih2-control-plane --features ih2-cluster/fips
cargo build --release -p ih-cli --features ih-cli/fips
```

Run the daemons with `--fips` (or `IH2_FIPS=1`). Before doing anything else, a
binary started that way checks that:
- it is the FIPS build;
- IronCrypto's pre-operational self-tests pass;
- IronCrypto then enters approved mode.

If any check fails, the binary refuses to start, so a default build cannot be
deployed by mistake where FIPS is required. A failed self-test leaves IronCrypto
refusing every service until the process restarts.

## What the FIPS build covers

| Path | Approved algorithms only |
|---|---|
| The API's TLS (`--api-tls-cert`) and the sandbox proxy's TLS (`--tls-cert`, `--tls-bundle-file`) | yes |
| Control-plane-to-node mutual TLS | yes |
| The egress HTTPS interception relay (secret substitution), and the certificates it issues | yes |
| Outbound HTTPS from the control plane (nodes, webhooks, the SSO provider, DNS-over-HTTPS) and the node daemon | yes |
| The `ih` CLI's API client and `ih sandbox vm login` | yes |
| Redis/Valkey TLS (`rediss://`) | yes, through the process default the binary installs |
| The GPU sandbox's client for a remote GCPU worker (`ih sandbox exec --backend gpu --gcpu-endpoint https://...`) | yes |
| `ih2-urltrace`'s fetch of an untrusted URL | yes, built with `--features ih2-tls/fips` |
| The node's workload-identity tokens (ES256) and cloud registry logins (HMAC-SHA256, RS256) | IronCrypto in both builds |

## What it does not cover yet

- **RustCrypto digests and MACs.** In both builds, some control-plane code uses
  RustCrypto's `sha2` and `hmac` rather than IronCrypto: API key digests, the
  access audit MAC, SSO sessions and webhooks. They are pure Rust, but they are
  not IronCrypto, and approved mode does not govern them.
- **Other clients.**
  - The local `t1` management tool and `ih-gui`.
  - ih2-core's optional remote telemetry, which is off by default.
- **Test fixtures,** which are never shipped.

## Performance

IronCrypto's P-256 and AES-GCM are slower than `ring`'s assembly. IronSocketLayer
measured TLS on IronCrypto at about 0.7× `ring`'s full-handshake rate and 0.5× its
bulk throughput, on IronCrypto 0.8 against rustls 0.23 with `ring`. IronHypervisor's
own TLS endpoints have not been re-measured since the move.
