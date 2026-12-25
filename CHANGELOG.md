# Changelog

What changed in each forkrail release, in plain words. Every release is on
[GitHub](https://github.com/forkrail/forkrail/releases).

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
