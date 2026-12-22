# Single sign-on

The control plane can sign people in through any OpenID Connect provider:
Google, Microsoft Entra ID, Okta, Keycloak, Auth0, and others. A signed-in
member gets a session that the API accepts in place of an `X-API-Key`. The
session carries the member's scopes, role, principal and [team](TEAMS.md),
exactly as a key would.

## Configuring it

Register the control plane with your provider as a web application. Use
`https://<control-plane>/auth/callback` as its redirect URI, and the
`openid email profile` scopes. Then:

```sh
ih2-control-plane ... \
  --sso-issuer https://accounts.example.com \
  --sso-client-id ironhypervisor \
  --sso-client-secret-file /run/secrets/sso-client-secret \
  --sso-redirect-url https://cp.example.com/auth/callback \
  --sso-members-file /etc/ironhypervisor/members.json \
  --sso-session-key-file /run/secrets/sso-session-key
```

| Option | |
|---|---|
| `--sso-issuer` | The provider's issuer URL. It must match the `issuer` in the provider's discovery document exactly, and must be HTTPS (loopback is exempt). The control plane fetches discovery and keys at startup, and refuses to start if they are wrong. |
| `--sso-client-id` | The client ID the provider issued. |
| `--sso-client-secret-file` | The client secret, sent with HTTP Basic (`client_secret_basic`). Omit it for a public client, which PKCE alone protects. |
| `--sso-redirect-url` | This control plane's callback, as registered. It must be HTTPS, because session cookies are `Secure`. Its origin is also what cookie-authenticated changes must come from. |
| `--sso-members-file` | Who may sign in (below). Reloaded on `SIGHUP`. |
| `--sso-session-key-file` | At least 32 random bytes that sign sessions, for example `head -c 32 /dev/urandom`. Replacing it ends every session. Control planes behind one name must share it. |
| `--sso-provider-ca` | Extra PEM roots for the provider's TLS, for a private provider. |
| `--sso-session-hours` | How long a session lasts: 1–168, default 12. |

## Members

Only listed, verified emails may sign in. Each entry is shaped like an [API key
policy](API_KEY_ROTATION.md), keyed by email instead of a key digest:

```json
[
  {"email": "alice@example.com", "scopes": ["sandboxes", "inventory", "volumes"],
   "principal_id": "alice", "team_id": "red"},
  {"email": "ops@example.com", "scopes": ["admin"], "principal_id": "ops"}
]
```

- Emails are matched ignoring case. The provider must assert
  `email_verified: true`, because an unverified address is a claim anyone can make.
- Once any member names a `team_id`, every member who is not an administrator
  must name one too, as with keys.
- A member removed from the file loses access on their next request, even with
  a session that has not yet expired.

## Signing in

- **Browser:** visit `/auth/login?returnTo=/ui`. The browser goes to the provider
  and back to `/auth/callback`, which sets the session cookie and returns to the
  page asked for. `GET /auth/session` says who you are; `POST /auth/logout` clears
  the cookie.
- **The CLI:** `ih sandbox vm login` prints a sign-in URL and opens it (pass
  `--no-browser` to only print it). After you sign in, the browser lands on a
  listener the CLI opened on `127.0.0.1`. The CLI trades the one-time code it
  receives, together with a PKCE verifier that never leaves the process, for a
  session token at `/auth/cli-token`. A code seen in transit is useless without
  the verifier, and it expires in a minute. The token is kept per control plane
  in `sessions.json` beside the CLI's other state (mode 0600 on Unix) and sent
  as a bearer token whenever `IH2_API_KEY` is not set. `ih sandbox vm logout`
  forgets it.
- **Scripts:** send a session token as `Authorization: Bearer hms1.…`.

Evidence: [the shipped binaries against an owned provider over TLS](benchmarks/2026-10-07/sso-binaries/README.md):
browser and CLI sign-in, the origin check, a non-member, and revocation on reload.

## Private guest URLs

With `--sso-guest-urls`, which needs proxy TLS and at least one
`--guest-domain`, a browser at a sandbox's `{port}-{sandbox}.{domain}` URL (or a
bound custom domain) must be a signed-in member who may view that sandbox. The guest app is then told who they are in
`X-IronHypervisor-User: <verified email>`, as an exe.dev app receives
`X-ExeDev-Email`.

**Guest domains.** A sandbox is named by the first label of its URL alone, so
which domains count as guest URLs is yours to say: `--guest-domain example.com`
(repeat it for each). Only `{port}-{sandbox}.example.com` -- exactly one label,
then the domain, compared whole-label and case-insensitively -- or a custom
domain bound to a sandbox is a guest URL. Anything else gets `400` at
`/auth/guest` and no handoff, and the proxy refuses a handoff or a pass for it
even if it is validly sealed. Without this, a signed-in member who followed
`https://cp/auth/guest?url=https://8080-S.evil.example/x` would be sent a handoff
for `evil.example`, whose owner could redeem it at the proxy with
`Host: 8080-S.evil.example` and view the sandbox as that member.
`--sso-guest-urls` without `--guest-domain` (and the reverse) is a startup error.
A domain must be a DNS name with at least two labels; a leading dot is ignored.

The API session cookie never goes to a guest host: a guest URL is served by a
program in the guest, and it could keep anything its browser sent. Instead:

1. A browser at a guest URL with no credential is sent to the control plane's
   `/auth/guest?url=…`. If it has no session there, it signs in first.
2. If the member may view the sandbox, they get a one-minute handoff token
   sealed to that one host, and are sent back to `https://{host}/__ih/auth`.
3. The proxy checks the host is a guest URL (above) and the handoff names it, sets `__Host-ih_guest`
   (`Secure`, `HttpOnly`, host-only), and returns the browser to the page it
   asked for.
4. On every request the proxy checks the host again, checks the pass, looks the member up again, and
   checks they may still view the sandbox. It then removes the pass from the
   request (the guest's own cookies are kept), replaces any client-sent
   `X-IronHypervisor-User`, and forwards.

**Who may view a sandbox:**

- an administrator;
- a member of its [team](TEAMS.md), or in a deployment without teams, its creator;
- an email its owner granted through [web sharing](PRIVATE_GUEST_URLS.md).

With a `--web-access-file` too, a browser may use either Basic credentials or
SSO. Without one, a request with no valid pass is refused, never forwarded.
Envd's own port keeps its per-sandbox token and is not affected.

## What it protects against

- **Login state.** The `state`, nonce and PKCE verifier travel in a short-lived
  cookie the control plane signs, so nothing is stored server-side. A callback
  whose `state` or cookie does not match is refused.
- **ID tokens.** They are verified with RS256 or ES256 against the provider's
  published keys, which are refetched when a token names a key not seen before.
  The check covers exact issuer, audience (and `azp`), expiry, issue time and
  nonce. `none`, `HS256` and every other algorithm are refused. See
  [`crates/ih2-cluster/src/sso.rs`](../crates/ih2-cluster/src/sso.rs).
- **The session cookie.** It is `__Host-ih_session`: `Secure`, `HttpOnly`,
  `SameSite=Lax`, host-only, so sandbox hosts never receive it.
- **Cross-site changes.** A request authenticated by the cookie that changes
  anything must carry an `Origin` matching the redirect URL's. Sandboxes serve
  guest pages on the same site, and `SameSite=Lax` alone would still send the
  cookie with their POSTs. Bearer tokens are not affected.
- **No anonymous access.** With SSO on, a request with neither a session nor a
  key gets 401, even when no API keys are configured.
- **Nodes never see a session token.** When the control plane repeats a request
  to a node it drops `Authorization` unless the request is for the volume
  content API (whose bearer is the volume's own token), and never repeats a
  `Bearer hms1.` value at all, so a compromised node cannot replay a member's
  session here.

## Not yet

- **Revoking one session before it expires.** Remove the member instead, or
  rotate the session key.
- **SAML.**
