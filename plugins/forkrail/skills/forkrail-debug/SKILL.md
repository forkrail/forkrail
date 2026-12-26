---
name: forkrail-debug
description: Find out why a Forkrail build failed or why a deployed app returns errors, from the build log and the app's request and runtime logs, then fix it. Use when a Forkrail deploy fails, a deployment shows an error, or the deployed app returns 500s or misbehaves.
---

# Debugging on Forkrail

## A build that failed

1. `get_deployment` with the id: `error.step` says where it stopped (Installing, Building, Deploying) and `error.message` why. A failed deploy's own answer has the same, with `log_tail`.
2. `get_build_logs` with `errors_only: true` for the lines that read like errors, or `tail: 300` for the end of the log.
3. Common causes:
   - **Installing:** a lockfile out of date with `package.json` (run the install locally and commit the lockfile), a private package with no token, a Node or Python version the project pins that isn't available.
   - **Building:** the same error `npm run build` (or the framework's build) gives locally. Run it locally to see it faster.
   - **Missing env vars at build time:** set them with `set_env` (see forkrail-config), then `redeploy`.
4. Fix, then deploy again. Don't change the project's framework settings to make a build pass without saying so.

## An app that returns errors

1. `get_runtime_logs` with the project and `status: "5xx"` (or `"4xx"`), `since: "1h"`: each request's time, status, path, duration and `app_errors`, the lines its app printed that read as errors.
2. For one request, ask again with `request` set to its id: the request in full, with everything the app printed while it ran. Stack traces are there.
3. `get_runtime_logs` with `output: true` (and `level: "error"` or `search`) reads the app's own output across requests.
4. A missing env var at runtime is the commonest cause: `list_env` shows the names set for production, preview and development. Values are never read back.
5. Fix and deploy a preview first. If production is broken now and the person wants it back at once, `rollback` the project, then fix.

## When it isn't the code

- **Paused:** the app shows a paused page because a spend budget or another limit was reached. Only the person can change that, in the dashboard.
- **403 on a path like `/.env`, `/.git/...`, `/backup.zip` or `/phpinfo.php`:** a default firewall rule denied it (`get_firewall` lists them and which are on). They guard files no app should serve. If the app really serves that path, tell the person: they turn the rule off (`set_default_rules` with `rule`, only when they ask) or add a bypass rule for that path in the dashboard.
- **`sign_in` or `role` errors:** the person signs in again (`login`), or their role in the team doesn't allow it (a developer deploys previews only). Tell them.
