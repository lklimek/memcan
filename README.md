# MemCan — Persistent Memory MCP Server

AI agents forget everything when a session ends. Every new session starts blank — you re-explain your preferences, the agent repeats mistakes you've already corrected, and hard-won project context evaporates.

MemCan fixes this. It gives agents a persistent, searchable memory store that survives across sessions. Agents automatically save learnings, decisions, and preferences as they work, and recall them at the start of the next session. Over time your agents get smarter: they remember your coding style, know which approaches failed before, and understand the quirks of your project without being told again.

Works with any MCP-compatible agent. Tested and optimized for [Claude Code](https://claude.ai/code).

Built on embedded [LanceDB](https://lancedb.com/) + [fastembed](https://github.com/Anush008/fastembed-rs) (in-process ONNX embeddings) + [Ollama](https://ollama.com/) (local LLM for fact extraction and deduplication). No cloud, no external database — by default everything runs locally on your machine.

## Quick Start

```bash
# 1. Install the plugin (run inside a Claude Code session)
/plugin marketplace add lklimek/agents
/plugin install memcan@lklimek

# 2. Run setup — installs CLI, downloads server config, generates API keys
/setup-memcan

# 3. Start the server (command printed by setup, typically:)
cd ~/.config/memcan/server && docker compose up -d
```

`/setup-memcan` guides you through everything: CLI install, Docker Compose server config, `.env` generation, and user rule creation. Restart Claude Code after setup. For all configuration options, see the [Setup Guide](SETUP.md).

## Architecture

MemCan uses a two-component architecture:

- **Server** (`memcan-server`) — long-lived HTTP MCP server handling embeddings, LLM, and storage. Runs as a Docker container or system service on port 8191 (internal), fronted by Traefik on port 8190.
- **CLI** (`memcan`) — thin HTTP client. Installed by `/setup-memcan`. No fastembed/LanceDB deps.

The Claude Code plugin connects to the server via HTTP MCP transport (Streamable HTTP).
HTTP requests use stateless JSON responses, so idle clients do not lose an expiring
server session. Queued writes live independently of individual HTTP requests.
While the Docker backend is unavailable, Traefik returns `503 Service Unavailable`
instead of advertising a missing endpoint with `404`.

### Read-only tasks web UI

The task browser at `/ui/tasks` uses GitHub sign-in. To enable it:

1. Register a dedicated [GitHub OAuth App](https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/creating-an-oauth-app)
   with the public MemCan origin as its homepage and `<origin>/ui/auth/github/callback` as its
   authorization callback. A GitHub App also works with that callback and no additional permissions.
2. Set the following values in the server's environment or `.env`:

   ```dotenv
   MEMCAN_WEBUI_PUBLIC_URL=https://memcan.example.com
   MEMCAN_WEBUI_GITHUB_CLIENT_ID=your-client-id
   MEMCAN_WEBUI_GITHUB_CLIENT_SECRET=your-client-secret
   MEMCAN_WEBUI_GITHUB_ALLOWED_LOGINS=<your-github-login>
   ```

3. For an initial Compose installation or an upgrade from password sign-in, install the release's
   Compose files and pull both images with `docker compose pull traefik memcan`. Use a Traefik
   version that supports `accesslog.fields.queryparameters.defaultmode` (verified with v3.8.0).
   On a fresh installation, run `docker compose up -d` to start all enabled profiles. When
   upgrading a running Compose installation, run `docker compose up -d --no-deps traefik`
   and then `docker compose up -d --no-deps memcan` before the first sign-in.
   On a non-Docker installation, restart MemCan and configure the reverse proxy to omit
   callback query strings from its access logs. When migrating, remove the old
   `MEMCAN_WEBUI_USERNAME`, `MEMCAN_WEBUI_PASSWORD`, and UI proxy Basic-auth middleware.
4. Open `<origin>/ui/tasks`. The UI stays unmounted if any of the four settings is missing or
   invalid. Preserve the original `Host` at the proxy. The public URL permits its host on UI
   routes. Configure `MEMCAN_ALLOWED_HOSTS` separately if agents access `/mcp` through that host.

Separate GitHub usernames with commas. MemCan matches each complete username case-insensitively.
For later allowlist edits, apply each change with `docker compose up -d --no-deps memcan` or
restart the MemCan service. Before a username change, remove the old name and apply the change
because anyone can claim it. After verifying the new name, add it and apply the updated list.
See [GitHub’s guidance on username changes](https://docs.github.com/en/account-and-profile/concepts/username-changes).
All listed accounts receive `MEMCAN_WEBUI_ROLE` (default `viewer`). Every role is read-only.

GitHub tokens are used to verify identity and discarded. MemCan's HttpOnly session cookie expires
after 30 minutes idle or 8 hours total (`MEMCAN_WEBUI_SESSION_IDLE_SECS`,
`MEMCAN_WEBUI_SESSION_ABSOLUTE_SECS`). Sign-out and server restarts end MemCan sessions. The browser
uses the session and a CSRF token to reach the read-only UI backend at `/ui/api/mcp`. Agents can
continue to use `/mcp` with their Bearer key.

Terminate TLS at the reverse proxy. For local testing, an HTTP public URL requires
`MEMCAN_WEBUI_ALLOW_INSECURE_HTTP=true`. The bundled Compose entrypoint serves plain HTTP.
Its dedicated UI routers enforce `TRAEFIK_IP_ALLOWLIST` (localhost by default) and separate
per-client rate limits for authentication and other UI requests. When using an external proxy,
exclude the OAuth callback query string from its access logs.

### Stack

- **LanceDB** — embedded vector database (no server needed, data stored locally)
- **fastembed** — in-process ONNX embeddings (`MultilingualE5Large`, 1024 dimensions, ~1.3 GB model downloaded on first use)
- **Ollama** — LLM inference (`lklimek/gemma4-text:26b-a4b-it-qat` by default, via [ollama-rs](https://github.com/pepperoni21/ollama-rs)); MemCan reads `OLLAMA_HOST` and `OLLAMA_API_KEY` from settings and passes them to the Ollama client. A GPU is recommended for best performance. The default needs ~16GB VRAM (projector-free build, full GPU residency) — on smaller cards (e.g. 8GB), set `LLM_MODEL=qwen3.5:9b` instead. See [`docs/memcan-model-guide.html`](docs/memcan-model-guide.html) for the trade-offs.
- **rmcp 1.1** — Rust MCP SDK with Streamable HTTP transport
- **axum** — HTTP framework mounting MCP service + health endpoint + auth middleware
- **DISTILL_MEMORIES** — when enabled (default: `true`), the LLM extracts structured facts from raw text before storing

## MCP Tools

| Tool | Description |
|------|-------------|
| `add_memory` | Store a memory with optional project scope and metadata (async, returns queued) |
| `search_memories` | Semantic search across memories |
| `get_memories` | List all memories for a scope |
| `delete_memory` | Remove a memory by full UUID or unambiguous short-ID prefix (>= 8 chars) |
| `update_memory` | Modify existing memory content by full UUID or unambiguous short-ID prefix (async, returns queued) |
| `count_memories` | Count memories for a scope (without fetching content) |
| `list_collections` | Discover available collections, point counts, and valid filter values |
| `search_standards` | Search indexed standards (CWE, OWASP, etc.) by semantic similarity |
| `search_code` | Search indexed code snippets by semantic similarity |
| `get_queue_status` | Check status of async add/update operations |

## Memory Scoping

- `project="penny"` → scoped to project (stored as `user_id=project:penny`)
- No project → global scope (stored as `user_id=global`)

## Claude Code Context Persistence

Claude Code loads context into the attention window via several mechanisms. MemCan leverages them to ensure agents always know to use memory:

| Mechanism | Location | When Loaded | Shared? |
|-----------|----------|-------------|---------|
| **User CLAUDE.md** | `~/.claude/CLAUDE.md` | Every session, all projects | Just you |
| **User rules** | `~/.claude/rules/*.md` | Every session, all projects | Just you |
| **Project CLAUDE.md** | `./CLAUDE.md` or `./.claude/CLAUDE.md` | When in that project | Team (via git) |
| **Project rules** | `./.claude/rules/*.md` | When in that project | Team (via git) |
| **Local CLAUDE.md** | `./CLAUDE.local.md` | When in that project | Just you (gitignored) |
| **Path-scoped rules** | `.claude/rules/*.md` with `paths:` frontmatter | On-demand, when matching files are touched | Team (via git) |
| **Auto memory** | `~/.claude/projects/<project>/memory/` | First 200 lines at session start | Just you |

The user rule created by `/setup-memcan` lives in `~/.claude/rules/memcan.md` — loaded into every session so agents always know to search and save memories.

## Ollama

MemCan uses [Ollama](https://ollama.com/) for local LLM inference (fact extraction and deduplication). **A GPU is strongly recommended** — the default model (`lklimek/gemma4-text:26b-a4b-it-qat`, a projector-free build with full GPU residency) runs too slowly on CPU for interactive use, and needs ~16GB VRAM. On an 8GB card, set `LLM_MODEL=qwen3.5:9b` instead (see [`docs/memcan-model-guide.html`](docs/memcan-model-guide.html)).

### Using the bundled Ollama (docker compose)

The setup skill writes `COMPOSE_PROFILES=ollama` to the server `.env`, which enables the bundled Ollama container. After `docker compose up -d`, pull the model into it:

```bash
docker compose exec ollama ollama pull lklimek/gemma4-text:26b-a4b-it-qat
```

**Disable bundled Ollama:** In the server `.env` (`~/.config/memcan/server/.env`), set `COMPOSE_PROFILES=` (empty) or remove the line entirely, then restart with `docker compose up -d`. Point MemCan at an external Ollama via `OLLAMA_HOST` if needed.

**GPU acceleration:** The bundled Ollama runs in CPU mode by default. To enable GPU, uncomment the `runtime: nvidia` and `deploy.resources` blocks in `docker-compose.yml` (requires NVIDIA drivers and `nvidia-container-runtime`):

```yaml
  ollama:
    runtime: nvidia
    deploy:
      resources:
        reservations:
          devices:
            - driver: nvidia
              count: all
              capabilities: [gpu]
```

**Open WebUI:** Add `webui` to the profiles (`COMPOSE_PROFILES=ollama,webui`) to also start Open WebUI.

### Using a standalone Ollama

```bash
# Install Ollama, then pull the default model
ollama pull lklimek/gemma4-text:26b-a4b-it-qat
```

If Ollama runs on a different machine, point MemCan at it:

```bash
OLLAMA_HOST=http://192.168.1.10:11434
# If the endpoint requires auth:
OLLAMA_API_KEY=your-token-here
```

> **Cloud LLM:** Ollama is the default. Either slot — primary (`LLM_PROVIDER`, `LLM_MODEL`, `LLM_API_KEY`, `LLM_BASE_URL`) or fallback (`LLM_FALLBACK_PROVIDER`, `LLM_FALLBACK_MODEL`, `LLM_FALLBACK_API_KEY`, `LLM_FALLBACK_BASE_URL`) — can run `anthropic` (alias `claude`, native Messages API with prompt caching), `openai`, `openrouter`, `openai-compatible` (alias `openai-compat`, base URL required), or `ollama`. A cloud fallback sends memory, code, and standards content to that third party whenever the primary is unavailable. See `.env.example`.

## Deprecated Features

### Auto-Hooks (SubagentStop / PreCompact)

**Status:** Removed in v0.35
**Alternative:** Use the `lessons-learned` skill (now in the [claudius](https://github.com/lklimek/claudius) plugin) for deliberate memory extraction.

The automatic extraction hooks (`SubagentStop` and `PreCompact` events calling `memcan extract`) have been removed due to severe quality issues:

- **Raw output storage**: The hooks captured entire agent outputs — conversation transcripts, research reports, TODO list renders — as "memories" instead of distilling actionable facts
- **Massive bloat**: In one project, 437 auto-hook memories consumed 760KB (95% of total storage). Three individual memories exceeded 50KB each, with the largest at 220KB (an entire TODO list dump stored verbatim)
- **Context overflow**: When `search` or `recall` returned these bloated memories, they consumed the entire context window, making Claude Code unusable
- **Low signal-to-noise**: The vast majority of auto-hook memories were ephemeral junk — commit hashes, temp file paths, test pass counts, file rename notifications

The `memcan extract` CLI binary remains available only for the legacy auto-hook pipeline and manual use; the current `lessons-learned` flow in the [claudius](https://github.com/lklimek/claudius) plugin talks to MemCan via the MCP `add_memory` / `remember` tools and does not call `memcan extract` (memories created by `memcan extract` continue to be tagged with `metadata.source="auto-hook"` and `type="lesson"`).

To clean up existing auto-hook memories, use `memcan-server purge-memories --source auto-hook` (planned capability — not yet implemented) or delete them individually via `memcan delete`.

## License

MIT

<sub>Co-authored by [Claudius the Magnificent](https://github.com/lklimek/claudius) AI Agent</sub>
