# Changelog

What changed in each forkrail release, in plain words. Every release is on
[GitHub](https://github.com/forkrail/forkrail/releases).

## 0.6.5

- **Forkrail Cloud's Logs tell your app's time from the way to it.** A connected server now says how long it
  had each request. A request that your app answers in 33 ms, for a visitor on the other side of the world, no
  longer shows as 291 ms alone: Logs show the 33 ms, and what the way to your server and back took. `forkrail
  logs` shows the same for a project on Cloud.
- **Builds have the everyday commands Vercel's have**: tar, find, unzip, openssl and others. And npm and pip can
  install a dependency from a Git address.

## 0.6.4

- **Forkrail Cloud shows how busy your server is.** Its CPU, memory and disk are next to it there and follow
  it every two seconds, while someone of your team looks at the page. The server gives out those numbers for
  the whole machine and nothing else, and its dashboard doesn't have to wake up for it.

On AWS, and on a server that isn't connected to Cloud, nothing changes.

## 0.6.3

- **A connected server gets its apps built.** Forkrail Cloud builds every version anyway, for its copy, and
  the server now takes that build instead of making its own. A server of 1 or 2 GB can run apps that it
  hasn't the memory to build, and its other apps keep the processor meanwhile. Apps with parts compiled for
  one kind of processor (most Python apps, programs in Go and Rust), and those with env vars of the server's
  own, are built on the server as before.
- **An upgrade shows its last step as done.** In a server's dashboard, "Your dashboard" went on turning after
  an upgrade that had finished.

On AWS, and on a server that isn't connected to Cloud, nothing changes.

## 0.6.2

- **Forkrail Cloud's Logs show what your app prints on your own server.** The lines stay on the server. When
  someone of your team opens a project's logs on Cloud, Cloud asks the server for the lines and outgoing
  calls of that project and shows them with the request they belong to. Before, they were only in the
  server's own dashboard. Cloud can ask for the projects it put there and for no others.

On AWS, and on a server that isn't connected to Cloud, nothing changes.

## 0.6.1

- **A server with an IPv6 address answers there too.** Forkrail listened on IPv4 alone, so a server that
  asked Forkrail Cloud from its IPv6 address was shown as connected, but no visitor reached it. Ports 80 and
  443 are open on both now, and `forkrail server connect` asks from the IPv4 address first.
- **A project with settings of its own runs on a connected server.** One that had a memory size or a number
  of requests at once set on Forkrail Cloud was refused by the server, and stayed on Cloud. The server now
  takes what applies to it and leaves out the rest.

On AWS nothing changes.

## 0.6.0

- **A server can be connected to Forkrail Cloud.** Cloud then stands in front of the projects you choose:
  visitors reach the place of Cloud's nearest to them, which sends them on to your server, and when the
  server is full or doesn't answer, a copy of the project on Cloud answers them. `forkrail server connect
  CODE` connects it, `sudo forkrail server disconnect` ends it at any time. It's optional: a server that
  isn't connected never speaks to Cloud, and works as before. Cloud opens this step by step, so your team
  may not see it there yet. [docs/server.md](docs/server.md) says what connecting means for the server.
- **Builds with many static files are faster**: compressing them takes a fraction of the time. A site of
  39 MB in 236 files took 5 seconds to build instead of 75.
- A build that's canceled while it's being published stops there, and leaves nothing behind.

On AWS an upgrade brings the last two.

## 0.5.1

A small release, mostly for forkrail on a server of your own.

- **An app's disk that fills up says so in time.** When less than a tenth of it is left, the owners get a
  notification and an email, and once more when it's full. The project's page has a button that makes the
  disk larger, as far as the server has room. The app starts again within seconds, and its files stay.
- **SSH on another port is safe from forkrail.** On a server without a domain, a preview could be given a
  port that you had moved SSH to. That preview never opened, and after a restart forkrail could have taken
  the port first and kept you out. A port that another program listens on is now left to it, and
  `forkrail server doctor` says when two want the same one.
- An older Postgres pack that nothing uses any more is deleted from the server's disk.
- After `forkrail logout`, a command says that the terminal isn't signed in, and where it was, instead of
  only showing an AWS error. `forkrail login` on its own signs in to the same dashboard again.
- `forkrail install server` with `--region` or `--profile`, which are for AWS, says so.

On AWS only the command line changes.

## 0.5.0

**forkrail on a server of your own.** Next to the AWS version, forkrail now runs on one Linux server from
any provider: Ubuntu 24.04 or Debian 12 and newer, on Intel, AMD or ARM. It needs no AWS account, no Docker
and no other service. `forkrail install` now asks first where forkrail should run, on a server or in your
AWS account. For a server it asks for the address, signs in with your SSH key or a password, checks whether
the machine can run forkrail, and sets it up in about 2 minutes. Or run this on the server itself:

    curl -fsSL https://forkrail.com/server | sudo sh

- **What you know works the same**: deploys, previews, rollbacks, GitHub, logs, web analytics, cron,
  queues, workflows, WebSockets, files, Edge Config, databases, drains, the firewall, protected
  deployments and coding agents. Apps made for Vercel run as they are.
- **With or without a domain.** Without one, apps are at ports of the server's address, over HTTPS. Add
  a domain whenever you like, and they get names under it.
- **Postgres on the server**, made with your first database, and **a disk for each project** that wants
  to keep files, SQLite for one.
- **Programs that always run**, such as a queue's worker or a bot: `daemons` in `vercel.json`.
- **Every app is in a locked box of its own**, and takes memory and processor time only while somebody
  visits it. Forkrail itself needs about 50 MB.
- **Busy times.** An app with more visitors than the server has time for answers them in turn. Give it a
  second address where it also runs, on any host, and the visitors who would wait are answered from there.
- **Backups** every night to any S3-compatible storage, encrypted before they leave the server. One
  command brings everything back, on a new server too.
- **Upgrades** keep visitors waiting for a moment instead of turning them away. A release that doesn't start
  is undone by itself, and `forkrail upgrade --back` returns to the one before.
- **Moving to another server** takes one command: `forkrail server move`.
- `forkrail server doctor` says what's wrong with the server and what to do about it.

[docs/server.md](docs/server.md) has all of it. An app is on one server; for more than one, or for many
regions, there's the AWS version.

**On AWS** this is a small release. It needs CLI 0.4.0 or later wherever forkrail is used with AWS
credentials, and coming from 0.3.0 your apps don't need a new deployment.
- A connection that never asks for anything ends after 20 seconds, and an HTTP/2 connection with nothing
  under way after 5 minutes.
- Requests with Node's own `fetch` over one HTTP/2 connection no longer fail now and then after 40 answers.

## 0.4.1

A small fix on top of 0.4.0. Like 0.4.0, it needs CLI 0.4.0 or later wherever forkrail is used with
AWS credentials, and coming from 0.3.0 your apps don't need a new deployment.

- `forkrail logs -n` shows at most 5,000 rows, and says so when asked for more. Up to 10,000 were
  allowed before, but anything over about 5,200 failed every time with "the log store didn't answer".
  For more, ask for one stretch of time after another with `--since` and `--until`.

## 0.4.0

**Before you upgrade.** This release needs CLI 0.4.0 wherever forkrail is used with AWS credentials:
an older one says so and stops, since it would build a project without its build settings. Coming
from 0.3.0, your apps don't need a new deployment. Coming from an older release, deploy each app once
more, as 0.3.0 asks.

**Usage and costs.** The Usage page is new, and shows everything your AWS account pays for forkrail.
- The month's total is split into what grows with use and what's fixed, with the fixed price of a
  month. The Projects page shows the same split.
- Costs that weren't shown before are: what functions send, traffic between regions, the CDN, queues
  and workflows, stored files and their requests, and the platform's own background work.
- Hover over function duration or invocations to see what Concurrent compute saved. It counts only
  requests that a function answered.
- The breakdown goes by item, project or day, each item has a page of its own, and the account's own
  AWS bill is there to compare with.
- Prices are right in every region forkrail installs in. Paris, Stockholm, Seoul and Osaka were
  partly counted as free.

**New project.**
- Drop a folder or a zip in the browser to deploy it. A site without an `index.html` asks which page
  opens first.
- Start from a template.
- Importing a repository finds the app's folder and its framework, and lets you pick another folder.
  In a terminal: `forkrail git folders`.

**Build settings.** A project can have its own build command, install command and output directory,
under Settings > Build or with `forkrail project NAME --build-command ...`. `vercel.json` still wins.
Builds of a whole workspace keep their cache from one build to the next.

**AI agents.**
- A failed deployment has **Fix with AI**: a prompt with the error and the log's last lines, to copy
  or to open in Claude Code, Cursor, Claude or ChatGPT. Secrets are hidden.
- Settings > Agents & CLI shows how to add `forkrail mcp` to each coding agent.
- Claude and ChatGPT can connect to your own install's address. You sign in and approve each app, it
  acts with a member's rights at most, and you can disconnect it at any time. What an app changes is
  in the audit log.
- `forkrail mcp` redeploys a production deployment only when production was asked for.
- `forkrail login` and an agent's `login` ask for your dashboard's address the first time. Before, they
  went to Forkrail Cloud when no address was given. Nothing here needs an account with us.

**Fixes.**
- Pages no longer log an error in the browser when they load slowly.
- Deleting a Next.js deployment from the dashboard, or by the retention policy, now also deletes its
  stored prerendered pages. `forkrail sweep` clears the ones that earlier releases left behind.
- Going back to 0.4.0 from a later release, a change to a firewall keeps what the later one added.
- Spend limits count traffic at the prices of the router's own region. Before, they counted what goes
  out to visitors at US and Europe prices everywhere, and traffic between two regions at half its
  price or less. If your install is in Asia, Australia, South America, the Middle East or Africa, its
  counted spend goes up. What AWS charges you doesn't change.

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
- `forkrail sweep` also clears the router and image settings left by deleted Next.js deployments.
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
