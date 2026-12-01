# Plan: a lossless `proxy` from local MCP clients to remote MCP servers

Repo: mcp-connect. Scope: the `proxy` path (`mcp-connect <url>`, `proxy`, `test`, `auth`).
`serve` keeps its current code except for OAuth tokens (phase 2). rmcp is pinned to
`=3.11.0`; `proxy` uses it only for OAuth (`serve` still uses its model types). rmcp source
is cited as `rmcp/...`, from `~/.cargo/registry/src/*/rmcp-3.11.0/src`. Transport rules
follow the MCP spec, Transports
(https://modelcontextprotocol.io/specification/2025-06-18/basic/transports), including its
backwards compatibility section for legacy HTTP+SSE. All paths are from the repo root.

## Purpose

One bridge from local MCP clients to any remote server, a drop in for `mcp-remote`, in Rust:

```text
npx @dreygur/mcp https://remote.example/mcp
```

Providers that still document an npm bridge (Linear, Notion, Vercel, Square) all point to
`mcp-remote` (`docs/plans/mcp-remote-compat.md`). A config that works with `mcp-remote` must keep
working when the package name is swapped. The success test below defines which remotes this
plan covers.

### What breaks today

- Replies only. `pick_sse_response` (`crates/mcp-client/src/transport/http.rs:19`) keeps the
  reply to each POST and drops the rest; no GET stream is opened. Progress, logs,
  `notifications/tools/list_changed`, sampling, elicitation and roots never reach the IDE
  (cases 6, 7).
- One message at a time. `crates/mcp-proxy/src/stdio_proxy.rs:111` awaits each message before
  reading the next, so a slow call blocks the rest and cancellation cannot arrive (case 8).
- No legacy SSE client (case 5).
- OAuth tokens never refresh in a running session (case 9).
- `send_notification` (`crates/mcp-connect/src/commands/proxy.rs:15`) prints raw JSON to
  stdout, the MCP stream, which can corrupt it.
- The URL form `mcp-connect <url>` accepts only `--headers` and `--auth-token`
  (`crates/mcp-connect/src/main.rs:37-43, 396-413`); cases 3 and 4 need more.

## Goals

The `proxy` path relays every message between the IDE and the remote without changing it,
concurrently, in both directions, with the auth the remote asks for.

Success test: each case works from Claude Code through `npx @dreygur/mcp <url>`, tool call
included, with no other package. On the first OAuth run the proxy opens the browser itself,
as `mcp-remote` does (runtime behavior 1):

1. Streamable HTTP, no auth.
2. Streamable HTTP, OAuth with dynamic client registration.
3. Streamable HTTP, OAuth with a configured client id and secret.
4. Streamable HTTP, static bearer token or API key header.
5. Legacy HTTP+SSE only (for example `api.agentry.com`, which answered only on the legacy
   transport when probed on 2026-12-01), without and with OAuth.
6. A tool that sends progress and asks the user a question (elicitation) during the call.
7. A remote that sends `notifications/tools/list_changed`, a sampling request and a roots
   request.
8. A slow call cancelled from the IDE while a second call completes.
9. An OAuth session that outlives its access token, on streamable HTTP and on legacy SSE
   (refresh, no browser). The legacy case assumes the remote keeps the stream open past
   token expiry.
10. Fidelity: a request with an unknown method and a result with unknown fields arrive
    unchanged in both directions.
11. 403, 429 and 5xx on initialize do not fall back to SSE.
12. Drop in: Linear's documented `mcp-remote` config, and one with
    `--header "Authorization:Bearer ${TOKEN}"` and a callback port argument, work with only
    the package name changed to `@dreygur/mcp`.

All cases use the legacy era (protocol 2025-11-25 and earlier), which is what servers run
today.

## Decisions (owner)

- Messages are relayed as raw JSON; rmcp is not in the message path. (Chosen over rmcp's
  typed services, which drop fields rmcp does not model; see Alternatives.)
- Legacy HTTP+SSE is supported for remotes that speak only the 2024-11-05 transport.
- `load-balance` is dropped. MCP sessions hold state on the remote, so spreading one IDE
  session across remotes breaks cursors and subscriptions.
- `--fallbacks stdio,tcp` is dropped here; the Stdio/TCP client transports go with `serve`'s
  move in the follow up plan, since its client still carries them. Their endpoints
  were placeholders (`mcp-server` command, port 8080) with no real use.
- OAuth uses rmcp's `AuthorizationManager` from the start.
- The token file wraps rmcp `StoredCredentials` with the client secret; old token files are
  converted so saved credentials keep working.
- Sign in as `mcp-remote` does: on a 401 with no usable credentials the proxy opens the
  browser and waits before answering. `mcp-connect auth <url>` stays as an optional pre step.
- Phases 1 and 2 ship in one release, so OAuth never disappears from a published version.
- A test CI job is added in phase 1.
- Drop in for `mcp-remote` arguments people use: `<url> [port]`, `--header` with `${VAR}`,
  `--header-file`, `--transport`, `--resource`, `--authorize-param`,
  `--static-oauth-client-info`, `--auth-timeout`, unknown flags ignored. Device code, client
  credentials, client metadata URL, `--ignore-tool`, cookies and keep alive wait until asked.
- `--authorize-param` rewrites the authorize URL before the browser opens. `--resource` is
  accepted and warns that rmcp's resource (discovered, else the server URL) is used; the owner
  raises an rmcp issue asking for an override.
- This plan covers `proxy` only. A follow up plan covers `serve` on the new transport, the
  modern era passthrough (2026-07-28, `docs/plans/mcp-2026-07-28-notes.md`) and `--protocol auto`.

## Out of scope

- `serve` beyond its OAuth tokens; the 2026-07-28 era; `--protocol auto` (follow up plan).
- Resuming a dropped legacy SSE stream.
- More than one IDE per process.

## Design

### Shape

```text
IDE --stdin--> Relay --RemoteTransport::send--> remote
IDE <--stdout- Relay <--RemoteEvent channel---- remote
```

- Relay (`crates/mcp-proxy/src/relay.rs`): reads stdin line by line and handles each message
  on its own task. It forwards the original text; it parses a copy only to read `jsonrpc`,
  `id`, `method` and the few fields it acts on (below). All stdout writes go through one
  writer task, so lines never interleave. JSON-RPC batches (arrays) are forwarded untouched.
- `Opener` and `RemoteTransport` (`crates/mcp-client/src/remote.rs`): the Relay asks an
  `Opener` to open the remote with the IDE's initialize; it gets back a transport, a channel
  of `RemoteEvent`s and the initialize reply. The real `Opener` builds `StreamableHttp` or
  `LegacySse`; tests pass `MockOpener`.
- Ids are never rewritten: the IDE's ids go to the remote and back; the remote's request ids
  go to the IDE and back.

What the Relay acts on (everything else passes untouched):

- `ping` from either side: answered locally, not forwarded. A slow but connected remote
  therefore still looks healthy to the IDE's ping.
- `initialize`: opens the remote through the `Opener`. Every other IDE message waits until
  the initialize reply is back; then `notifications/initialized` goes first, then the rest
  in order. If `open` fails, the initialize gets -32002 (`Unauthorized`) or -32004 (any other
  error), every queued IDE request gets -32003, and `run` returns `RemoteLost`. `--timeout`
  does not apply to the initialize, which may wait on a browser sign in. The reply's `protocolVersion` is given to the transport for its header; its
  `logging` capability decides where our logs go. The reply is forwarded unchanged.
- Requests from the remote that arrive before the IDE's `notifications/initialized` are held
  and sent after it. No cap: a remote sending many requests before initialization breaks the
  spec, and held requests go away with the process.
- `logging/setLevel` from the IDE: forwarded, and the level is kept for our own logs.
- Pending ids: the Relay tracks IDE requests in flight. A reply for an id that already got a
  timeout error, or that the IDE cancelled, is dropped, so the IDE never sees two responses.
- Timeouts: with `--timeout` set, a request without a reply in that time is cancelled on the
  remote (`notifications/cancelled`) and the IDE gets error -32001. A
  `notifications/progress` whose token matches the request's `_meta.progressToken` restarts
  the timer. No default timeout. Requests to the IDE never time out, since a human may be
  answering.
- Session expired: `send` returns `SendError::SessionExpired` after a 404 with a session id;
  the transport has already dropped the old session id. The Relay restarts once for all
  failures that arrive together (a mutex; later failures wait and then resend): it sends the
  IDE's original initialize text through the same transport, drops the reply carrying that
  id (the IDE already got one), sends `notifications/initialized`, then resends each failed
  message. It logs the restart (to the IDE if the remote declared `logging`, else stderr). A
  failed restart means remote lost. Ported from `replay_handshake`
  (`crates/mcp-client/src/client.rs:26-30, 214-245`).
- Framing: raw CR and LF are removed from incoming text before it is written as one line. In
  valid JSON they can only be whitespace outside strings, so nothing is lost. Text is never
  reserialized.
- Shutdown: stdin EOF, SIGTERM or SIGINT stops reading, gives pending IDE requests error
  -32003, closes the transport (DELETE of the session on streamable HTTP) and returns.
- Malformed JSON from the IDE gets -32700 with a null id and is not forwarded (as today,
  `crates/mcp-proxy/src/stdio_proxy.rs:100-109`).

Errors the Relay builds:

| Code | When | Message |
| --- | --- | --- |
| -32700 | unparseable line from the IDE | `parse error` |
| -32001 | `--timeout` passed | `request timed out after {n}s` |
| -32002 | `SendError::Unauthorized(reason)`: sign in failed or timed out | `sign in did not finish: {reason}; finish it in the browser or run mcp-connect auth {url}, then reconnect` |
| -32003 | remote lost or shutdown | `remote connection lost: {reason}` |
| -32004 | `SendError::NeverSent` after retries, `Status`, `Other` | `remote rejected the message: {detail}` |

-32001 to -32004 sit outside -32020..-32099, which the 2026-07-28 spec reserves.

### Streamable HTTP (ours)

- Each outgoing message is its own POST, concurrently, with `Accept: application/json,
  text/event-stream`. A JSON body is one incoming message; an SSE body yields every `data`
  payload as an incoming message, in order, not only the reply. 202 yields nothing. A POST
  for a request whose SSE body ends without the reply returns `Other("stream ended before
  reply")`, so the IDE gets -32004 instead of waiting forever.
- `Mcp-Session-Id` from the initialize response goes on every later request;
  `MCP-Protocol-Version` from the initialize reply goes on every request after it.
- After the IDE's `notifications/initialized`, a GET opens the server stream (405 means the
  server has none). When it ends, it is reopened with `Last-Event-ID`.
- 404 with a session id: the session id is cleared and `send` returns `SessionExpired`.
- A message that never left (connect error) is resent up to 3 times, as commit c961a5a does
  today (`crates/mcp-client/src/error.rs:43-49`); anything that may have reached the remote
  is never resent.
- On close, the session is ended with DELETE (as `end_session`,
  `crates/mcp-client/src/transport/http.rs:216-230`).
- SSE parsing uses the `sse-stream` crate, added as a direct dependency.

### Legacy HTTP+SSE (ours)

- GET with `Accept: text/event-stream`. The first `endpoint` event gives the POST URL,
  resolved against the SSE URL. Every later `message` event is one incoming message.
- Outgoing messages are POSTed to that URL; 2xx is success (202 normal); anything else fails
  that message only (-32004 to the IDE if it was a request).
- The `endpoint` URL must have the same scheme, host and port as the SSE URL, or the connect
  fails with an error that says so, so credentials never go to another origin. No `endpoint`
  event within `--timeout` (30s when unset) fails the connect.
- When the stream ends, the session is gone (out of scope to resume): the remote is lost.

### Choosing the transport

`--transport` (from `mcp-remote`) sets the order; `http` (the old `test --transport` value)
means `http-first`; `stdio` and `tcp` are rejected with a message.

- `http-first` (default): send the initialize over `StreamableHttp`. A 4xx other than 401
  and 403 (typically 404 or 405), or a body that is neither JSON nor SSE, opens `LegacySse`
  and sends the same initialize there, per the spec's backwards compatibility rule.
- `sse-first`: open `LegacySse`; a GET answered with 404, 405 or a body that is not an event
  stream tries `StreamableHttp`.
- `http-only`, `sse-only`: no fallback.

401 follows the auth rule below. 403, 429, 5xx and connect errors fail with no fallback
(case 11). The choice is kept for the life of the process.

### Both transports

- Static headers go on every GET and POST: `--headers`, `--user-agent` (default
  `mcp-connect/<version>`), and either `--auth-token` (as bearer) or `--api-key` (as
  `X-API-Key`). As today (`crates/mcp-connect/src/transport.rs:66-70`), a token wins over an
  API key. `--auth-token` skips OAuth entirely; so does an `Authorization` header passed in
  `--headers`.
- `mcp-remote` header forms: `--header "Name: value"` (repeatable, space after the colon
  optional) and `--header-file <path>` (one `Name: value` per line, `#` comments, unreadable
  file is an error). `${VAR}` in a value is replaced from the environment; an unset variable
  stays literal with a warning. As in `mcp-remote`, any `--header` turns OAuth off.
- The HTTP client follows redirects only within the same origin, so headers never go to
  another host. It sets only a connect timeout (10s), never a total timeout, so long streams
  live.

### OAuth

rmcp pieces used (`rmcp/transport/auth.rs`): `OAuthState` (discovery, dynamic registration,
PKCE, callback), `AuthorizationManager` (`set_credential_store`, `initialize_from_store`,
`get_access_token` refreshes when expired, `refresh_token`, `set_metadata` for preset
endpoints, `configure_client`), the `CredentialStore` trait (`load`, `save`, `clear`,
`acquire_refresh_guard`) and `StoredCredentials`.

Ours:

- One 401 rule, both transports, any time: if stored credentials exist, refresh once and
  retry. If that fails or none exist, run the browser sign in and retry. If sign in fails or
  passes `--auth-timeout` (default 300s), `send` returns `Unauthorized(reason)`, the IDE gets
  -32002 and the Relay returns `RemoteLost`. Stored credentials, when present, are attached
  from the first request. There is no startup probe.
- Browser sign in, as `mcp-remote`: discovery (or `set_metadata` from flags), registration
  (or the stored or configured client), the authorize URL opened with the system browser,
  callback on the redirect port. Inside one process it is single flight: concurrent 401s
  await the same sign in. Across processes for one endpoint, the first takes
  `<md5>.v2.signin.lock`; the others wait on it, then load the saved token. The sign in runs
  on its own task; if the IDE gives up first, `main` waits for it (bounded by
  `--auth-timeout`) before exiting, so the token is saved and the next connect works.
- Each GET and POST asks `get_access_token` for a current token, refreshed when expired.
- `FileCredentialStore`: a versioned file per endpoint, holding `StoredCredentials` plus the
  client secret and redirect URI, written atomically with owner only access, with a lock
  around refresh. rmcp registers dynamic clients as public (`rmcp/transport/auth.rs:1988`),
  so a secret comes only from config or flags; storing it lets later runs refresh without
  them.
- Old token files are converted once; the old file stays so older binaries keep working.
- Redirect port precedence: the `[port]` positional, then `--oauth-redirect-port`, then the
  stored redirect URI, then 8085. A port that differs from the stored one means signing in
  again. Callback path: `--callback-path`, default `/callback` (today's); clients registered
  for `mcp-remote` need `--callback-path /oauth/callback`.
- With stored credentials, the stored client id, secret and redirect URI win; options only
  fill gaps.
- `mcp-connect auth <url>` runs the same sign in from a terminal, for IDEs that time out
  first. `--clear` removes the new and the old file.
- `--authorize-param k=v` (repeatable) is added to the authorize URL; protocol parameters
  (`client_id`, `redirect_uri`, `state`, `code_challenge`, `code_challenge_method`,
  `response_type`, `scope`, `resource`) are refused. `--resource <url>` warns
  (`rmcp/transport/auth.rs:2094, 2132`). `--static-oauth-client-info` (JSON or `@path` with
  `client_id`, `client_secret`; `${VAR}` expanded) sets the client; `--oauth-client-id` and
  `--oauth-client-secret` win over it when both are given.
- `serve` keeps its stdio loop and remote client, but from phase 2 reads and writes the same
  store and refreshes through `AuthorizationManager`. Its config maps: `clientId`,
  `clientSecret` to `configure_client`; `authUrl`, `tokenUrl` to `set_metadata`; `scopes` to
  the sign in scopes; the `redirectUrl` port to the callback port; `usePkce: false` warns,
  because rmcp always uses PKCE. This is the one visible change to `serve`.

### Runtime behavior (owner)

1. Sign in as `mcp-remote`: without usable credentials the proxy opens the browser and waits
   (OAuth above). An IDE that times out first can reconnect after the browser step finishes;
   `mcp-connect auth <url>` avoids the wait.
2. Remote lost (legacy stream ended, sign in failed or timed out, restart after 404
   failed): pending IDE requests get -32003, then `relay::run` returns `RemoteLost` and the
   process exits 1. Claude Code may not restart it on its own; the message says to
   reconnect.
3. Logs: an IDE log layer sends events to the Relay's writer as `notifications/message`
   (logger `mcp-connect`, level from `logging/setLevel`, else `--log-level`) once the
   handshake is done and the remote declared `logging`; earlier events are not sent to the
   IDE. stderr always gets warn and above; `--debug` sends every level to stderr. Only the
   Relay's writer touches stdout.
4. Command line: every current flag works on both `<url>` and `proxy` (one shared argument
   set). `--fallbacks`, `--retry-attempts`, `--retry-delay` are accepted but hidden, warn on
   stderr and do nothing. `load-balance` stays as a hidden command that exits 2 with an
   error naming `proxy`. `notification-demo` is removed. As in `mcp-remote`: `<url> [port]`
   positionals (a non numeric second positional is ignored with a warning); unknown flags
   warn on stderr and are ignored; an argument like `"--transport sse-only"` is split at the
   first space; `-y` is ignored.
5. Early remote requests are held until the IDE's `notifications/initialized`.
6. Ping is answered locally.
7. Timeouts as in the Relay above.

## Alternatives

- rmcp services (`Service<RoleServer>` and `Service<RoleClient>`) on both sides. Rejected:
  unknown methods pass through their catch all variants (`rmcp/model.rs:1098-1201`), but
  unknown fields in known messages are dropped; `Tool` (`rmcp/model/tool.rs:17`) and
  `CallToolResult` (`rmcp/model.rs:4167`) keep no extras (case 10).
- rmcp transports without its services. Rejected: they carry typed `JsonRpcMessage` values,
  so the same field loss applies.
- Hybrid, our raw loop on rmcp's streamable transport. Rejected for the same reason.
- rmcp `ServerHandler`/`ClientHandler`. Rejected: typed, and one method per request kind.
- Keep the in house OAuth. Rejected: no refresh in long sessions; rmcp's manager brings
  refresh, PKCE, registration and a pluggable store.
- Drop legacy SSE remotes. Rejected: about 9 live remotes answered only on it in the
  2026-12-01 registry probe, each a user sent back to a provider package.
- Fallback trigger by GET probe or a per server flag. Rejected: the spec's rule (POST
  initialize, then SSE on 4xx) needs no extra request or config.
- Keep the old token format behind an adapter. Rejected: rmcp's store wants
  `StoredCredentials`; one conversion is simpler. OS keychain: later, if asked.
- Fail fast (no browser from the proxy). Rejected by owner: `mcp-remote` configs from Linear,
  Notion, Vercel and Square expect the proxy to open the sign in page.
- Open the browser and answer initialize at once with "reconnect after signing in".
  Rejected by owner: always costs a reconnect; waiting matches `mcp-remote`.
- A startup probe for 401. Rejected: legacy remotes answer a POST with 404 or 405, and some
  streamable remotes check the session before auth; one 401 rule at any time covers both.
- Move `serve` onto the new transport in this plan. Deferred: `serve` builds its own
  initialize, ids and timeouts, which needs its own design; doing `proxy` first keeps this
  plan buildable.

## Risks and Mitigations

| Risk | Mitigation |
| --- | --- |
| Our streamable client misses a spec detail rmcp handles | Transport tests (test 8); manual checks |
| Credentials leak through a redirect or SSE `endpoint` | Same origin redirects only; same origin `endpoint` check |
| Client secret in a plaintext file, and in the process list when passed as a flag | Owner only file access; docs prefer config over the flag |
| Windows file access and locks differ | `std::fs::File::lock` (Rust 1.89+); CI runs tests on Windows |
| Callback port collision across endpoints | The second sign in fails with a message naming `--oauth-redirect-port` |
| The IDE times out during a first sign in | Sign in finishes and saves; message says to reconnect; `mcp-connect auth` avoids the wait |
| Refresh race loses a rotated refresh token | Lock around refresh; test 13 checks rmcp reloads after the lock |
| Restart after 404 resets remote state | Logged (IDE if logging declared, else stderr) |
| rmcp OAuth API changes | Pinned `=3.11.0` |
| Old binaries read the token file | New file name; old file left in place |
| A release ships without OAuth | Phases 1 and 2 ship together |
| Servers move to the 2026-07-28 era | Follow up plan; legacy clients fail against modern only servers anyway, as with `mcp-remote` defaults |
| `--resource` cannot be honored through rmcp | Warn; owner raises an rmcp issue |

## Implementation Plan

"Check" means `cargo test --workspace` and
`cargo clippy --workspace --all-targets -- -D warnings`, run from the repo root. Manual
checks are listed at the end and named M1 to M8.

### 1. Relay, streamable HTTP, arguments, cleanup

Create:
- `crates/mcp-client/src/remote.rs`:
  ```rust
  pub enum RemoteEvent { Message(String), Lost(String) }
  pub enum SendError { NeverSent(String), Unauthorized(String), Status(u16, String), SessionExpired, Other(String) }
  #[async_trait]
  pub trait RemoteTransport: Send + Sync {
      async fn send(&self, text: &str) -> Result<(), SendError>;
      fn set_protocol_version(&self, version: &str);
      async fn close(&self);
  }
  pub struct Opened { pub transport: Arc<dyn RemoteTransport>, pub events: mpsc::Receiver<RemoteEvent>, pub reply: String }
  #[async_trait]
  pub trait Opener: Send + Sync {
      async fn open(&self, initialize: &str) -> Result<Opened, SendError>;
  }
  ```
- `crates/mcp-client/src/remote_options.rs`: `RemoteOptions { url, headers: Vec<(String, String)>, user_agent, transport: TransportOrder, timeout: Option<Duration>, oauth: Option<OAuthOptions> }`
  (`OAuthOptions` filled in phase 2).
- `crates/mcp-client/src/streamable.rs`: `StreamableHttp`, and
  `HttpOpener::new(options: RemoteOptions, oauth: Option<Arc<OAuthSession>>) -> Self`
  (streamable only in this phase; `oauth` is always `None` until phase 2).
- `crates/mcp-client/src/test_support/mod.rs`, `mock_opener.rs`, `http_mock.rs` behind
  feature `test-support`:
  - `MockOpener::new() -> (MockOpener, MockRemote)`. `MockRemote` is the test's handle:
    `push(text)` sends a `RemoteEvent::Message` to the Relay, `lose(reason)` sends `Lost`,
    `sent() -> Vec<String>` lists what the Relay sent, `fail_next(SendError)` makes the next
    `send` fail, `reply_to_initialize(text)` sets the initialize reply, and
    `delay_reply(id, Duration)` holds a reply.
  - `HttpMock`, an HTTP server on a free port, started from the parsing in
    `crates/mcp-connect/src/mock_remote.rs` and extended for test 8: an SSE POST reply with a
    configurable list of messages; a GET event stream with event ids that can be dropped
    and checks `Last-Event-ID` on reopen; a 307 redirect to another host; a 404 for a chosen
    session; a mode that closes the connection after reading a request; records of every
    request with headers; `options() -> RemoteOptions`.
  - The original `crates/mcp-connect/src/mock_remote.rs` stays for `serve`'s and
    `session_tests.rs`'s tests, which still test `McpRemoteClient`.
- `crates/mcp-proxy/src/relay.rs`:
  ```rust
  pub struct RelayOptions { pub url: String, pub timeout: Option<Duration>, pub log: LogSink }
  pub enum ExitReason { Eof, Signal, RemoteLost(String) }
  pub enum RelayError { Io(std::io::Error) }
  pub async fn run<R: AsyncRead + Unpin, W: AsyncWrite + Unpin + Send + 'static>(
      stdin: R, stdout: W, opener: Arc<dyn Opener>, opts: RelayOptions,
  ) -> Result<ExitReason, RelayError>
  ```
  Exit codes in `main`: `Eof`, `Signal` 0; `RemoteLost` 1; `RelayError` 2.
- `crates/mcp-proxy/src/pending.rs`: pending ids, timeouts, late reply drops.
- `crates/mcp-proxy/src/relay_error.rs`: the error table.
- `crates/mcp-proxy/src/log_layer.rs`: `pub fn ide_log_layer() -> (IdeLayer, LogSink)`.
  `IdeLayer` is a `tracing_subscriber::Layer` that sends each event's message and fields,
  with no timestamp and no colors (CLAUDE.md), into an unbounded channel when `enabled` is set
  and the level passes. `LogSink { rx, enabled: Arc<AtomicBool>,
  level: Arc<AtomicU8> }` goes to the Relay, which sets `enabled` after the handshake if the
  remote declared `logging`, updates `level` on `logging/setLevel`, and drains `rx` into its
  writer. Events from target `mcp_proxy::relay::writer` are skipped, so the writer never logs
  into itself.
- `crates/mcp-connect/src/args.rs`:
  - `RemoteArgs`: `headers` (`--headers`, comma list), `header` (`--header`, repeatable),
    `header_file`, `auth_token`, `api_key`, `user_agent`, `timeout: Option<u64>`, `transport`
    (`http-first` default; `http` alias; `stdio`, `tcp` rejected), and hidden `fallbacks`,
    `retry_attempts`, `retry_delay`.
  - `Cli { url: Option<String>, port: Option<String>, #[command(flatten)] remote: RemoteArgs, debug, log_level, command: Option<Commands> }`.
  - `Commands::Proxy { #[arg(long)] endpoint: Option<String>, url: Option<String>, port: Option<String>, #[command(flatten)] remote: RemoteArgs }`; one of `endpoint` and `url` is required.
  - `Commands::Test { #[arg(long)] endpoint: Option<String>, url: Option<String>, #[command(flatten)] remote: RemoteArgs }`.
  - `Commands::LoadBalance` hidden, accepts any trailing arguments.
  - `fn normalize_argv(argv) -> Vec<String>`, applied only when `argv[1]` starts with
    `http://` or `https://`, or is `proxy`: drop `-y`; split an argument holding a space after
    a leading `--flag`; drop an unknown `--flag` (unknown means not a long flag of
    `RemoteArgs` or a global flag, read from `Cli::command()`), and with it a following value
    that does not start with `-`, unless that value is the URL or a number in the port
    position. Each drop warns on stderr.
- `crates/mcp-connect/src/headers.rs`: both header forms and header files into
  `Vec<(String, String)>`, replacing `parse_headers`; `${VAR}` through
  `mcp_config::expand_env_vars`.
- `.github/workflows/test.yml`: check on ubuntu, macos and windows.

Change:
- `crates/mcp-config/src/lib.rs`: add
  `pub fn expand_env_vars_with(input: &str, lookup: impl Fn(&str) -> Option<String>) -> String`
  (the current `substitute_string` rule: unset stays literal and warns) and
  `pub fn expand_env_vars(input: &str) -> String` (process environment). `substitute_string`
  becomes a call to `expand_env_vars_with` with a lookup into `self.env_vars`, so the two
  existing tests (`test_env_substitution_uppercase`, `_lowercase`) pass unchanged.
- `crates/mcp-connect/src/main.rs`: use `args.rs`; URL form, `proxy` and `test` build
  `RemoteOptions`; logging installs a stderr layer (warn and above; every level with
  `--debug`) plus `IdeLayer`; map `ExitReason` to the exit code; remove `mod transport`.
- `crates/mcp-connect/src/commands/proxy.rs`: `run_proxy` calls `relay::run` with
  `HttpOpener`; `test_connection` uses `HttpOpener` (initialize, `notifications/initialized`,
  tools/list) and prints the result; `load-balance` prints the error and exits 2.
- `crates/mcp-client/src/lib.rs`, `crates/mcp-proxy/src/lib.rs`: declare the new modules;
  `mcp-proxy` stops exporting `ForwardingStrategy` and `LoadBalancingStrategy`.
- `crates/mcp-client/Cargo.toml`: add `sse-stream` (its current release, pinned by
  Cargo.lock); feature `test-support`; a dev dependency on itself
  (`mcp-client = { path = ".", features = ["test-support"] }`) so `cargo test -p mcp-client`
  works alone.
- `crates/mcp-proxy/Cargo.toml`: add `tracing-subscriber`; dev dependency on `mcp-client`
  with `features = ["test-support"]`.
- `Cargo.toml`: `[workspace.package] rust-version = "1.89"`; each crate gets
  `rust-version.workspace = true`.
- Fix every warning `cargo clippy --workspace --all-targets` reports today: collapsible `if`
  (4), redundant closures (3, including `crates/mcp-proxy/src/stdio_proxy.rs:59` and
  `crates/mcp-client/src/client.rs:319`), map keys iteration, `print!` ending in a newline,
  `too_many_arguments` (remaining functions take a struct), `io::Error::other`, `map_or`,
  redundant reference in `println!`.

Delete (orphaned by the changes above):
- `crates/mcp-connect/src/transport.rs`.
- In `crates/mcp-connect/src/commands/proxy.rs`: `send_notification`, `fallback_transports`
  and `test_no_default_fallbacks`, `get_oauth_token`, `run_load_balance`,
  `run_notification_demo`, `test_load_balance_initializes_once`.
- In `crates/mcp-proxy/src/strategy.rs`: `ForwardingStrategy`, `LoadBalancingStrategy`,
  `const INITIALIZED_METHOD` and imports they alone used. `ProxyStrategy` stays for `serve`.
- `Commands::NotificationDemo` in `main.rs`.

Tests:
1. Relay, both directions (`crates/mcp-proxy`): with `MockOpener`, the remote sends progress,
   an elicitation, `notifications/tools/list_changed`, sampling and roots; all reach the IDE
   and the IDE's answers reach the remote.
2. Relay, concurrency and cancel: while a slow call is in flight, a second call returns
   first; the IDE's `notifications/cancelled` reaches the remote unchanged; a late reply to
   the cancelled id is dropped.
3. Relay, fidelity: an unknown method and unknown fields arrive byte for byte; a pretty
   printed reply arrives as one line equal to the original with CR and LF removed.
4. Relay, ordering: ping is answered locally; a remote request before `initialized` is held
   and arrives after it; IDE messages sent before the initialize reply go out after it,
   `initialized` first.
5. Relay, timeout: no reply within `--timeout` gives -32001 and cancels on the remote;
   progress restarts the timer; the late reply is dropped.
6. Relay, session expired: two messages fail with `SessionExpired` together; one restart
   happens, its initialize reply does not reach the IDE, and both messages are resent.
7. Relay, shutdown and failures: on EOF pending requests get -32003 and `run` returns
   `Eof`; an `open` that fails with `Status(403)` gives the initialize -32004, a queued
   request -32003, and `run` returns `RemoteLost`; a malformed line gets -32700 and is not
   sent; a batch array is sent unchanged.
7b. Relay, logs: before the handshake, and with a remote that declared no `logging`, no
   `notifications/message` reaches the IDE; with `logging` declared, an info event arrives
   with logger `mcp-connect` and no timestamp; after `logging/setLevel` to `error`, info
   events stop; an event from target `mcp_proxy::relay::writer` is not sent; every stdout
   line parses as JSON-RPC.
8. `StreamableHttp` against the HTTP mock (`crates/mcp-client/tests/streamable.rs`): an SSE
   body with three messages yields all three; 202 yields nothing; `Mcp-Session-Id` and
   `MCP-Protocol-Version` are sent; a 404 with a session gives `SessionExpired` and clears
   the session; the GET opens after `initialized`, 405 is tolerated, a dropped GET reopens
   with `Last-Event-ID`; static headers are on GET and POST; a cross host redirect is not
   followed; DELETE on close; a request whose connection closes after the server read it is
   not resent; a request that hit a connect error is resent; an SSE body that ends without
   the reply gives `Other`.
9. Arguments (`crates/mcp-connect`): Linear's `mcp-remote` argv, `<url> 3334`,
   `--header "Authorization:Bearer ${TOKEN}"` with `TOKEN` set and unset, a header file with
   a comment, `"--transport sse-only"` as one argument, an unknown flag with a value,
   `test --transport http` and `test --transport stdio`, and `registry list --show-all`
   (untouched by the pre pass) all give the expected result.

Test locations: 1 to 7b in `crates/mcp-proxy/tests/relay.rs`; 8 in
`crates/mcp-client/tests/streamable.rs`; 9 in `crates/mcp-connect/src/args.rs` unit tests.

Verify: check; M1, M5, and the header part of M8. Ships together with phase 2.

### 2. OAuth

Create:
- `crates/mcp-client/src/oauth/store.rs`: `FileCredentialStore` implementing rmcp
  `CredentialStore`. Path `dirs::cache_dir()/mcp-connect/oauth/<md5 of endpoint>.v2.json`;
  content `{"client_secret", "redirect_uri", "credentials": StoredCredentials}`; writes to a
  temp file opened with owner only access (mode 0600 on Unix), then rename;
  `acquire_refresh_guard` takes `std::fs::File::lock` on `<md5>.v2.lock`.
- `crates/mcp-client/src/oauth/convert.rs`: old `<md5>.json` (`CachedTokenData`,
  `crates/mcp-client/src/oauth_discovery.rs:66-73`) to v2, when v2 is missing.
  `access_token`, `refresh_token`, `client_id`, `client_secret` copy; `token_type` "bearer";
  `token_received_at` now; `expires_in` = `expires_at` minus now (0 if past, absent if null);
  `granted_scopes` empty; `issuer` none; `redirect_uri` `http://localhost:8085/callback` (the
  old default, `oauth_discovery.rs:509`); `client_id: "dynamic"` means no credentials. The
  old file stays.
- `crates/mcp-client/src/oauth/callback.rs`: the listener moved out of
  `OAuthDiscovery::authenticate` and `wait_for_callback` (`oauth_discovery.rs:576-694`, with
  its `crate::templates` pages), taking the port and path, returning `(code, state)`.
  `OAuthDiscovery` calls it until phase 4 deletes `OAuthDiscovery`.
- `crates/mcp-client/src/oauth/mod.rs` declaring the modules below; `pub mod oauth` in
  `crates/mcp-client/src/lib.rs`.
- `crates/mcp-client/src/oauth/session.rs`:
  `OAuthSession::new(endpoint: &str, options: OAuthOptions, browser: Arc<dyn BrowserOpener>) -> Result<Arc<OAuthSession>, OAuthError>`
  builds an `AuthorizationManager` from the store and `OAuthOptions`, applies
  `configure_client` with the stored or given client, and gives `token()`, `refresh()`,
  `sign_in()` and `pending_sign_in(&self)`. `BrowserOpener` is a trait with
  `open(&self, url: &str)`; `SystemBrowser` uses the `open` crate. `sign_in` is single flight (a
  shared future behind a mutex), takes `<md5>.v2.signin.lock`, opens the browser through an
  injected `BrowserOpener` (so tests drive it), applies `--authorize-param` to the URL, and is
  bounded by `--auth-timeout`. `pending_sign_in()` lets the caller wait for an unfinished
  one.
- `crates/mcp-client/src/oauth/convert.rs` keeps its own copy of the old file's struct and
  path helper (`CachedTokenData` and `get_cache_path`, `oauth_discovery.rs:66-73, 135-140`),
  since phase 4 deletes `oauth_discovery.rs`.
- `crates/mcp-client/src/oauth/provider.rs`: `ManagerTokenProvider`, an implementation of the
  existing `TokenProvider` trait (`crates/mcp-client/src/auth.rs:389-392`) backed by
  `OAuthSession::token()`, for `serve`'s `McpRemoteClient`.

Change:
- `crates/mcp-client/src/remote_options.rs`: `OAuthOptions { client_id, client_secret, scopes, auth_url, token_url, redirect_port, callback_path, authorize_params, auth_timeout }`.
- `crates/mcp-client/src/streamable.rs`: token on every request; the 401 rule.
- `crates/mcp-connect/src/args.rs`: `RemoteArgs` gains `oauth_client_id`,
  `oauth_client_secret`, `oauth_redirect_port: Option<u16>`, `oauth_scopes` (comma list),
  `oauth_auth_url`, `oauth_token_url`, `callback_path`, `static_oauth_client_info`,
  `authorize_param` (repeatable), `resource` (warns), `auth_timeout` (default 300);
  `Commands::Auth { url: Option<String>, port: Option<String>, #[arg(long, hide = true)] endpoint: Option<String>, #[arg(long)] clear: bool, #[command(flatten)] remote: RemoteArgs }`.
- `crates/mcp-connect/src/commands/proxy.rs`: `run_proxy` builds an `OAuthSession` (unless
  `--auth-token`, an `Authorization` header or any `--header` turns OAuth off), passes it to
  `HttpOpener::new`, and after `relay::run` returns awaits `session.pending_sign_in()`
  bounded by `--auth-timeout`. `run_auth` uses `OAuthSession::sign_in`; `--clear` removes the
  v2 and the old file.
- `crates/mcp-connect/src/commands/serve.rs`: `setup_oauth_provider` and `perform_oauth_flow`
  use `OAuthSession` and return `ManagerTokenProvider`; config maps as in the design;
  `usePkce: false` warns; imports left unused (`OAuthDiscovery`, `OAuthMetadata`,
  `ClientToken`, `StaticTokenProvider`) are removed.
- `crates/mcp-client/src/test_support/http_mock.rs`: OAuth mode for tests 12 to 15: 401 with
  `WWW-Authenticate` until a valid bearer arrives; protected resource and authorization
  server metadata; a registration endpoint; a token endpoint for code and refresh grants that
  counts requests and can rotate refresh tokens; `MockBrowser` (a `BrowserOpener`) that
  records the URL and calls the callback with a code.
- `crates/mcp-connect/Cargo.toml`: dev dependency on `mcp-client` with
  `features = ["test-support"]` for test 15.
- `Cargo.toml`: `rmcp = { version = "=3.11.0", features = ["auth"] }`.

Tests:
10. Conversion: an old file becomes v2 with the mapping above; a past `expires_at` gives 0; a
    null gives absent; `"dynamic"` gives no credentials; the secret is carried; the old file
    stays; the v2 file has mode 0600 on Unix and is written through a temp file (no partial
    file after a failed write); `initialize_from_store` accepts the result (no issuer).
11. `auth --clear` removes both files, and the next run does not convert again.
12. 401 against the HTTP mock with a token endpoint mock: refresh then retry succeeds; a
    second 401 starts sign in; with no credentials the first 401 starts sign in (the
    `BrowserOpener` mock records the URL and a mock callback completes it) and the request is
    retried; three concurrent 401s run one sign in; a sign in past `--auth-timeout` gives
    -32002 and `run` returns `RemoteLost`; two sessions for one endpoint open the browser
    once.
13. Refresh: an expired stored token is refreshed before the first request; two refreshes in
    parallel make one token request, and the second loads the saved token (checks that rmcp
    reloads after the lock).
14. Options: `--oauth-auth-url` and `--oauth-token-url` skip discovery;
    `--authorize-param audience=x` appears in the authorize URL; `--authorize-param
    client_id=y` is refused; `--static-oauth-client-info @file` with `${VAR}` sets client id
    and secret; redirect port precedence follows the design.
15. `serve`: a configured server with `oauth` reads a v2 token and a refresh reaches its
    requests through `ManagerTokenProvider`.

Test locations: 10, 11, 13, 14 in `crates/mcp-client/tests/oauth.rs`; 12 in
`crates/mcp-proxy/tests/relay_oauth.rs` (Relay with `HttpOpener`, `HttpMock` OAuth mode and
`MockBrowser`); 15 in `crates/mcp-connect/src/commands/serve.rs` tests against `HttpMock`.

Verify: check; M2, M3, M8.

### 3. Legacy SSE and fallback

Create:
- `crates/mcp-client/src/legacy_sse.rs`: `LegacySse`.

Change:
- `crates/mcp-client/src/streamable.rs`: `HttpOpener` applies `--transport` and the
  fallback rule.
- `crates/mcp-client/src/test_support/http_mock.rs`: a legacy mode and a configurable status
  for the initialize POST and the SSE GET.

Tests:
16. Fallback: 404 and 405 fall back and a tool call works; a non JSON body falls back; 401,
    403, 429 and 503 do not.
17. Legacy: a cross origin `endpoint` is refused with a message saying so; no `endpoint`
    within the timeout fails; a non 2xx POST fails that message only (-32004); the stream
    ending gives -32003 to pending requests and `RemoteLost`; a 401 refreshes and retries.
18. `--transport`: `sse-first` opens legacy first and falls to streamable on a 405 GET;
    `http-only` never falls back; `sse-only` never tries streamable.

Tests 16 and 17 also check the open failure rule: a 403 gives the initialize -32004 and `run`
returns `RemoteLost`. Locations: `crates/mcp-client/tests/legacy.rs` for 16 to 18, and the
Relay assertions in `crates/mcp-proxy/tests/relay.rs`.

Verify: check; M4.

### 4. Remove what nothing uses

Delete:
- The whole file `crates/mcp-client/src/oauth_discovery.rs` (`OAuthDiscovery`,
  `OAuthMetadata`, `OAuthRequirement` and its private types), and from
  `crates/mcp-client/src/auth.rs` the `OAuthClient`, `OAuthClientConfig` and `ClientToken`
  types (`TokenProvider` and `StaticTokenProvider` stay); their re-exports in
  `crates/mcp-client/src/lib.rs`. After phase 2 nothing calls them.
- `crates/mcp-proxy/src/auth_proxy.rs` and its re-export.
- The `mcp-server` crate: workspace member, `crates/mcp-proxy/Cargo.toml` and
  `crates/mcp-connect/Cargo.toml` lines, `ProxyError::Server` in
  `crates/mcp-proxy/src/error.rs`, and `examples/minimal_server_test.rs` (not compiled today;
  it already lacks `token_provider`).
- The unused `rmcp` dependency in `crates/mcp-types/Cargo.toml`.

Change: ARCHITECTURE.md, README.md (Rust 1.89+), PROJECT_MINDMAP.md, docs/advanced.md,
docs/api-reference.md, docs/contributing.md and examples/simple_usage.md drop removed
commands, flags and crates, and document the `mcp-remote` drop in.

Kept for `serve` (follow up plan): `McpRemoteClient` with its `fallback_transports`
parameter, `crates/mcp-client/src/transport/` (http, stdio, tcp, `create_transport`),
`TransportType` with all variants, `ProxyConfig`, `crates/mcp-proxy/src/stdio_proxy.rs`,
`proxy.rs`, `strategy.rs` (`ProxyStrategy`), `version.rs`, `mcp-types` traits,
`crates/mcp-connect/src/mock_remote.rs`, `session_tests.rs`. They are still reachable from
`serve`, so no dead code warning; the follow up plan removes them with `serve`'s move.

Verify: check; `mcp-connect --help`, `proxy --help`, `auth --help`, `test --help`,
`serve --help` exit 0; `mcp-connect load-balance` exits 2 with the message; M1 to M4 again.

## Manual checks

With a local build (`cargo install --path crates/mcp-connect`) added to Claude Code:

- M1. Cases 1 and 4: a public no auth remote, then one with `--auth-token`; tools list and
  one tool call works.
- M2. Cases 2 and 3: add the server with no saved token; the browser opens; after sign in,
  tools list (once with and once without a client id). Then once more with
  `mcp-connect auth <url>` first.
- M3. Case 9: edit `expires_in` to 0 in the v2 file, call a tool; it works and no browser
  opens.
- M4. Case 5: a live legacy only remote, with and without OAuth; tools list and one tool
  call works.
- M5. Cases 6, 7, 8, 10: an rmcp example server run locally with progress, elicitation,
  list_changed, sampling and an unknown method; cancel a slow call from the IDE.
- M6. Exit: stop the remote during a session; Claude Code shows the -32003 message and the
  server as disconnected.
- M7. Callback port collision: `mcp-connect auth` for two different endpoints on one port at
  once; the second fails naming `--oauth-redirect-port`.
- M8. Case 12: Linear's documented config with `mcp-remote` replaced by `@dreygur/mcp`
  (phase 2), and the `--header` with `${TOKEN}` config (phase 1).

Case 11 is covered by test 16, not by hand.
