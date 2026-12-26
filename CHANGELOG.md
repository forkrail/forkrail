# Changelog

What changed in each forkrail release, in plain words. Every release is on
[GitHub](https://github.com/forkrail/forkrail/releases).

## 0.3.0

**Before you upgrade.** This release needs CLI 0.3.0 wherever forkrail is used with AWS credentials:
an older one says so and stops. After the upgrade, deploy each app once more. WebSockets, queues,
workflows and all of the download fix below need a deployment made by this release.

**WebSockets.** Functions accept WebSocket connections as they do on Vercel, so apps that use `ws`,
Socket.IO, Hono, `upgradeWebSocket()` or FastAPI run unchanged. A socket stays open up to the
function's maximum duration, and counts in logs and spend like any request. An app deployed before
this release answers an upgrade as a plain request until it's deployed again.

**Files and Edge Config.** The dashboard has a Storage page.
- Files keeps an app's files in the install's own S3 bucket, for `@vercel/blob` as it is: public and
  private stores, client uploads, multipart, presigned URLs, expiry and image resizing.
- Edge Config keeps flags and settings that Node functions read from memory, for
  `@vercel/edge-config` as it is. A change is in force within seconds, with no redeploy, and older
  versions can be restored.
- In a terminal: `forkrail files` and `forkrail edge-config`.

**Databases.** Make Postgres at Neon, Supabase or Prisma, Redis at Upstash or SQLite at Turso, in your
own account there, or add one you already run by its connection string. Connecting a project writes
the env vars Vercel's integrations write. In a terminal: `forkrail db`.

**Queues and workflows.** Apps that use `@vercel/queue` or the Workflow SDK run unchanged, with the
messages and runs kept in your AWS account. The Workflows page shows each run step by step and each
topic's messages, and can cancel a run, run it again or send a failed message again. In a terminal:
`forkrail workflows` and `forkrail queues`. Receiving messages yourself (poll mode) isn't supported yet.

**Drains.** Send a project's logs, or its Web Analytics events, to your own HTTPS endpoint within
seconds, in Vercel's drain format and signed the same way. In Project Settings > Drains, or with
`forkrail drains`.

**Firewall and CDN.**
- New projects start with default rules that stop scans for paths no app should serve, such as
  `/.env` and `/.git`. Projects from before the upgrade can turn them on in Firewall.
- Custom rules can be put in groups.
- A project can have its own limits on connections and requests from one address.
- A CDN page shows what a project's cache answers and what it doesn't.
- `forkrail firewall rule add` no longer crashes.

**Security.**
- The sign-in cookies of protected deployments are tied to the one host they're for.
- The dashboard refuses changes posted from another site's page.

**Upgrades.**
- When a new release is out, owners see an **Update** button in the dashboard's top bar.
- The dashboard can't be redeployed while an upgrade or a Go back is running.
- The build image that Go back needs is no longer removed after several upgrades.
- Going back to 0.2.0 keeps the new stores, messages and runs, but nothing serves them until you
  upgrade again. See [docs/install.md](docs/install.md#upgrading).

**Builds and deploys.**
- A project with no framework and a build command must leave a `public` folder or name its output
  folder. Before, such a build published the project's own source folder.
- A finished build whose report to the install got lost is found within about two minutes.
- `forkrail sweep` also clears the files left by deleted Next.js deployments.
- The terminal says when a production deployment is ready but not live, as with `--skip-domain`.

**Reliability.**
- Long downloads and streamed answers are more reliable.
- The dashboard keeps you signed in through a short fault of its table.

**For agents.** `forkrail mcp` has 43 tools, with new ones for storage, databases, queues, workflows,
drains and the firewall.

## 0.2.0

**Upgrades.** An install can now move to a newer release while its apps keep serving. Press
**Upgrade** in the dashboard (Settings > Updates), or run `forkrail upgrade` in a terminal.
`forkrail upgrade --back` (or **Go back**) runs the release before again. The dashboard only takes
releases signed with forkrail's release key. An install from 0.1.6 upgrades from a terminal the
first time; see [docs/install.md](docs/install.md#upgrading). After upgrading, redeploy each
production app once: a deployment keeps the runtime it was made with, so older ones don't get this
release's protections.

Then update the CLI on every other computer that deploys to the install
(`curl -fsSL https://forkrail.com/install | sh`). A CLI from before 0.2.0 still works against an
upgraded install, but it drops settings it doesn't know when it saves a change. From 0.2.0 on, a CLI
that's too old for the install says so and stops.

**Faster Node cold starts.** Node APIs ship only the npm files a running app reads, and Next.js
packages leave out the image library when nothing uses it. Production deployments of Node apps
also get a code cache and a module pack made at deploy, so a cold start compiles and opens less.
Six project settings turn each part off (`FORKRAIL_CODE_CACHE`, `FORKRAIL_MODULE_PACK` and others in
[docs/deploying.md](docs/deploying.md)).

**Next.js.** Next.js 16.5 runs on forkrail's own server, the router serves partial prerendering
shells, and Next.js's own test suite gives the same results as on Forkrail Cloud. Next.js is no
longer marked beta.

**Security.**
- Visitors can't send the headers forkrail uses between its own parts.
- Answers that depend on the visitor are never cached, and spoofed forwarding headers are dropped.
- An app's cookies stay on its own host, so one app can't set cookies for the dashboard or another
  app.
- Every HTTPS answer tells browsers to use HTTPS only, and the dashboard sends the same headers.
- The image optimizer can't be stalled by a looping photo, and AVIF and HEIF images are never
  decoded.
- Only alarms and budgets may send to the install's alerts topic.
- Apps on the shared role don't get the role's keys.

**Builds.**
- Bun 1.4.5 and Vercel's lockfile order.
- A compiler for Node packages that have no arm64 binary.
- Monorepo apps: `forkrail git connect --workspace`.
- Big source folders are zipped as they're read, and a GitHub repository can be up to 512 MiB
  zipped when the install allows it ([docs/deploying.md](docs/deploying.md)).
- Build caches expire 7 days after last use (31 days at most), and one copy of the source is kept.
- A paused project builds nothing on a push.
- `builds` entries for `@vercel/node` get their packages, and an entry that only exports its app is
  served.

**Apps that crash.** An app that can't start answers 500 at once and its error is in the project's
logs, instead of every request waiting 15 seconds for a 503. A crash is the app's own 500, once.

**Spend and logs.**
- Spend adds no Global Accelerator fee to an install that doesn't have one, and data out is priced
  for its region.
- `forkrail logs` and `forkrail usage` work from your own computer.
- One failed-deploy email per project every 30 minutes at most.

**Router.** Faster routing and tighter access, from outside pull requests by Vedant Mahajan. Thanks
also to Michael Giraldo for the GitHub archive limits, workspace builds and the guide to preview
deploys of static sites built in CI.

## 0.1.6

`forkrail mcp`, `--json` output and a plugin for Claude Code and Codex.
