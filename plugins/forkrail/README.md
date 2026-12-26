# Forkrail plugin for Claude Code and Codex

Lets a coding agent deploy the project it works on to Forkrail, follow the build, read build and runtime logs, set env vars and domains, promote and roll back. It does so as the person signed in to the Forkrail CLI, with their team's role and spend budget: an agent can do what they may do in the dashboard, no more.

## What's in it

- **MCP server:** `forkrail mcp`, started by the plugin over stdio. 43 tools: `login`, `whoami`, `list_projects`, `list_deployments`, `get_deployment`, `get_build_logs`, `deploy`, `redeploy`, `promote`, `rollback`, `cancel_deployment`, `get_runtime_logs`, `list_env`, `set_env`, `remove_env`, `list_domains`, `get_domain`, `add_domain`, `get_firewall`, `set_default_rules`, `list_databases`, `create_database`, `connect_database`, `list_storage`, `create_files_store`, `connect_files_store`, `create_edge_config`, `set_edge_config_items`, `connect_edge_config`, `get_spend`, `list_drains`, `add_drain`, `test_drain`, `pause_drain`, `remove_drain`, `list_queue_topics`, `get_queue_topic`, `resend_queue_messages`, `list_workflow_runs`, `get_workflow_run`, `cancel_workflow_run`, `rerun_workflow_run`, `read_docs`.
- **Skills:** `forkrail-deploy` (previews, production, promote, rollback), `forkrail-debug` (failed builds, errors while running), `forkrail-config` (env vars, domains, `vercel.json`, docs).
- **Commands (Claude Code):** `/forkrail:deploy`, `/forkrail:status`, `/forkrail:logs`, `/forkrail:rollback`.

## Install

The plugin runs the Forkrail CLI, so install that first:

```sh
curl -fsSL https://forkrail.com/install | sh        # macOS, Linux
irm https://forkrail.com/install.ps1 | iex          # Windows (PowerShell)
```

**Claude Code**

```
/plugin marketplace add forkrail/forkrail
/plugin install forkrail@forkrail
```

**Codex**

```sh
codex plugin marketplace add forkrail/forkrail
```

then install `forkrail` from `/plugins`.

**Only the MCP server**, in any agent that speaks MCP:

```sh
claude mcp add forkrail -- forkrail mcp
codex mcp add forkrail -- forkrail mcp
```

or in a JSON config (Cursor, Windsurf, VS Code and others):

```json
{ "mcpServers": { "forkrail": { "command": "forkrail", "args": ["mcp"] } } }
```

## Sign in

Run `forkrail login https://dashboard.your-domain.com` once, or let the agent call the `login` tool with that address: it answers a link and a code, you approve the terminal in your browser, and the agent goes on. On Forkrail Cloud, it's `forkrail login cloud`. After the first time, `forkrail login` alone signs in to the same one. `FORKRAIL_TOKEN` works too, for CI.

## Tell the project's agents how it deploys

```sh
forkrail agent init
```

writes a short section into `AGENTS.md` naming the project, saying to deploy previews unless production is asked for, and listing the tools and commands; `CLAUDE.md` gets `@AGENTS.md` so Claude Code reads it as well. Run it again to change the name; it only replaces its own section.

## Scripts

Every command the tools map to also answers in JSON: `forkrail --json deploy`, `forkrail --json inspect ID --wait 120`, `forkrail --json logs PROJECT`. Errors are `{"status": "error", "reason", "message", "user_action_required"}` with exit code 1.

Docs: https://forkrail.com/docs/agents
