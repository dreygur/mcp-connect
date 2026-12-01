# Compatibility survey (2026-12-01)

The generic bridge is `mcp-remote` (npm 0.17.2, now maintained at github.com/punkpeye/mcp-remote;
geelen/mcp-remote redirects). Providers that still document an npm bridge all use it:

- Linear (https://linear.app/docs/mcp): `npx -y mcp-remote https://mcp.linear.app/mcp`; also
  `/mcp/readonly`, `MCP_REMOTE_CONFIG_DIR` per workspace, and a WSL form with
  `"--transport sse-only"` as one argument.
- Notion (https://developers.notion.com/docs/get-started-with-mcp): `npx -y mcp-remote https://mcp.notion.com/mcp`.
- Vercel (https://vercel.com/docs/mcp/vercel-mcp): `npx mcp-remote https://mcp.vercel.com`;
  admits only CIMD or reviewed clients.
- Square (https://developer.squareup.com/docs/mcp): `npx mcp-remote https://mcp.squareup.com/mcp`.

Stripe, Cloudflare, Sentry, Asana, Hugging Face now document direct HTTP. Atlassian no longer
shows a full snippet. Cloudflare's retired `/sse` answers 410 Gone.

Sources: R = punkpeye/mcp-remote README, U = src/lib/utils.ts (commit edf15ef).

| mcp-remote option | Meaning | Default | mcp-connect today |
| --- | --- | --- | --- |
| `<url>` positional | remote URL | required | yes |
| `[port]` 2nd positional | OAuth callback port, strict | md5 of URL into 3335..49150, tries 8 up | `--oauth-redirect-port`, 8085 |
| `--header "Name: value"` repeatable, `${VAR}` from env | header on every request; any header disables OAuth | none | `--headers k:v,...`, no env expansion |
| `--header-file <path>` | headers from a file | none | no |
| `--transport http-first\|sse-first\|http-only\|sse-only` | transport order; fallback on 404/405 | http-first | no (plan: http-first only) |
| `--protocol legacy\|auto` | `auto` bridges 2026-07-28 stateless servers to older clients | legacy | no |
| `--allow-http` | allow non https except localhost | off | allows http |
| `--host`, `--bind-host`, `--callback-path` | callback URL host, bind address, path | localhost, 127.0.0.1, `/oauth/callback` | fixed `/callback` |
| `--auth-timeout <s>` | wait for callback | 30 | 300 fixed |
| `--auth-success-url` | redirect after sign in | none | no |
| `--resource <url>`, `--disable-resource-parameter` | RFC 8707 resource indicator; also isolates cache | none | no |
| `--authorize-param k=v` | extra authorize params (`audience`) | none | no |
| `--authorization-server <url>` | override discovered AS | discovered | config `authUrl`/`tokenUrl` only in serve |
| `--skip-issuer-metadata-validation` | skip RFC 8414 issuer check | off | no |
| `--static-oauth-client-metadata` | JSON or `@path` merged into DCR metadata | none | no |
| `--static-oauth-client-info` | JSON or `@path` with `client_id`/`client_secret`, skips DCR | none | `--oauth-client-id`/`--oauth-client-secret` |
| `--client-metadata-url <https>` | CIMD client id | none | no |
| `--use-id-token` | send OIDC id_token as bearer | off | no |
| `--client-credentials`, `--token-endpoint` | client credentials grant | off | no |
| `--device-code` | device authorization grant | off | no |
| `--enable-proxy` | honor `HTTP(S)_PROXY`, `NO_PROXY` | off | reqwest honors env by default |
| TLS | `NODE_EXTRA_CA_CERTS` | n/a | system roots |
| `--connect-timeout`, `--headers-timeout`, `--body-timeout` | network timeouts | 10, 300, 300 | `--timeout` |
| `--keep-alive`, `--ping-interval` | idle pings | off, 30 | no |
| `--ipv4` | force IPv4 | off | no |
| `--disable-cookies` | per origin cookie jar for stickiness | jar on | no jar |
| `--ignore-tool <glob>` | hide and block tools | none | no |
| `--debug` (log file), `--silent` | logging | off | `--debug` to stderr |
| `MCP_REMOTE_CONFIG_DIR` | token store dir, `~/.mcp-auth/mcp-remote-v1/` | `~/.mcp-auth` | cache dir |
| concurrent first sign in | one process signs in, others long poll `/wait-for-auth` | n/a | no (plan: fail fast) |
| parser | unknown flags ignored; non numeric 2nd positional ignored | n/a | clap rejects unknown flags |
| `mcp-remote-client` bin | sign in and list tools from a terminal | n/a | `auth`, `test` |
