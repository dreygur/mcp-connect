# MCP Connect: project map

```text
mcp-connect: one bridge from local MCP clients to any remote MCP server
│
├── Purpose
│   └── drop in for mcp-remote: swap the package name, keep the arguments
│
├── Proxy path (mcp-connect <url> | proxy | test | auth)
│   ├── Relay (mcp-proxy)           raw JSON both ways, concurrent, cancel, timeouts
│   ├── Transports (mcp-client)
│   │   ├── streamable HTTP         sessions, GET stream, Last-Event-ID, DELETE
│   │   └── legacy HTTP+SSE         fallback on 4xx or non JSON; --transport order
│   └── Auth (mcp-client/oauth)
│       ├── static                  --auth-token, --api-key, --header, --header-file
│       └── OAuth on rmcp           browser sign in, refresh, token store, old file conversion
│
├── Multi server path (serve)
│   └── namespaced tools and resources from .mcp-connect.json (old client, shared token store)
│
├── Setup commands
│   └── init, config, registry, generate, update
│
└── Crates
    ├── mcp-client    transports, OAuth, test doubles
    ├── mcp-proxy     relay, log layer, serve loop
    ├── mcp-config    config file, .env, ${VAR}
    ├── mcp-registry  MCP Registry client
    ├── mcp-types     config types, errors
    └── mcp-connect   CLI
```

See `ARCHITECTURE.md` for details and `docs/plans/proxy-relay.md` for the plan behind it.
