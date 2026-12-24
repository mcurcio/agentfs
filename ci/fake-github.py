#!/usr/bin/env python3
"""A fake GitHub for ci/e2e-bridge.sh: the REST calls agentfs-bridge makes
and git's smart HTTP, over HTTPS, with the parts of GitHub's behaviour the
bridge's rules rest on (docs/bridge.md):

- every REST answer carries an ETag (of its body and the caller's token)
  and a Date; a GET whose If-None-Match matches is a 304;
- Check Runs are immutable (no PATCH route), each in its App's suite of
  its head commit, its `started_at` set here when it is made;
- a pull request is closed and merged once its head is an ancestor of its
  base branch, as GitHub marks a request merged by a push;
- a token is checked on every call against the token file, re-read each
  time, so a rotation needs only the file rewritten.

The test drives it through /_fake/ (no token): pull requests, reviews, and
reads of what the bridge posted. Nothing here is GitHub's code; it answers
only what the bridge asks.

  fake-github.py --port P --cert C --key K --repos DIR --token-file F
"""

import argparse
import base64
import datetime
import hashlib
import json
import os
import ssl
import subprocess
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOCK = threading.Lock()
STATE = {
    # slug -> {"id", "bot"}
    "apps": {},
    # "owner/name" -> {number -> pull}
    "pulls": {},
    # "owner/name" -> {number -> [review]}
    "reviews": {},
    # "owner/name" -> [suite {"id", "head_sha", "app"}]
    "suites": {},
    # "owner/name" -> [run]
    "runs": {},
    # "owner/name" -> {number -> [comment]}
    "comments": {},
    "next_id": 1000,
    # One count per answer kind, for the test.
    "answers": {},
}
ARGS = None


def next_id():
    STATE["next_id"] += 1
    return STATE["next_id"]


def now_rfc3339():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def git(repo, *args):
    path = os.path.join(ARGS.repos, repo + ".git")
    return subprocess.run(
        ["git", "--git-dir", path, *args], check=True, capture_output=True, text=True
    ).stdout.strip()


def ref_sha(repo, ref):
    try:
        return git(repo, "rev-parse", "--verify", "--quiet", ref + "^{commit}")
    except subprocess.CalledProcessError:
        return None


def pull_json(repo, pull):
    """A pull request as GitHub's REST API shows it, its state read now."""
    base_sha = ref_sha(repo, "refs/heads/" + pull["base"])
    merged = False
    if base_sha and pull["state"] == "open":
        try:
            git(repo, "merge-base", "--is-ancestor", pull["head_sha"], base_sha)
            merged = True
        except subprocess.CalledProcessError:
            pass
    if merged:
        pull["state"] = "closed"
        pull["merged"] = True
    return {
        "number": pull["number"],
        "state": pull["state"],
        "merged": pull.get("merged", False),
        "user": {"id": pull["author"], "type": "User"},
        "head": {"sha": pull["head_sha"], "ref": pull["head_ref"]},
        "base": {"ref": pull["base"]},
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("fake-github: %s\n" % (fmt % args))

    # -- answers ---------------------------------------------------------

    def answer(self, status, body=None, etag_token=None):
        data = b"" if body is None else json.dumps(body).encode()
        # send_response adds the Date header the bridge reads its skew from.
        headers = {}
        if body is not None and self.command == "GET":
            etag = '"%s"' % hashlib.sha256(data + (etag_token or "").encode()).hexdigest()
            headers["ETag"] = etag
            if self.headers.get("If-None-Match") == etag:
                status, data = 304, b""
        kind = str(status)
        STATE["answers"][kind] = STATE["answers"].get(kind, 0) + 1
        self.send_response(status)
        for k, v in headers.items():
            self.send_header(k, v)
        if data:
            self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return json.loads(self.rfile.read(n) or b"{}")

    def token(self):
        with open(ARGS.token_file) as f:
            return f.read().strip()

    def authorized(self):
        auth = self.headers.get("Authorization", "")
        if auth.startswith("Bearer ") or auth.startswith("token "):
            return auth.split(" ", 1)[1].strip() == self.token()
        if auth.startswith("Basic "):
            user_pass = base64.b64decode(auth[6:]).decode(errors="replace")
            return user_pass.split(":", 1)[-1] == self.token()
        return False

    # -- routing ---------------------------------------------------------

    def do_GET(self):
        self.route()

    def do_POST(self):
        self.route()

    def route(self):
        url = urllib.parse.urlsplit(self.path)
        path = urllib.parse.unquote(url.path)
        query = dict(urllib.parse.parse_qsl(url.query))
        with LOCK:
            if path.startswith("/_fake/"):
                return self.control(path[len("/_fake/"):].split("/"), query)
        if path.startswith("/api/v3/"):
            if not self.authorized():
                return self.answer(401, {"message": "Bad credentials"})
            with LOCK:
                return self.api(path[len("/api/v3/"):].split("/"), query)
        if ".git/" in path:
            if not self.authorized():
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Basic realm="fake-github"')
                self.send_header("Content-Length", "0")
                self.end_headers()
                return None
            return self.git_http(path, url.query)
        return self.answer(404, {"message": "Not Found"})

    # -- the REST API ----------------------------------------------------

    def page(self, items, query):
        per = int(query.get("per_page", 30))
        n = int(query.get("page", 1))
        return items[(n - 1) * per : n * per]

    def api(self, parts, query):
        token = self.token()
        get = self.command == "GET"
        if get and parts[0] == "apps" and len(parts) == 2:
            app = STATE["apps"].get(parts[1])
            if not app:
                return self.answer(404, {"message": "Not Found"})
            return self.answer(200, {"id": app["id"], "slug": parts[1]}, token)
        if get and parts[0] == "users" and len(parts) == 2 and parts[1].endswith("[bot]"):
            app = STATE["apps"].get(parts[1][: -len("[bot]")])
            if not app:
                return self.answer(404, {"message": "Not Found"})
            return self.answer(200, {"id": app["bot"], "type": "Bot"}, token)
        if parts[0] != "repos" or len(parts) < 4:
            return self.answer(404, {"message": "Not Found"})
        repo = parts[1] + "/" + parts[2]
        rest = parts[3:]
        pulls = STATE["pulls"].setdefault(repo, {})
        if get and rest == ["pulls"]:
            found = [pull_json(repo, p) for p in pulls.values()]
            found = [p for p in found if p["state"] == query.get("state", "open")]
            if "base" in query:
                found = [p for p in found if p["base"]["ref"] == query["base"]]
            return self.answer(200, self.page(found, query), token)
        if get and len(rest) == 2 and rest[0] == "pulls":
            pull = pulls.get(int(rest[1]))
            if not pull:
                return self.answer(404, {"message": "Not Found"})
            return self.answer(200, pull_json(repo, pull), token)
        if get and len(rest) == 3 and rest[0] == "pulls" and rest[2] == "reviews":
            reviews = STATE["reviews"].setdefault(repo, {}).get(int(rest[1]), [])
            return self.answer(200, self.page(reviews, query), token)
        if get and len(rest) == 3 and rest[0] == "commits" and rest[2] == "check-suites":
            suites = [
                {"id": s["id"], "head_sha": s["head_sha"], "app": {"id": s["app"]}}
                for s in STATE["suites"].setdefault(repo, [])
                if s["head_sha"] == rest[1]
                and ("app_id" not in query or str(s["app"]) == query["app_id"])
            ]
            return self.answer(
                200, {"total_count": len(suites), "check_suites": self.page(suites, query)}, token
            )
        if get and len(rest) == 3 and rest[0] == "check-suites" and rest[2] == "check-runs":
            runs = [
                r
                for r in STATE["runs"].setdefault(repo, [])
                if str(r["check_suite"]["id"]) == rest[1]
                and ("check_name" not in query or r["name"] == query["check_name"])
            ]
            return self.answer(
                200, {"total_count": len(runs), "check_runs": self.page(runs, query)}, token
            )
        if not get and rest == ["check-runs"]:
            return self.post_run(repo, self.body())
        if not get and len(rest) == 3 and rest[0] == "issues" and rest[2] == "comments":
            comment = {"id": next_id(), "body": self.body().get("body", ""), "created_at": now_rfc3339()}
            STATE["comments"].setdefault(repo, {}).setdefault(int(rest[1]), []).append(comment)
            return self.answer(201, comment)
        if get and len(rest) == 4 and rest[:3] == ["git", "ref", "heads"]:
            sha = ref_sha(repo, "refs/heads/" + rest[3])
            if not sha:
                return self.answer(404, {"message": "Not Found"})
            return self.answer(
                200, {"ref": "refs/heads/" + rest[3], "object": {"sha": sha, "type": "commit"}}, token
            )
        return self.answer(404, {"message": "Not Found"})

    def post_run(self, repo, run):
        """A Check Run made completed, in the caller's App's suite of its head.
        The token names the App: the fake has one App, the first made."""
        if not STATE["apps"]:
            return self.answer(403, {"message": "no App"})
        app = next(iter(STATE["apps"].values()))["id"]
        suites = STATE["suites"].setdefault(repo, [])
        suite = next((s for s in suites if s["head_sha"] == run["head_sha"] and s["app"] == app), None)
        if suite is None:
            suite = {"id": next_id(), "head_sha": run["head_sha"], "app": app}
            suites.append(suite)
        same = [
            r
            for r in STATE["runs"].setdefault(repo, [])
            if r["check_suite"]["id"] == suite["id"] and r["name"] == run.get("name")
        ]
        if len(same) >= 1000:
            return self.answer(422, {"message": "too many check runs"})
        made = {
            "id": next_id(),
            "name": run.get("name"),
            "head_sha": run["head_sha"],
            "status": run.get("status", "queued"),
            "conclusion": run.get("conclusion"),
            "external_id": run.get("external_id", ""),
            "started_at": now_rfc3339(),
            "completed_at": now_rfc3339() if run.get("status") == "completed" else None,
            "output": run.get("output", {}),
            "app": {"id": app},
            "check_suite": {"id": suite["id"]},
        }
        STATE["runs"][repo].append(made)
        return self.answer(201, made)

    # -- the test's controls ----------------------------------------------

    def control(self, parts, query):
        if parts == ["app"] and self.command == "POST":
            b = self.body()
            STATE["apps"][b["slug"]] = {"id": b["id"], "bot": b["bot"]}
            return self.answer(201, b)
        if parts == ["repo"] and self.command == "POST":
            b = self.body()
            path = os.path.join(ARGS.repos, b["repo"] + ".git")
            if not os.path.isdir(path):
                subprocess.run(["git", "init", "--bare", "-q", "-b", "main", path], check=True)
                git(b["repo"], "config", "http.receivepack", "true")
            return self.answer(201, b)
        if parts == ["pulls"] and self.command == "POST":
            b = self.body()
            repo = b["repo"]
            pulls = STATE["pulls"].setdefault(repo, {})
            number = len(pulls) + 1
            sha = ref_sha(repo, "refs/heads/" + b["head"])
            if not sha:
                return self.answer(422, {"message": "no head branch"})
            git(repo, "update-ref", "refs/pull/%d/head" % number, sha)
            pulls[number] = {
                "number": number,
                "state": "open",
                "author": b["author"],
                "head_sha": sha,
                "head_ref": b["head"],
                "base": b["base"],
            }
            return self.answer(201, {"number": number, "head": sha})
        if len(parts) == 3 and parts[0] == "pulls" and self.command == "POST":
            # /_fake/pulls/N/sync|close|base?repo=
            repo = query["repo"]
            pull = STATE["pulls"][repo][int(parts[1])]
            if parts[2] == "sync":
                pull["head_sha"] = ref_sha(repo, "refs/heads/" + pull["head_ref"])
                git(repo, "update-ref", "refs/pull/%d/head" % pull["number"], pull["head_sha"])
            elif parts[2] == "close":
                pull["state"] = "closed"
            elif parts[2] == "base":
                pull["base"] = self.body()["base"]
            return self.answer(200, pull)
        if parts == ["reviews"] and self.command == "POST":
            b = self.body()
            repo = b["repo"]
            pull = STATE["pulls"][repo][b["number"]]
            review = {
                "id": next_id(),
                "user": {"id": b["user"], "type": b.get("type", "User")},
                "state": b.get("state", "APPROVED"),
                "commit_id": b.get("commit_id") or pull["head_sha"],
                "submitted_at": now_rfc3339(),
                "performed_via_github_app": {"id": 1} if b.get("via_app") else None,
            }
            STATE["reviews"].setdefault(repo, {}).setdefault(b["number"], []).append(review)
            return self.answer(201, review)
        if parts == ["comments"]:
            repo = query["repo"]
            return self.answer(200, STATE["comments"].get(repo, {}).get(int(query["number"]), []))
        if parts == ["runs"]:
            repo = query["repo"]
            runs = [r for r in STATE["runs"].get(repo, []) if r["head_sha"] == query["sha"]]
            return self.answer(200, runs)
        if parts == ["pull"]:
            repo = query["repo"]
            return self.answer(200, pull_json(repo, STATE["pulls"][repo][int(query["number"])]))
        if parts == ["answers"]:
            return self.answer(200, STATE["answers"])
        return self.answer(404, {"message": "no such control"})

    # -- git's smart HTTP ------------------------------------------------

    def request_body(self):
        """The request's body: by Content-Length, or chunked, as git sends
        a push over http.postBuffer (1 MiB)."""
        if "chunked" not in self.headers.get("Transfer-Encoding", "").lower():
            n = int(self.headers.get("Content-Length") or 0)
            return self.rfile.read(n) if n else b""
        chunks = []
        while True:
            size = int(self.rfile.readline().split(b";")[0].strip(), 16)
            if size == 0:
                while self.rfile.readline() not in (b"\r\n", b"\n", b""):
                    pass
                return b"".join(chunks)
            chunks.append(self.rfile.read(size))
            self.rfile.readline()

    def git_http(self, path, query):
        data = self.request_body()
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "GIT_PROJECT_ROOT": ARGS.repos,
            "GIT_HTTP_EXPORT_ALL": "1",
            "PATH_INFO": path,
            "QUERY_STRING": query,
            "REQUEST_METHOD": self.command,
            "CONTENT_TYPE": self.headers.get("Content-Type", ""),
            "CONTENT_LENGTH": str(len(data)),
            "REMOTE_USER": "x-access-token",
            "REMOTE_ADDR": self.client_address[0],
            "HTTP_GIT_PROTOCOL": self.headers.get("Git-Protocol", ""),
        }
        if self.headers.get("Content-Encoding"):
            env["HTTP_CONTENT_ENCODING"] = self.headers["Content-Encoding"]
        out = subprocess.run(
            ["git", "http-backend"], input=data, env=env, capture_output=True, check=False
        ).stdout
        head, _, body = out.partition(b"\r\n\r\n")
        status = 200
        headers = []
        for line in head.decode(errors="replace").split("\r\n"):
            if not line:
                continue
            k, _, v = line.partition(":")
            if k.lower() == "status":
                status = int(v.strip().split()[0])
            else:
                headers.append((k, v.strip()))
        self.send_response(status)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        return None


def main():
    global ARGS
    p = argparse.ArgumentParser()
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--cert", required=True)
    p.add_argument("--key", required=True)
    p.add_argument("--repos", required=True)
    p.add_argument("--token-file", required=True)
    ARGS = p.parse_args()
    os.makedirs(ARGS.repos, exist_ok=True)
    server = ThreadingHTTPServer(("0.0.0.0", ARGS.port), Handler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(ARGS.cert, ARGS.key)
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
