---
name: forkrail-deploy
description: Deploy the project to Forkrail, as a preview or to production, check how a deployment stands, promote it or roll back. Use when the user asks to deploy, ship, publish, put the app online, get a preview link, or roll back on Forkrail.
---

# Deploying to Forkrail

Forkrail builds a folder's source on the platform and serves it: Next.js, Vite, Astro, SvelteKit, Nuxt, React Router, Remix, TanStack Start, Express, Hono, FastAPI, Django, Flask, Go, Rust and static sites. The framework is found by itself and `vercel.json` is read as it is, so there is nothing to configure first and nothing to build locally.

## Tools

Use the `forkrail` MCP server's tools (`forkrail mcp`, which this plugin starts). Without them, the CLI answers the same in JSON:

| MCP tool | CLI |
| --- | --- |
| `whoami` | `forkrail whoami --json` |
| `deploy` | `forkrail deploy DIR --json` (`--prod` for production, `--no-wait` to return at once) |
| `get_deployment` | `forkrail inspect ID --json` (`--wait 300` to wait for the build) |
| `get_build_logs` | `forkrail inspect ID --logs --json` |
| `list_deployments` | `forkrail ls PROJECT --json` |
| `promote` | `forkrail promote ID --json` |
| `rollback` | `forkrail rollback PROJECT --json` |

The CLI's errors are JSON too: `{"status": "error", "reason", "message", "user_action_required"}`, exit code 1. When `user_action_required` is true, stop and tell the person what to do.

## Steps

1. **Signed in?** Call `whoami`. On a `sign_in` error, call `login`, show the person the `verify_url` and `user_code` it answers, and call `login` again once they say they approved it. Never ask for a password or token.
2. **The project's name.** If `AGENTS.md` names this folder's Forkrail project, use that. Otherwise the folder's name is used. Names are 1 to 40 of `a-z`, `0-9` and `-`, and unique on the platform: if one is taken, pick another (add a suffix), tell the person, and use it for every later deploy. After the first deploy, `forkrail agent init --project NAME` writes the name into `AGENTS.md` (and makes `CLAUDE.md` import it), so later sessions use the same one: offer it.
3. **Deploy a preview.** Call `deploy` with `path` set to the app's folder, absolute. In a monorepo that is the app's own folder (the one with its `package.json`, `requirements.txt`, `go.mod` or `Cargo.toml`), never the repository root unless the app is there.
4. **Wait for it.** `deploy` waits about 50 seconds. If it answers `queued` or `building`, call `get_deployment` with the `id` and `wait_seconds: 120`, as often as it takes.
5. **Ready:** give the person the URL from `urls`, and the dashboard `page`.
6. **Error:** the answer has `error` and `log_tail`. Fix the project and deploy again (see the forkrail-debug skill).

## Production

- Deploy to production only when the person asks for it: `deploy` with `production: true`, or `promote` a ready preview.
- `promote` refuses a preview whose env vars differ from production's. Then `redeploy` it with `production: true`, which builds it again with production's.
- `rollback` with the project puts the previous production deployment back at once, with no build. `to` names an older one.

## What a deploy uploads

The files a git checkout would have: `.gitignore` and `.vercelignore` are followed, and `node_modules`, `.git`, virtual envs, build output, caches and `.env.local` files stay behind. A committed `.env` goes, as from git. Up to 100,000 files and 1 GB.

## Limits

A team's spend budget and limits are the person's. A project paused by them answers with a paused page until they resume it in the dashboard: tell them, never work around it. Agents can read the budget (`get_spend`) but not change it.
