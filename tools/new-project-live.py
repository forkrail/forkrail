#!/usr/bin/env python3
"""New project's uploads and Build and Output Settings on a running install: that only the
dashboard may upload from a browser, that S3 takes the one zip it was signed for, and that builds
use the settings.

    python3 tools/new-project-live.py write DIR     the test site
    python3 tools/new-project-live.py check DIR     every check, one line each (--only a,b for some)
    python3 tools/new-project-live.py forget DIR    deletes the test projects

--domain is the install's apps domain (`example.com` for `my-app.example.com`), --dashboard its
dashboard's address, --prefix what the test projects' names start with, --cli the forkrail command
(`forkrail --aws`), --repo a repository the install's GitHub App reaches (without it, `folders` is
left out). Uploads and roles are asked of the control function itself, with the AWS credentials the
`aws` command finds. Only projects with the prefix are ever changed or deleted. Needs Python 3.9,
the aws CLI and no packages.
"""

import argparse
import hashlib
import http.client
import importlib.util
import io
import json
import os
import sys
import urllib.parse
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))


def tool(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), os.path.join(HERE, f"{name}.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


jobs = tool("jobs-live")
Checks, eventually, mark = jobs.Checks, jobs.eventually, jobs.mark

# Its own build writes `public`; run with a name, it writes that name to `out/site`.
SITE = {
    "package.json": json.dumps({"private": True, "scripts": {"build": "node make.mjs"}}, indent=2),
    "make.mjs": """import { mkdirSync, writeFileSync } from 'node:fs';
const name = process.argv[2];
const dir = name ? 'out/site' : 'public';
mkdirSync(dir, { recursive: true });
writeFileSync(`${dir}/index.html`, `<!doctype html><title>t</title><p>made by ${name ?? 'its own build'}</p>`);
""",
}


class Live(jobs.Live):
    def __init__(self, args):
        super().__init__(args)
        self.dashboard, self.repo = args.dashboard.rstrip("/"), args.repo
        self.site, self.sent = f"{args.prefix}site", f"{args.prefix}sent"

    def page(self, name):
        return self.http(self.host(name), "/")[1].decode(errors="replace")

    def deploy(self, folder):
        """Deploys to production, and answers its build log."""
        _, out, err = self.cli("deploy", folder, "--project", self.site, "--prod", "--logs")
        return out + err


def ask(url, method, headers, body=None):
    u = urllib.parse.urlsplit(url)
    conn = http.client.HTTPSConnection(u.netloc, timeout=60, context=jobs.TLS)
    try:
        conn.request(method, f"{u.path}?{u.query}", body=body, headers=headers)
        r = conn.getresponse()
        return r.status, {k.lower(): v for k, v in r.getheaders()}, r.read()
    finally:
        conn.close()


def zipped(files):
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for path, text in files.items():
            z.writestr(path, text)
    return out.getvalue()


# ── the checks ────────────────────────────────────────────────────────────────────────────────


def cors(live, checks):
    if live.server:
        return  # the dashboard sends to its own address there
    account = live.aws("sts", "get-caller-identity")["Account"]
    rules = live.aws("s3api", "get-bucket-cors", "--bucket", f"forkrail-artifacts-{account}").get("CORSRules", [])
    own = [r for r in rules if r.get("ID") == "dashboard-uploads"]
    checks.ok("cors: the bucket has the dashboard's rule, once", len(own) == 1, f"{len(rules)} rules in all")
    if own:
        checks.ok("cors: PUT from the dashboard's own address, nothing else", (own[0]["AllowedOrigins"], own[0]["AllowedMethods"]) == ([live.dashboard], ["PUT"]), json.dumps(own[0])[:200])


def upload(live, checks):
    m = mark()
    files = {"index.html": f"<!doctype html><p>sent {m}</p>", "about.html": "<p>about</p>"}
    body = zipped(files)
    sha = hashlib.sha256(body).hexdigest()
    made = live.control("project_new", "member", project=live.sent)
    checks.ok("upload: a member makes an empty project", made.get("ok") or "exists" in str(made), str(made)[:160])
    place = live.control("upload_url", "member", project=live.sent, sha256=sha, bytes=len(body)).get("result") or {}
    # The length is the browser's own to say, as it is http.client's here.
    url, headers = place.get("url"), {k: v for k, v in place.get("headers") or [] if k.lower() != "content-length"}
    if not checks.ok("upload: control signs an address for the zip", bool(url), str(list(place))[:160]):
        return
    # On a server it's a path of the dashboard's own address.
    checks.ok("upload: at the dashboard's own address", url.startswith("/") == live.server, url.split("?")[0][:120])
    url = urllib.parse.urljoin(live.dashboard, url)
    # As a browser asks before it sends from a page.
    asks = {"Access-Control-Request-Method": "PUT", "Access-Control-Request-Headers": ",".join(sorted(k.lower() for k in headers))}
    if not live.server:  # where nothing is asked: it's the page's own site
        status, got, _ = ask(url, "OPTIONS", {"Origin": live.dashboard, **asks})
        checks.ok("upload: a browser on the dashboard may send it", status == 200 and got.get("access-control-allow-origin") == live.dashboard, str(status))
    status, got, _ = ask(url, "OPTIONS", {"Origin": "https://example.org", **asks})
    checks.ok("upload: a browser on another site may not", status >= 400 and "access-control-allow-origin" not in got, str(status))
    for what, other in (("another of the same length", body[:-1] + bytes([body[-1] ^ 1])), ("a longer one", body + b"0")):
        status, _, _ = ask(url, "PUT", headers, other)
        checks.ok(f"upload: {what} is refused", status in (400, 403), str(status))
    status, _, said = ask(url, "PUT", {**headers, "Origin": live.dashboard}, body)
    if not checks.ok("upload: the zip it was signed for is taken", status == 200, f"{status} {said[:120]!r}"):
        return
    source = {"sha256": sha, "files": len(files), "bytes": sum(len(t) for t in files.values())}
    no = live.control("deploy", "developer", project=live.sent, production=True, upload=source)
    checks.ok("upload: a developer can't put it in production", not no.get("ok"), str(no.get("error"))[:120])
    yes = live.control("deploy", "member", project=live.sent, production=True, upload=source)
    checks.ok("upload: a member's deploy starts", yes.get("ok"), str(yes)[:160])
    checks.ok("upload: and it's live", eventually(lambda: m in live.page(live.sent), 240, 3))


def settings(live, checks):
    site = os.path.join(live.dir, "site")
    live.deploy(site)
    checks.ok("settings: without any, its own build runs", eventually(lambda: "made by its own build" in live.page(live.site)))
    no = live.control("settings", "developer", project=live.site, build_command="node make.mjs no")
    checks.ok("settings: a developer can't change them", not no.get("ok"), str(no.get("error"))[:120])
    bad = live.control("settings", "member", project=live.site, output_directory="../up")
    checks.ok("settings: a folder outside the project is refused", not bad.get("ok"), str(bad.get("error"))[:120])

    m = mark()
    live.cli("project", live.site, "--build-command", f"node make.mjs {m}", "--output-directory", "out/site", "--install-command", "")
    log = live.deploy(site)
    checks.ok("settings: the CLI's are what the next build runs", eventually(lambda: f"made by {m}" in live.page(live.site)))
    checks.ok("settings: the build's log says so", "from the project's settings" in log)

    n = mark()
    set_ = live.control("settings", "member", project=live.site, build_command=f"node make.mjs {n}")
    live.deploy(site)
    checks.ok("settings: so are the dashboard's", set_.get("ok") and eventually(lambda: f"made by {n}" in live.page(live.site)), str(set_)[:120])

    file = os.path.join(site, "vercel.json")
    with open(file, "w") as f:
        json.dump({"buildCommand": "node make.mjs file"}, f)
    try:
        log = live.deploy(site)
    finally:
        os.remove(file)
    checks.ok("settings: vercel.json wins over them", eventually(lambda: "made by file" in live.page(live.site)) and "wins over" in log)

    live.cli("project", live.site, "--build-command", "default", "--output-directory", "default", "--install-command", "default")
    live.deploy(site)
    checks.ok("settings: cleared, its own build runs again", eventually(lambda: "made by its own build" in live.page(live.site)))


def folders(live, checks):
    if not live.repo:
        print("     no --repo: left out")
        return
    out = live.cli("git", "folders", live.repo)[1]
    checks.ok("folders: a repository's folders are listed", bool(out.strip()), out.strip()[:200])
    no = live.control("git_folders", "viewer", repo=live.repo)
    checks.ok("folders: not for a viewer", not no.get("ok"), str(no.get("error"))[:120])


CHECKS = {f.__name__: f for f in (cors, upload, settings, folders)}


def write(folder):
    for path, text in SITE.items():
        path = os.path.join(folder, "site", path)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text)
    # The other kits' `Live` reads one; this kit's sites are public.
    with open(os.path.join(folder, "key"), "w") as f:
        f.write("none")


def forget(live):
    checks = Checks()
    for name in (live.site, live.sent):
        r = live.control("project_delete", "owner", project=name)
        checks.ok(f"forget: {name} is deleted", r.get("ok"), "" if r.get("ok") else str(r)[:200])
    return jobs.result(checks)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("what", choices=["write", "check", "forget"])
    p.add_argument("dir")
    p.add_argument("--domain", default="")
    p.add_argument("--dashboard", default="")
    p.add_argument("--prefix", default="new-")
    p.add_argument("--cli", default="forkrail --aws")
    p.add_argument("--aws", default="aws")
    p.add_argument("--repo", default="")
    p.add_argument("--only", default="")
    p.add_argument("--server", action="store_true", help="the install is a server of one's own")
    args = p.parse_args()
    if args.server and args.aws == "aws":
        # Else what looks into the install would ask whichever AWS account this computer is signed in to.
        p.error("--server needs --aws too: a command that runs the AWS CLI with the server's own store as its AWS_ENDPOINT_URL")
    if args.what == "write":
        return write(args.dir)
    if not args.domain:
        p.error("--domain is the install's apps domain")
    if args.what == "check" and not args.dashboard:
        p.error("--dashboard is the dashboard's address (https://dashboard.example.com)")
    live = Live(args)
    if args.what == "forget":
        return forget(live)
    jobs.CHECKS = CHECKS
    only = [n for n in args.only.split(",") if n]
    return jobs.run_checks(live, [n for n in CHECKS if not only or n in only])


if __name__ == "__main__":
    sys.exit(main())
