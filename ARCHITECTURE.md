# Architecture

mcp-connect bridges a local MCP client (Claude Code, Cursor, Zed...) on stdio to a remote MCP
server over HTTP. It is a drop in for `mcp-remote`: the same arguments work with the package
name swapped. The plan behind the current design is `docs/plans/proxy-relay.md`.

## Crates

```text
crates/
├── mcp-client/     remote side: transports, OAuth, test doubles
│   ├── remote.rs          Opener / RemoteTransport traits, RemoteEvent, SendError
│   ├── streamable.rs      streamable HTTP transport, HttpOpener, transport fallback
│   ├── legacy_sse.rs      2024-11-05 HTTP+SSE transport
│   ├── oauth/             sign in, token store, old token conversion, callback page
│   ├── test_support/      MockOpener, HttpMock, MockBrowser (feature test-support)
│   └── client.rs, transport/   McpRemoteClient, still used by `serve`
├── mcp-proxy/      local side
│   ├── relay.rs           raw JSON relay between stdio and one remote
│   ├── pending.rs         requests waiting for a reply, timeouts, late replies
│   ├── log_layer.rs       our logs to the IDE as notifications/message
│   └── stdio_proxy.rs, strategy.rs   the loop `serve` still runs on
├── mcp-config/     .mcp-connect.json, .env, ${VAR} expansion
├── mcp-registry/   MCP Registry API client
├── mcp-types/      config types and shared errors
└── mcp-connect/    the CLI
```

## The proxy path

`mcp-connect <url>`, `mcp-connect proxy` and `mcp-connect test` share one argument set
(`crates/mcp-connect/src/args.rs`), including `mcp-remote`'s arguments.

```text
IDE --stdin--> Relay --RemoteTransport::send--> remote
IDE <--stdout- Relay <--RemoteEvent channel---- remote
```

- Messages pass as raw JSON text, never parsed into typed models, so unknown methods and
  fields survive. The relay parses a copy only to read ids and the few methods it acts on.
- Requests run concurrently. Cancels, timeouts and late replies are tracked per id, so the
  IDE never gets two answers for one request.
- `ping` is answered locally; remote requests wait for the IDE's `initialized`.
- An expired remote session is restarted once for every failure that saw it.
- Only the relay's writer touches stdout. Logs go to stderr (warnings, or all with
  `--debug`) and to the IDE as `notifications/message` when the remote declared `logging`.

## Transports

- Streamable HTTP (2025-06-18): one POST per message, every streamed message forwarded,
  session and protocol version headers, a GET stream reopened with `Last-Event-ID`, DELETE
  on close. A message is resent only when its connection never opened.
- Legacy HTTP+SSE (2024-11-05): used when the streamable initialize gets a 4xx other than
  401 and 403, or a body that is neither JSON nor SSE. `--transport` sets the order. The
  legacy endpoint must share the URL's origin.
- Redirects to another origin are refused, so headers and tokens stay with the remote.

## OAuth

Built on rmcp's `AuthorizationManager` (pinned to 3.11.0). On a 401 the proxy refreshes,
else opens the browser and waits, as `mcp-remote` does; `mcp-connect auth <url>` does the
same from a terminal. Tokens live in `<cache>/mcp-connect/oauth/<md5>.v2.json` with the
client secret; old token files are converted once and left in place. Concurrent 401s share
one sign in, and a lock file stops other processes from opening a second browser.

## serve

`mcp-connect serve` multiplexes every server in `.mcp-connect.json` behind one stdio entry,
prefixing tool and resource names with the server name. It still runs on `McpRemoteClient`
and `stdio_proxy`, and shares the OAuth token store with the proxy. Moving it onto the relay
pieces is a follow up.
