# Forkrail on a server of your own

One Linux server, no AWS and no Docker: the router, the build queue, the store and the logs are a few
small programs on it, the dashboard comes with them, and each app runs in a locked box of its own.

## Install

On the server:

```bash
curl -fsSL https://forkrail.com/server | sudo sh
```

or from your computer, with the [CLI or the Mac app](install.md#get-the-cli):

```bash
forkrail install
```

A page opens in your browser. Pick **Your own server**, then give its address and the user you sign in as.
The page shows each check and each step, and ends with the button that opens your dashboard. In the
terminal alone, `forkrail install root@203.0.113.7` does the same.

- **It signs in as your own `ssh` does**, with your keys, agent and `~/.ssh/config`. If the server wants a
  password, or a key its passphrase, the page asks for it; it goes to `ssh` and isn't saved.
- **The user is root or may use `sudo`.** If `sudo` wants a password, the page asks for that too.
- **On the server itself**, `forkrail install here` does what the first command does.

Every way checks the server first and changes nothing until the checks pass. `--check` only checks.

It needs:

- Ubuntu 24.04 or newer, or Debian 12 or newer, on an Intel, AMD or ARM processor, 64 bits.
- 1 GB of memory for a few small apps; 2 GB to build larger ones (Next.js). Forkrail itself takes
  about 50 MB, and the memory of apps nobody visits is moved to swap.
- 5 GB of free disk, better 10.
- Ports 80, 443, 4747 and 4748 free, and these open in the firewall in front of it: 80, 443, 4747,
  4748, and without a domain also 5001-5999 and 20000-29999.

The checks also say what kind of machine it is. A laptop or a computer at home or in the office works for
trying forkrail out, but visitors on the internet can't reach it without changes to your network, and its
apps stop when it sleeps. forkrail doesn't run on macOS, in Windows' Linux (WSL) or in a container.

It ends with a link that signs you in to the dashboard. Installed from your computer, it also tries whether
the server's ports answer from there, and says which ones to open when your provider's firewall is in the
way.

## The dashboard

It's at `https://ADDRESS:4747`, and stays there when the server gets a domain.

- **Signing in** needs no account anywhere. `sudo forkrail sign-in` prints a link that works once, for
  15 minutes; in the dashboard you then set a name and a password (Account), or add your GitHub account.
  The same command lets you back in when you've lost both.
- **More people**: Settings > Members gives someone a link of their own.
- **GitHub**: Settings > Git connects it in a few clicks: the server makes a GitHub App of its own, and
  its key never leaves the server. Every push is then built, and other branches get previews.

## Addresses

**Without a domain** each app has a port of the server's address: production from 5001, previews from
20000, always over HTTPS with a certificate from Let's Encrypt for the bare address (one the server made
itself until that's there). Files and Edge Config are at 4748. A port that another program on the server
listens on is left to it.

A server on a home's or an office's network, which Let's Encrypt can't reach, keeps the certificate it
made: a browser warns about it once, and the apps and builds on the server take it as it is.

**With a domain**, the dashboard is at the domain itself (give it to another project in Domains, if you
like) and apps get names under it. It works with any DNS provider, by three records:

| Name | Type | Value |
| --- | --- | --- |
| `apps.example.com` | A | the server's address |
| `*.apps.example.com` | A | the server's address |
| `_acme-challenge.apps.example.com` | NS | `apps.example.com` |

The third lets the server prove to Let's Encrypt that the names are its own, so one certificate covers
every app. Port 53 (TCP and UDP) must be open too: the server answers for that one name there and for
nothing else, and only while it's getting a certificate.

```bash
forkrail install root@203.0.113.7 --domain apps.example.com
```

Apps that are there already move to their new names at once; what their own settings say of their address
(`VERCEL_URL` and the like) follows with each app's next deploy. `--domain none` goes back to ports.

## Every day

From your computer, sign the CLI in once. Then `forkrail` in an app's folder deploys it, as `vercel` does:

```bash
forkrail login https://203.0.113.7:4747   # the dashboard's address
cd my-app && forkrail --prod
```

As root on the server, `forkrail` works without signing in:

```bash
cd my-app && forkrail --prod     # build and deploy
forkrail logs my-app --follow
forkrail stats my-app
forkrail rollback my-app
forkrail routers                 # the server's own processor, memory and disk
```

- **Builds** run each in a box of its own, together with at most half of the memory and only the
  processor time that apps leave. How many run at once goes by the server: one with 2 processors and 4 GB
  of memory, two with 4 and 8 GB, eight with 16 and 32 GB. Another one starts only while the apps leave
  the memory for it, and the others wait in line. `forkrail server builds` shows them, and
  `--at-once 3` sets another number.
- What a project needs beyond Node.js 24 and Python 3.13 (Node.js 22, Python 3.12 or 3.14, Go, Rust, Bun, a
  C compiler) is fetched by the first build that needs it.
- A project's own commands find `tar`, `zip`, `unzip`, `find`, `diff`, `patch`, `openssl` and the like, as on
  Vercel. `git` is there while a project's packages are installed, for those that come from a Git address.
- **An app starts** with its first visitor, who waits for it, and sleeps when nobody visits. It has 45
  seconds until it listens. One that doesn't says why in its log: `forkrail logs my-app --app`. A program
  in Go or Rust has to listen on the port that `PORT` names.
- **Logs** are kept for 30 days, and never take more than 5 GB. `FORKRAIL_LOGS_DAYS` and
  `FORKRAIL_LOGS_GB` in `/etc/forkrail/server-more.env` change that.
- **Your own settings** go into `/etc/forkrail/server-more.env` and `/etc/forkrail/router-more.env`;
  upgrades leave both alone.

## Programs that always run

A queue's worker, a bot, a consumer of a stream: a program that no request starts, and that isn't meant
to end. Name it under `daemons` in `vercel.json`, as [Vercel has them](https://vercel.com/kb/guide/vercel-daemons.md),
beside an app or in a project of its own:

```json
{
  "daemons": {
    "worker": { "command": ["node", "worker.js"] },
    "mailer": {
      "command": ["python", "-m", "celery", "-A", "tasks", "worker"],
      "root": "jobs",
      "instances": 2,
      "resources": { "requests": { "memory": "512Mi" } },
      "terminationGracePeriodSeconds": 60
    }
  }
}
```

- `command` runs in the project (or in its folder `root`) as the project's own build left it: with what it
  installed and compiled, the project's environment variables, and the project's Node.js or Python. No image is built, so
  an `entrypoint` with a Dockerfile does nothing here.
- `instances` is how many copies run, 1 when it isn't said; 0 stops the program with the next deploy.
  `memory` is what one copy may use at most, and the project's own setting when it isn't said.
- Only production runs them, always the deployment that's production: a deploy, a rollback or a
  promotion starts its programs and ends those of the one before.
- To end one, it gets a SIGTERM, and what still runs after `terminationGracePeriodSeconds` (30) is
  killed. New ones start while the old ones finish, so for a moment both may run.
- One that ends starts again, after 1 second, then 2, 4, 8 and so on up to a minute. One that ran for a
  minute counts as well again.
- What they print is in the logs with their name: `forkrail logs my-app --program worker`, or the filter
  Program in the dashboard's Runtime logs.
- Each has a box of its own, as apps have, with a `/tmp` that's empty at each start as the one place it
  can write to, beside the project's disk if it has one. It reaches the internet and the project's databases, and nothing on the internet
  reaches it. Unlike an app, it never sleeps, so its memory is always in use.

## Files that stay

What an app writes into its own folders or `/tmp` is gone with its next start, as on Vercel. For SQLite, uploads
or whatever else it wants to keep in files, give its project a disk:

```bash
forkrail project my-app --disk 10     # 10 GB, at /data in the app
```

or in the dashboard: the project's **Settings, Resources**.

- The folder is `/data`, and the variable `FORKRAIL_DISK` says so where there is one:
  `new Database(process.env.FORKRAIL_DISK + "/app.db")`. All copies of the app have the same one, its
  always-on programs too, and it stays across deploys, rollbacks and restarts.
- The size is the most it can hold. Only what's written takes room on the server, and an app that fills its
  disk fills nobody else's. It can be made larger at any time, never smaller.
- When less than a tenth of it is left, the owners get a notification and an email, and again when it's
  full. The project's page then has a button that makes it larger: the app starts again within seconds,
  and its files stay. Or on the command line: `forkrail project my-app --disk 20`.
- When the server's own disk has no room for that, keep fewer old versions of your projects (**Settings,
  Deployments**), or give the server a larger disk at your provider. Most images take the new size at the
  next restart: `df -h /` shows it.
- Previews don't touch it: they share a disk of their own, of 2 GB at most.
- `--disk off` takes it from the app. The files stay on the server for when it's turned on again, until the
  project is deleted.
- The nightly backup has it, with SQLite databases as they were at one moment, even while the app writes.
  What the previews keep isn't in it.

## Databases

The server has a Postgres of its own, for apps that want one without an account anywhere:

```bash
forkrail db create postgres shop     # on this server
forkrail db connect shop my-app      # DATABASE_URL and the like, for production and previews
```

or in the dashboard: **Storage, Create, This server**. Redeploy the app to use it.

- It's Postgres 18 with [pgvector](https://github.com/pgvector/pgvector) and Postgres's own extensions
  (`CREATE EXTENSION vector`), fetched with the first database. Without one, nothing of it is on the server;
  with one, it takes about 30 MB of memory while nobody asks it anything.
- Each database has a user of its own that can't open the others. The variables have the names that Neon's
  have on Vercel (`DATABASE_URL`, `POSTGRES_URL`, `PGHOST`…), so code that reads those runs as it is.
- Only apps, always-on programs and builds on this server reach it, never the internet. Builds on GitHub's
  machines can't. From your own computer, go through SSH, with the connection string's host changed to
  `localhost` (`forkrail db url shop` prints it):

  ```bash
  ssh -N -L 5432:198.18.0.1:9006 root@203.0.113.7
  ```

- One database gets six of every ten connections at most. Apps that are asleep keep theirs, so when seven of
  ten are in use, the ones that were unused longest are closed.
- The nightly backup has it as it was at one moment.
- Settings of your own go in `/etc/forkrail/postgres-more.conf`, and count from its next start
  (`systemctl restart forkrail-helper` after `systemctl stop forkrail-postgres`).

A Postgres that the server has already isn't touched, and neither has to know of the other. Databases at Neon,
Supabase, Prisma, Upstash and Turso, or anywhere by their connection string, work as they do everywhere.

## More visitors than the server can take

An app that has more visitors than the server has time for first gets more copies, one for each
processor at most (`forkrail project APP --copies`). When all of them are full, the rest go to
[another address where the app runs](#another-address-for-the-extra-visitors), if it has one, or wait in line,
first come first served, so the ones being answered stay fast. Someone whose turn doesn't come within
10 seconds sees "This site is busy. Try again in a moment", and you get a notification, at most every
six hours for each project.

```sh
forkrail project shop --priority high   # production goes before other apps when the processor is short
forkrail project blog --priority low    # and this one after them
forkrail project shop --wait 20         # stand in line for up to 20 seconds; 0 says at once that it's busy
```

Previews always come last. All of this applies within seconds, without a redeploy, and is also in the
dashboard under the project's **Settings → Resources**.

### Another address for the extra visitors

If the same app also runs somewhere else, the visitors it has no time for can go there instead of standing
in line. That can be any host: a second server, Vercel, Netlify. Say its address once:

```sh
forkrail project shop --overflow https://shop.example.com
forkrail project shop --overflow off
```

It's also in the project's **Settings → Resources**. The server asks the address for its first page before
it takes it, so the app has to be there already.

- **The copy is yours.** You deploy it there and keep it up to date, and it reaches the app's database by itself.
  Give it the same environment variables, above all the secret that sign-ins are signed with. Files on
  this server's disk aren't there.
- **Visitors stay at your site's own address.** The server sends their request on and passes the
  answer back, with the addresses and cookies in it made right. What a page from there asks for goes there too.
- **The other host sees your server as the visitor**, so let the server's address through its
  firewall, bot protection and limits per address. Let both through if it has two: a server with
  an IPv6 address uses that one first (for a firewall that takes ranges, its `/64`). The visitor's
  own is in `x-forwarded-for`.
- If it doesn't answer, visitors wait in line here as before, it's tried again after 30 seconds, and you
  get a notification.
- WebSockets, scheduled runs, queues and previews stay on this server.

## Build on GitHub's machines

A small server can leave its builds to GitHub: its processor and memory then only run the apps. Turn
it on in the project's settings under Git, or with `forkrail project my-app --build-on github`, and add the
workflow it shows to the repository as `.github/workflows/forkrail.yml`.

- Each push starts a run at GitHub, which takes that push's build from the server and gives back
  what it made. The log is in the dashboard as always, and nothing of it is at GitHub.
- The workflow holds no secret. GitHub signs a statement of whose repository, branch and commit a run
  is, for your server alone, and the server gives it the builds of exactly those. The build's
  environment variables go to GitHub's machine for the time it takes.
- What GitHub hasn't started within 3 minutes the server builds itself, and so it does with redeploys and
  what you deploy from a terminal.
- GitHub has to reach the server at the dashboard's address with a certificate it trusts: the one the
  server gets from Let's Encrypt.
- GitHub counts the minutes: its own prices apply to private repositories.

## Backups

Any storage that speaks S3 will do: Cloudflare R2, Backblaze B2, Hetzner, Amazon, or a MinIO of your
own. Make a bucket and a key that may read, write and delete in it, then on the server:

```bash
sudo forkrail server backup --to my-bucket --endpoint https://ACCOUNT.r2.cloudflarestorage.com
sudo forkrail server backup           # another one, now
sudo forkrail server backup --list    # which there are, and how the last one went
```

- **The recovery key** is shown once, when you say where backups go. Everything is encrypted with it
  before it leaves the server, so keep it somewhere else: without it nobody can read the backups.
- **One is made each night** at 02:40 UTC while the apps go on. Files that are in the bucket already
  aren't sent again. Those of the last seven days are kept, and one a week for the four weeks before.
- **Once a week the newest is tested**: it's fetched and opened, and `--list` says how that went.
- **In it** are the projects with every version you could go back to, settings, environment variables
  and secrets, domains and certificates, Files, Edge Config, queues, projects' disks, the server's Postgres, and who may sign in.
  Logs, build caches and optimized images aren't.

To bring it back, on a new server or on the same one:

```bash
curl -fsSL https://forkrail.com/server | sudo sh    # on a new one
sudo forkrail server restore --from my-bucket --endpoint https://ACCOUNT.r2.cloudflarestorage.com
```

It asks for the key's secret and the recovery key. Nothing on the server changes until all of the
backup is there and checked, and what was on it before is kept beside it, in
`/var/lib/forkrail/*.before-restore-*`: delete those folders once you don't need them (`forkrail server
doctor` says how much they take). Then point your domain's DNS to the new address. `--domain` gives the apps another domain, `--name` takes an older backup, and `--list`
shows which there are. A server that was brought back starts backups of its own, in another folder of
the bucket.

## Move to another server

On the server you leave, as root, with a new one that your SSH reaches from there:

```bash
ssh -A root@203.0.113.7              # -A lends it your computer's keys
forkrail server move root@203.0.113.8
```

It installs Forkrail on the new server if it isn't there, and copies everything: projects with the
versions you can go back to, settings, secrets, domains with their certificates, files, databases and
projects' disks. That happens while your apps run. Then visitors wait for some seconds while the last
changes are copied, the new server starts, and it's asked for the first pages of a few projects, those
with a domain of their own first. When they answer as they did before, visitors go to the new server,
and the other projects are asked right after: it says if one of them doesn't answer as it did.

- **Until you change DNS**, the old server passes on whoever still comes to it, for 30 days at most. The
  new server's logs and firewall see the visitors' own addresses.
- **If anything goes wrong** on the way, the old server goes on as it was. After the move,
  `forkrail server move --undo` starts its apps there again, as they were when they moved.
- **GitHub** is told to send pushes to the new server, and to the old one again by `--undo`.
- Without a domain, projects keep their ports, at the new server's address.

Both servers need the same type of processor, and the new one twice the room of what's on the old one.

## Connect it to Forkrail Cloud

Forkrail Cloud can stand in front of a server of yours. Your visitors then reach the place of Cloud's
that's nearest to them, which sends them on to your server, and when that's full or down, the copy of the
project on Cloud answers them. It's optional, and a server that isn't connected never speaks to Cloud.

In Forkrail Cloud, open **Settings → Servers** and add a server (Cloud opens this step by step, so your team
may not have the page yet). It gives you a command, which works once and within the hour:

```sh
curl -fsSL https://forkrail.com/server | sudo FORKRAIL_CLOUD=CODE sh   # a new server
sudo forkrail server connect CODE                                      # one that runs Forkrail already
forkrail install server --cloud CODE                                   # from your computer, over SSH
sudo forkrail server disconnect                                        # and back
```

Then choose in a project's settings on Cloud, under **Server**, that its production runs here.

- **What's here stays.** Apps you deployed to the server yourself go on at their own addresses, and Cloud
  sees nothing of them. If one has the name of a Cloud project, an owner of the team is asked before the
  Cloud project takes its place. It then has everything the app had here: its env vars, its database and
  its disk.
- **Visitors come through Cloud**, past the project's firewall and protection there. At the server's own
  address, a project that Cloud put here asks for a sign-in to the server's dashboard, so nobody gets
  around them. The project's protection settings here change that. A project that took the place of an app
  of yours stays open at that app's address, past Cloud's firewall: turn on protection for it here if it
  shouldn't.
- **Port 443 must be open** to the internet, here and in your provider's firewall. The server opens the
  live link to Cloud itself. With both an IPv4 and an IPv6 address, it's the IPv4 one that Cloud uses.
- **A new version comes built.** Cloud builds each one anyway, for its copy, and sends the server that
  build, so a small server needs neither the memory nor the time for it. Two kinds of apps are built here,
  from the source and the env vars that Cloud sends: those with parts that are compiled for one kind of
  processor (most Python apps, programs in Go and Rust), and those with env vars of this server's own, such
  as its database's address. The version before serves until the new one is ready. Previews are built and
  served on Cloud.
- **A visitor stays where they are.** Who has been here before comes back here for as long as the server
  answers, so sign-ins and carts don't break; only new visitors go to the copy when it's full.
- **An order is never run twice.** If the server goes away while it works on something that changes data,
  the visitor gets an error, as Cloud can't know whether it went through. Pages are loaded from the copy.
- **Files and databases on the server aren't on the copy.** An app that needs them there should keep them
  in a database or a file store that both reach, or have its copy turned off in the project's settings.
- **Scheduled jobs run here**, and not while the server is down.
- A page that's kept for a while and renewed (ISR) is renewed here and on the copy separately.

Neither side keeps a password of the other. The server makes its keys itself and sends Cloud the public
halves. Every request from Cloud is signed, for this server alone and for a few minutes, and the server
serves nothing at Cloud's address without it. `sudo forkrail server disconnect` ends all of it at once.

What the apps print stays here, in the server's own logs. When someone of your team opens a project's logs
on Cloud, Cloud asks the server for the lines and outgoing calls of that project and shows them there; it
doesn't keep them. It can ask that only for the projects it put here. With each answer the server says how long it had
the request, so that Logs can tell your app's time from the way to the server and back.

While someone of your team looks at this server on Cloud, their browser asks it every two seconds how busy
it is: how much of its processor, memory and disk is taken, as numbers for the whole server and nothing
else. Cloud doesn't keep those either.

Connected, Cloud can build and run code on the server: what your team deploys to the projects it put
there. It runs as every app here does, in its own box. Cloud can't read your other projects or change the
server's settings, but one that a Cloud project takes the place of is open to that project's code. If the
server has something that your team at Cloud must never reach, connect another server.

## Is all well?

```bash
sudo forkrail server doctor     # --json for a program; ends with 1 when something is wrong
```

It looks at the services, the memory and the swap, the processor, the disk, the way out of an app's
box, certificates, backups, Postgres, the clock, and what keeps a server safe (updates that install
themselves, passwords over SSH), and says what to do about each thing it finds. An owner sees the same
in the dashboard, under **Usage**, next to how much memory and disk each project takes.

The server tells its owners by itself when its disk or an app's own fills up, or a backup fails: in the dashboard's
bell, and by email or a webhook if you set those up (**Settings, Webhooks** and **Account,
Notifications**). Email goes through any SMTP server you have an account at. A webhook goes only to an
HTTPS address on the public internet, never to one inside the server or its network.

## Other firewalls on the server

With `ufw`, open the ports by yourself; Forkrail doesn't change its rules:

```bash
sudo ufw allow 80,443,4747,4748/tcp
sudo ufw allow 53                            # with a domain
sudo ufw allow 5001:5999,20000:29999/tcp     # without one
```

If you move SSH to another port, take one outside 5001-5999 and 20000-29999, such as 2222: without a
domain, those are the apps'. Open it in every firewall first, and try it before you close the old one.

What apps need to reach the internet through `ufw`, or next to Docker, Forkrail lets through itself, and
what an app may reach is still decided by Forkrail's own rules, which come first.

## Upgrade and uninstall

```bash
sudo forkrail upgrade          # the newest release; apps and settings stay
sudo forkrail upgrade --back   # the release from before it
sudo forkrail uninstall        # everything goes, once you've typed the server's name
```

An owner can also upgrade, and go back, in the dashboard: **Settings, Updates**. It looks for a new
release once a day.

- Only a release that carries Forkrail's signature is taken, and nothing changes before it's checked.
- Visitors aren't turned away while the router changes: Linux keeps their connections waiting for
  the new one, for about a second.
- A server keeps the files of the release it runs and of the one before. A new one that can't be set up
  or doesn't start is undone by itself; visitors who come in that moment wait, for up to a minute.
  `--back` does the same later, without a download.
- An upgrade needs 2 GB of free disk, going back next to none.
- Going back changes Forkrail, not your apps: what you deployed or set since stays.

## Security

**Apps are kept apart.** Each app runs in a box: a systemd service with a user, files, network and
limits of its own. It can't see other apps, their files or processes, the server's private network,
the cloud's metadata address or Forkrail's own ports. Builds run in boxes like that too, with the
build's own env vars and nobody else's. All boxes share the server's one Linux kernel, as containers
do: that's right for your own and your team's apps. Code from strangers belongs on a server of its
own.

**Little runs as root.** Only a small helper does, and it knows a short list of jobs. The router,
which faces the internet, the store and the dashboard are ordinary users, and each has a key that
lets it do its own work alone. The router can't read your env vars from the store except to start
the app they're for, and neither it nor the dashboard can change what is served without going through
the part that deploys.

**Secrets are sealed.** Env vars and tokens are encrypted in the store with a key of the server's
own that only the store can read, so a copy of the database shows none of them. Backups are encrypted
before they leave, with the recovery key that only you have.

**Visitors can't use the server up.** One address may have 256 connections open at a time, and all
of them together as many as a quarter of the memory holds. When half of those are taken, addresses
that have many get fewer. A connection that never asks for anything ends after 20 seconds. The
firewall in each project's settings can do much more: rules, rate limits, challenges.

**Upgrades are signed.** The server only takes releases signed with Forkrail's key, and puts the one
before back if the new one doesn't answer.

What's left to you:

- Let the system update itself (`apt install unattended-upgrades`), and restart the server when a
  new kernel asks for it. Apps are back within a minute.
- Sign in to the server with SSH keys, not a password.
- Give people on your team their own sign-in (Settings, Members), and take it away when they leave.
- Let in only the ports Forkrail needs: 80, 443, 53, 4747 and 4748, and 5001 to 5999 and 20000 to
  29999 while you have no domain.

`forkrail server doctor` looks at most of this. `tools/server-proof` holds the attempts to get out of
a box that every release is checked with. Found a hole? [Tell us privately](../SECURITY.md).
