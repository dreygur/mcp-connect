# mcp-connect

One bridge from local MCP clients (Claude Code, Claude Desktop, Cursor, Zed...) to any remote
MCP server, a drop in for `mcp-remote`, in Rust. A config that works with `mcp-remote` must
keep working when the package name is swapped to `@dreygur/mcp`.

## Architecture (rmcp)

- Server side: stdio to the IDE. Logs go to the IDE as `notifications/message` after the
  handshake, never raw on stdout; `--debug` also writes logs to stderr. No timestamps or
  colors in `notifications/message`.
- Client side: streamable HTTP first, legacy HTTP+SSE as fallback. No remote is left behind.
- Proxy: forwards everything both ways, concurrently, including cancellation.

## Development Guidelines

- **Research First**: Always read documentation before using any API from crates
- **Use Context7**: For crate documentation lookup
- **Use GitHub MCP**: For accessing github.com repositories
- **Be Precise**: Don't hallucinate, always be accurate
- **Crates Organization**: Organize project as separate crates
- **Study Before Code**: Research requirements, design interfaces and architecture before implementation

## Workflow

1. Study and research all requirements
2. Design interfaces and architecture
3. Implement each crate systematically
4. Test integration

## Important Notes

- Examples in GitHub repositories may not work - rely on official documentation
- Always verify API usage through proper documentation
