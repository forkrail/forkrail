<p align="center">
  <a href="https://forkrail.com">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/images/logo-white.svg">
      <img src="docs/images/logo-black.svg" alt="forkrail" width="72" height="72">
    </picture>
  </a>
</p>

<h1 align="center">forkrail</h1>

<p align="center">
  Open source Vercel and Netlify alternative that runs on your own AWS account or VPS
</p>

<p align="center">
  <a href="https://github.com/forkrail/forkrail/releases/latest"><img src="https://img.shields.io/github/v/release/forkrail/forkrail?style=flat-square&label=release&color=18181b" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-18181b?style=flat-square" alt="Apache 2.0 licence"></a>
  <img src="https://img.shields.io/badge/macOS%20%C2%B7%20Linux%20%C2%B7%20Windows-18181b?style=flat-square" alt="macOS, Linux and Windows">
  <img src="https://img.shields.io/badge/built%20with-Rust-18181b?style=flat-square&logo=rust" alt="Built with Rust">
  <a href="https://github.com/forkrail/forkrail/stargazers"><img src="https://img.shields.io/github/stars/forkrail/forkrail?style=flat-square&color=18181b" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="https://forkrail.com"><b>Website</b></a>
  &nbsp;·&nbsp;
  <a href="https://forkrail.com/docs/open-source"><b>Docs</b></a>
  &nbsp;·&nbsp;
  <a href="#quickstart"><b>Quickstart</b></a>
  &nbsp;·&nbsp;
  <a href="https://forkrail.com/download/mac"><b>Download for Mac</b></a>
  &nbsp;·&nbsp;
  <a href="https://github.com/forkrail/dashboard"><b>Dashboard source</b></a>
</p>

<br>

<p align="center">
  <img src="docs/images/projects.webp" alt="The forkrail dashboard: a team's projects with their latest deployments, traffic and this month's usage" width="100%">
</p>

## Why forkrail

Hosting platforms made deploying a web app a `git push`. forkrail gives you that same workflow on infrastructure you own. One command sets it up, and from then on it works the way you'd expect: connect a GitHub repository, push, open the preview link, promote it to production, roll back if something looks wrong.

Your apps, files, logs and data stay with you. forkrail costs nothing and adds nothing to what your server or AWS costs, and there are no limits on projects, deployments or teammates. Projects that already run on Vercel move over as they are: forkrail reads `vercel.json` and the framework's own Vercel output.

You choose where it runs. The dashboard, the CLI and the way you deploy are the same on both:

| | On your own server (VPS) | In your AWS account |
|---|---|---|
| **Needs** | One Linux server from any provider, with Ubuntu 24.04 or Debian 12 and newer. No AWS account and no Docker. | An AWS account and a domain on Cloudflare |
| **Setup** | About 2 minutes, with or without a domain | About 15 minutes |
| **Costs** | The server's price, whatever it does | About $55 a month for the fixed parts, then what your apps use |
| **Many visitors at once** | As many as the server has time for, then a line or a second address of yours | AWS Lambda starts more functions |
| **Databases** | Postgres on the server, or any other | Neon, Supabase and others, or any you run |
| **Regions** | Where the server is | Any region of AWS, or several with automatic failover |

## Features

| | |
|---|---|
| **Git deploys** | Every push builds on your server or in your AWS account. Every branch gets its own preview URL, posted as a comment on the pull request. |
| **Instant rollbacks** | Every deployment is kept. Promote any of them, or roll production back, in about five seconds. |
| **The frameworks you use** | Next.js, SvelteKit, Astro, Nuxt, TanStack Start, React Router, Remix, Vite and static sites. FastAPI, Django, Flask, Express, Hono, Go and Rust APIs. |
| **Fast cold starts** | Node APIs ship only the npm files they read, and production deployments get a code cache made at deploy, so a cold start loads and compiles less. |
| **Concurrent compute** | On AWS, one function instance serves many requests at once, so ten requests in flight are billed as one function, not ten. |
| **WebSockets** | Functions take WebSocket connections as on Vercel: `ws`, Socket.IO, Hono, `upgradeWebSocket()` and FastAPI work unchanged. |
| **Domains** | Add a domain and its certificate is issued and renewed for you. Redirects, wildcards and per-branch domains. |
| **Logs** | Every request with everything your app printed for it. Search, filter and follow it live. |
| **Observability** | Errors, durations and cold starts per route, the outside APIs your apps call, and how the cache is doing. |
| **Web Analytics** | Cookieless page views and custom events. Apps that already use `@vercel/analytics` need no change. |
| **Drains** | Send a project's logs or Web Analytics events to your own HTTPS endpoint within seconds, in Vercel's drain format and signed the same way, so existing receivers work unchanged. |
| **Firewall** | Custom rules, rate limits, bot challenges, IP blocks and an attack mode. New projects start with rules that stop scans for secrets and server files. Vercel firewall rules import as they are. |
| **Files and Edge Config** | File storage on your server or your own S3 for apps that use `@vercel/blob`, and feature flags read from memory with `@vercel/edge-config`. Both packages work unchanged. |
| **Databases** | On a server, Postgres is built in. On both, Postgres, Redis and SQLite made in your own Neon, Supabase, Prisma, Upstash or Turso account, or any database you already run. Connect one and a project gets the env vars Vercel's integrations write. |
| **Spend limits** | On AWS, one monthly budget for the team and one per project. Owners hear at 50%, 75% and 100%, and a project at its limit pauses until you resume it. |
| **Backups and moving** | A server backs itself up every night, encrypted, to any S3-compatible storage, and one command moves everything to another server. |
| **Upgrades** | Upgrade from the dashboard or with `forkrail upgrade` while your apps keep serving, and go back with one click. Only releases signed with forkrail's key are taken. |
| **Queues and workflows** | Vercel Queues and the Workflow SDK run as they are, with the messages and runs kept on your side. The dashboard shows each one, and can send a message again or cancel a run. |
| **Coding agents and chat apps** | `forkrail mcp` for Claude Code, Codex, Cursor and others, and an address on your own install for Claude and ChatGPT. A failed build comes with a prompt an agent can fix it from. |
| **Everything else** | Cron jobs from `vercel.json`, encrypted environment variables per environment and branch, password-protected previews, and GitHub sign-in for your team. |

## Quickstart

### 1. Install the CLI

```bash
curl -fsSL https://forkrail.com/install | sh
```

On Windows, in PowerShell:

```powershell
irm https://forkrail.com/install.ps1 | iex
```

On a Mac you can [download the app](https://forkrail.com/download/mac) instead. It runs the same installer in a window of its own.

### 2. Set forkrail up

```bash
forkrail install
```

It asks where forkrail should run: on a server of your own, or in your AWS account.

**On a server (VPS)** you need its address and your SSH login, on Ubuntu 24.04 or Debian 12 and newer. It takes about 2 minutes, and a domain is optional. Or run this on the server itself:

```bash
curl -fsSL https://forkrail.com/server | sudo sh
```

[docs/server.md](docs/server.md) has the rest about servers.

**In your AWS account** you need:

- an AWS account, signed in as an administrator (the installer opens AWS's sign-in page for you);
- a domain whose DNS is on Cloudflare (the free plan is enough);
- a GitHub account.

The installer asks everything up front, checks the account before it changes anything, then sets everything up in about 15 minutes. If a step fails it says why, and running it again carries on from that step. [docs/install.md](docs/install.md) has every detail.

To upgrade later, press **Upgrade** in the dashboard (Settings > Updates), or update the CLI and run `forkrail upgrade` ([docs/install.md](docs/install.md#upgrading)).

### 3. Deploy

Open your dashboard (on a server, the installer ends with its link; on AWS it's at `https://dashboard.<your-domain>`), click **New project** and pick a repository. From then on every push deploys.

Or deploy from a terminal:

```bash
forkrail login https://dashboard.example.com   # once: your dashboard's address

cd my-app
forkrail                    # a preview:  https://my-app-1a2b3c4d.example.com
forkrail --prod             # production: https://my-app.example.com
forkrail rollback my-app    # back to the previous production deployment
```

As with `vercel`, no command means deploy: `forkrail` is `forkrail deploy`, and `forkrail ~/code/other-app` deploys that folder.

[docs/deploying.md](docs/deploying.md) covers domains, environment variables, logs, cron jobs, queues and workflows, the firewall and spend limits.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/images/deployments.webp" alt="A project's deployments"><p align="center"><sub>Deployments, previews and rollbacks</sub></p></td>
    <td width="50%"><img src="docs/images/logs.webp" alt="Request logs"><p align="center"><sub>Request logs, live</sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/observability.webp" alt="Observability"><p align="center"><sub>Observability</sub></p></td>
    <td width="50%"><img src="docs/images/firewall.webp" alt="Firewall"><p align="center"><sub>Firewall and attack mode</sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/usage.webp" alt="Usage"><p align="center"><sub>Usage, item by item</sub></p></td>
    <td width="50%"><img src="docs/images/spend.webp" alt="Spend limits"><p align="center"><sub>Spend limits</sub></p></td>
  </tr>
</table>

## How it works

In your AWS account:

```mermaid
flowchart LR
  visitors([Visitors]) --> r1[Router]
  visitors -.-> r2[Router in another region<br/>optional]
  r1 <-->|HTTP/2 tunnel| f1[Your functions<br/>on Lambda]
  r2 <-->|HTTP/2 tunnel| f2[Your functions<br/>on Lambda]
  r1 --> s3[(Static files<br/>S3, private)]
  r1 --> ch[(Logs and analytics<br/>ClickHouse)]
  push([git push]) --> builder[Builder] --> f1
  dash[Dashboard] --> control[Control] --> f1
```

- **Routers** are a single Rust program on small Graviton instances: one to start with, and more regions behind AWS Global Accelerator if you add them. They terminate TLS, issue certificates, apply each project's routing rules, cache responses, run the firewall and write the request logs.
- **Functions** are your app, packaged as AWS Lambda functions. Each deployment is its own Lambda version, so rollbacks are instant and idle deployments cost nothing. A worker connects back to its router over HTTP/2 and takes requests over that link, which is how one worker serves many requests at once.
- **Builds** run in a builder function in your account, with the same Linux, Node and Python your functions run on.
- **The dashboard** is itself a forkrail project. Changes it makes (promote, roll back, settings) go through a control function that checks who asked.
- **Logs and analytics** go to ClickHouse on one small instance, and are exported to S3 every 10 minutes.

On a server of your own, the same router, the store, the build queue and the logs are a few small programs on that one machine, about 50 MB of memory together. The dashboard is an app on it like yours:

- **Each app** runs in a locked box of its own, made by systemd and the kernel, with no Docker. It wakes when somebody visits and takes no processor time when nobody does.
- **Files, settings and queues** are in SQLite and folders on the server, in place of S3 and the other AWS services.
- **Builds** wait in a queue, and as many run at once as the server has room for, at a lower priority than your apps.
- **Postgres, disks for files and programs that always run** are there for the apps that want them.

[docs/server.md](docs/server.md) explains all of it.

## What it costs

The software is free and open source. On a server you pay for the server and nothing else. In your AWS account, the parts that are always on (the router, the log server, disks and addresses) cost about $55 a month. Routers in more regions add to that. Everything else is usage at AWS's own prices, and the dashboard shows it item by item. Spend limits keep it within the budget you set.

## What's in this repository

This is all of forkrail except the dashboard, which is [forkrail/dashboard](https://github.com/forkrail/dashboard).

| Folder | What it is |
|---|---|
| `crates/cli` | The `forkrail` command, and the library the control function and the builder share with it: installing, building, deploying, domains, projects. The CloudFormation templates and runtime files it installs are built into it. |
| `crates/router` | The routers: TLS and certificates, routing, the cache, the firewall, request logs, and scheduling requests onto functions. |
| `crates/runtime` | What runs in each function or box: it connects to a router and serves your Node.js, Next.js or Python app. |
| `crates/control` | The control function, which makes the changes the dashboard asks for (promote, roll back, redeploy, settings) with the CLI's code. |
| `crates/builder` | The builder function, which builds one deployment per run. |
| `crates/server`, `crates/local`, `crates/logs` | On a server, what AWS does otherwise: the store, the queues, the build queue, backups and the logs. |
| `crates/helper` | The one part of a server install that runs as root: it makes the boxes apps and builds run in. |
| `crates/guard` | Spend protection's second check: pauses a project whose budget AWS's own numbers show is used up. |
| `crates/common` | Types and helpers the others share. |
| `deploy/install` | The CloudFormation templates `forkrail install` applies, and the routers' boot scripts. |
| `deploy/aws` | Scripts for building a release and running an install by hand. |
| `deploy/server` | The installer for a server, and the languages and tools its apps and builds use. |
| `deploy/release` | Publishing releases, and the install scripts (`install.sh`, `install.ps1`). |
| `deploy/macos` | The Mac app. |
| `packages/analytics` | `@forkrail/analytics`, Web Analytics for apps on forkrail. |
| `test-apps` | Small apps in each supported framework and language, used to test deploys. |
| `tools` | Checks that run against a router: tenant isolation, routing compared with Vercel, and a memory-size tuner for functions. |
| `docs` | Installing ([install.md](docs/install.md)), on a server of your own ([server.md](docs/server.md)), and deploying ([deploying.md](docs/deploying.md)). |

## Build from source

With a current stable Rust:

```bash
cargo build --release -p forkrail-cli    # target/release/forkrail
cargo test --workspace
```

A CLI built this way installs the published release of its own version (the one in `crates/cli/Cargo.toml`) and checks it against the SHA-256 published beside it. To install your own changes to the routers, functions or dashboard, make a release folder with `deploy/aws/bundle.sh DIR` and run `forkrail install --release DIR`. The script's header lists what it needs.

## Contributing

Issues and pull requests are welcome. For anything bigger than a fix, please open an issue first so we can agree on the approach before you write the code.

- Run `cargo test --workspace` before you send a pull request.
- The code isn't formatted with rustfmt. Match the style of the file you're editing, and please don't reformat whole files.
- Keep each pull request to one change, and say in its description how you tested it.

## Security

Please report security problems privately, not in a public issue: see [SECURITY.md](SECURITY.md).

## Licence

forkrail is open source under the [Apache License 2.0](LICENSE). [NOTICE](NOTICE) and [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) list the open-source code it's built with and their licences. The forkrail name and logo aren't covered by the licence.
