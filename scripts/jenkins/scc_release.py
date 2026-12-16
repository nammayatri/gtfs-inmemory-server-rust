#!/usr/bin/env python3
"""Copy of nandi's scripts/jenkins/scc_release.py: keep the two the same.

Create a Nandi release in system-control-centre and wait for its rollout.

The Jenkinsfile uses this once the images are pushed: the GTFS editor's release
(releaseFromEditor) and the Bangalore prod release (sccReleaseBangalore), which
scripts/jenkins/daily-gtfs-release.Jenkinsfile starts every night. It reaches
SCC one of two ways.

The sync key (SCC_API_KEY; SCC's SYNC_CLUSTER_API_KEY, the Jenkins secret-text
credential scc-sync-api-key) - the calls SCC's own cross-cluster sync makes
(system-control-centre backend/src/Products/Autopilot/Sync.hs, SyncWatcher.hs):

  POST {SCC_URL}/releases/create   -> {"status": "SUCCESS", "message": "Tracker created: <id>"}
  GET  {SCC_URL}/releases/<id>     -> the tracker, whose "status" ends COMPLETED or aborted

with the X-Sync-Api-Key header. SCC never lets this key approve a release: it
drops is_approved from the request (Actions/Release.hs, createReleaseH), so the
release waits for someone to approve it in SCC.

A personal access token (SCC_PAT; an scc_pat_... key an SCC account makes
under its MCP keys, the Jenkins secret-text credential scc-release-pat) - SCC's
MCP endpoint, the same release code as the dashboard, as that account:

  POST {SCC_URL}/mcp  tools/call release_create  -> the same answer as /releases/create
  POST {SCC_URL}/mcp  tools/call release_get     -> the tracker

with "Authorization: ApiKey <pat>". A release it creates with is_approved
(--pre-approve) starts without anyone approving it: the account approves it.
The account needs RELEASE_CREATE on the product's app group (and
RELEASE_CREATE_STANDALONE if the service is in a release bundle). A key lives
at most 60 days.

A CI user (SCC_USER and SCC_PASS; the Jenkins username-with-password credential
scc-nandi-ci-prod) - an SCC account made for CI, signed in with POST /auth/login
for the run (its token lasts 24 hours) and signed out at the end:

  POST {SCC_URL}/auth/login
  GET  {SCC_URL}/running-version?product=<app group>&service=<service>
  POST {SCC_URL}/releases/create
  POST {SCC_URL}/releases/<id>/approve      (--pre-approve)
  GET  {SCC_URL}/releases/<id>
  POST {SCC_URL}/auth/logout

It approves as its own account, never expires like a key does, and holds
RELEASE_CREATE/APPROVE/UPDATE on the app groups it was granted only (NANDI,
NANDI_GTFS_RT, NANDI_PROD, GIMS). It wins over SCC_PAT and SCC_API_KEY when its
variables are set. With it the release names its app group (--app-group: the
legacy "product" is read as the app group, and BECKN_NANDI_PROD is in NANDI_PROD,
not BECKN) and its tracker type (--tracker-type BackendScheduler), and nothing is
released when that version is already running.

SCC answers a refused create with "status": "ERROR" (HTTP 200, or an MCP tool
result), so the body decides, not the HTTP status. The create is sent once: a
second attempt after a request SCC may have received would make a second
release. Only a refused connection, which never arrived, is retried. The wait
tolerates SCC being briefly unreachable.

Environment: SCC_URL, and SCC_USER with SCC_PASS, or SCC_PAT, or SCC_API_KEY
(in that order of preference). No password or key is ever printed.

  python3 scripts/jenkins/scc_release.py --service BECKN_NANDI_PROD --env PROD \\
      --version 925cf8 --image 925cf8 --release-tag BKN_..._PROD_0 --note "GTFS editor chennai_bus v203"

Exit 0 once the release is COMPLETED, 1 when it could not be created or ended
any other way.
"""

import argparse
import json
import os
import re
import socket
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Dict, Optional, Tuple

# SCC's ReleaseStatus (backend/src/Products/Autopilot/Types/Release.hs), and the
# ones its SyncWatcher treats as the end of a release
STATUSES = ("CREATED", "INPROGRESS", "COMPLETED", "ABORTED", "USER_ABORTED", "DISCARDED",
            "DISCARDING", "PAUSED", "ABORTING", "REVERTING", "REVERTED", "RESTARTING",
            "GCLT_ABORTED", "LOCKED", "UNLOCKED", "APPLIED")
TERMINAL = ("COMPLETED", "ABORTED", "USER_ABORTED", "GCLT_ABORTED", "DISCARDED", "REVERTED")
# SCC's version is a K8s label: lowercase alphanumerics and '-'
K8S_LABEL = re.compile(r"^[a-z0-9]([-a-z0-9]*[a-z0-9])?$")
CREATED = re.compile(r"^Tracker created:\s*(\S+)\s*$")
# SCC's MCP error code for a missing, expired or revoked key, or a permission
# the account lacks (backend/src/Core/Mcp/Server.hs)
MCP_UNAUTHORIZED = -32001


class SccError(Exception):
    """The release was not created, or did not complete."""


def release_body(args) -> Dict[str, object]:
    if not K8S_LABEL.match(args.version):
        raise ValueError(f"version {args.version!r} is not a K8s label ([a-z0-9-], alphanumeric ends)")
    if not args.image or any(c.isspace() for c in args.image):
        raise ValueError(f"image {args.image!r} is empty or has whitespace")
    # No "cluster": SCC refuses one that differs from the product's config, and
    # the product names its own.
    body = {
        "product": args.app_group or args.product,
        "service": [args.service],
        "env": args.env,
        "mode": "AUTO",
        "priority": 0,
        "release_tag": args.release_tag,
        "new_version": args.version,
        "docker_image": args.image,
        "cronjob_suspend": False,
        "new_service": False,
        "is_approved": bool(args.pre_approve),
        "release_manager": args.release_manager,
        "description": args.note,
        "info": args.note,
        "change_log": args.change_log or args.note,
        "rollout_strategy": [{"rollout": 100, "cooloff": 1, "pods": args.pods}],
    }
    if args.app_group:
        body["appGroup"] = args.app_group
    if args.tracker_type:
        body["trackerType"] = args.tracker_type
    if args.pre_approve:
        # shown as the approver; SCC records the key's account as the creator
        body["approvedBy"] = args.release_manager
    return body


def created_id(status: int, text: str) -> str:
    """The new release's id from SCC's answer to a create."""
    try:
        data = json.loads(text)
    except ValueError:
        data = None
    if status >= 400 or not isinstance(data, dict):
        raise SccError(f"HTTP {status}: {' '.join(text.split())[:300]}")
    message = data.get("message") or ""
    match = CREATED.match(message) if isinstance(message, str) else None
    if data.get("status") != "SUCCESS" or not match:
        raise SccError(f"release not created: {data.get('status')}: {message}")
    return match.group(1)


def tracker_status(status: int, text: str) -> Optional[str]:
    """The tracker's status from a get, or None when SCC did not answer with one."""
    if status >= 400:
        return None
    try:
        data = json.loads(text)
    except ValueError:
        return None
    st = data.get("status") if isinstance(data, dict) else None
    # an error envelope ({"status": "ERROR", "message": ...}) is not a tracker
    return st if st in STATUSES else None


def mcp_answer(status: int, text: str) -> Tuple[int, str]:
    """An MCP tools/call answer as (status, text): the tool's own JSON with 200
    when it ran, else an HTTP-like status and SCC's message."""
    if status >= 400:
        return status, text
    try:
        data = json.loads(text)
    except ValueError:
        return 502, text
    if not isinstance(data, dict):
        return 502, text
    err = data.get("error")
    if isinstance(err, dict):
        code = 401 if err.get("code") == MCP_UNAUTHORIZED else 400
        return code, f"SCC MCP error {err.get('code')}: {err.get('message')}"
    result = data.get("result")
    content = result.get("content") if isinstance(result, dict) else None
    texts = [c.get("text") for c in content or [] if isinstance(c, dict) and isinstance(c.get("text"), str)]
    if not texts:
        return 502, text
    if result.get("isError"):
        return 400, f"SCC MCP tool error: {texts[0]}"
    return 200, texts[0]


def _http(method: str, url: str, headers: Dict[str, str], body: Optional[bytes], timeout: float) -> Tuple[int, str]:
    headers = dict(headers, Accept="application/json")
    if body is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=body, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


class SyncKey:
    """The sync key, over SCC's REST API. Cannot approve."""

    name = "sync key"
    can_approve = False

    def __init__(self, base: str, key: str):
        self.base, self._headers = base, {"X-Sync-Api-Key": key}

    def create(self, body: Dict[str, object], timeout: float) -> Tuple[int, str]:
        return _http("POST", self.base + "/releases/create", self._headers, json.dumps(body).encode("utf-8"), timeout)

    def get(self, release_id: str, timeout: float) -> Tuple[int, str]:
        return _http("GET", f"{self.base}/releases/{release_id}", self._headers, None, timeout)


class Pat:
    """A personal access token, over SCC's MCP endpoint. Approves as its account."""

    name = "personal access token"
    can_approve = True

    def __init__(self, base: str, pat: str):
        self.base, self._headers = base, {"Authorization": "ApiKey " + pat}

    def _tool(self, name: str, arguments: Dict[str, object], timeout: float) -> Tuple[int, str]:
        call = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}
        return mcp_answer(*_http("POST", self.base + "/mcp", self._headers, json.dumps(call).encode("utf-8"), timeout))

    def create(self, body: Dict[str, object], timeout: float) -> Tuple[int, str]:
        return self._tool("release_create", body, timeout)

    def get(self, release_id: str, timeout: float) -> Tuple[int, str]:
        return self._tool("release_get", {"releaseId": release_id}, timeout)


class CiUser:
    """A CI account, over SCC's REST API. Signs in for the run and approves as itself."""

    name = "CI user"
    can_approve = True

    def __init__(self, base: str, email: str, password: str):
        self.base, self.email, self._password, self._token = base, email, password, None

    def _headers(self) -> Dict[str, str]:
        return {"Authorization": "Bearer " + str(self._token)}

    def login(self, timeout: float = 30) -> None:
        body = json.dumps({"email": self.email, "password": self._password}).encode("utf-8")
        status, text = _http("POST", self.base + "/auth/login", {}, body, timeout)
        try:
            token = json.loads(text).get("token") if status < 400 else None
        except (ValueError, AttributeError):
            token = None
        if not token:
            # SCC's own words, never the password
            raise SccError(f"sign-in as {self.email} refused (HTTP {status}): {' '.join(text.split())[:200]}")
        self._token = token

    def logout(self, timeout: float = 15) -> None:
        if not self._token:
            return
        try:
            _http("POST", self.base + "/auth/logout", self._headers(), b"", timeout)
        except (urllib.error.URLError, socket.timeout, TimeoutError, ConnectionError):
            pass  # the token expires by itself
        self._token = None

    def running_version(self, app_group: str, service: str, timeout: float) -> Optional[str]:
        """The version running now, or None when SCC cannot tell (a new service)."""
        query = urllib.parse.urlencode({"product": app_group, "service": service})
        status, text = _http("GET", f"{self.base}/running-version?{query}", self._headers(), None, timeout)
        if status >= 400:
            raise SccError(f"could not read the running version (HTTP {status}): {' '.join(text.split())[:200]}")
        try:
            version = json.loads(text).get("oldVersion")
        except (ValueError, AttributeError):
            version = None
        return version if isinstance(version, str) and version else None

    def create(self, body: Dict[str, object], timeout: float) -> Tuple[int, str]:
        return _http("POST", self.base + "/releases/create", self._headers(), json.dumps(body).encode("utf-8"), timeout)

    def approve(self, release_id: str, approved_by: str, timeout: float) -> None:
        body = json.dumps({"approvedBy": approved_by}).encode("utf-8")
        status, text = _http("POST", f"{self.base}/releases/{release_id}/approve", self._headers(), body, timeout)
        try:
            data = json.loads(text)
        except ValueError:
            data = None
        # a refusal is {"code": ..., "message": ...} or {"status": "ERROR", ...}
        refused = status >= 400 or (isinstance(data, dict) and (data.get("code") or data.get("status") == "ERROR"))
        # SCC honours is_approved on a create made by a signed-in account, so the release
        # is usually approved already and a second approval is refused
        if refused and "already approved" not in text:
            raise SccError(f"release {release_id} was created but not approved (HTTP {status}): {' '.join(text.split())[:200]}")

    def get(self, release_id: str, timeout: float) -> Tuple[int, str]:
        return _http("GET", f"{self.base}/releases/{release_id}", self._headers(), None, timeout)


def create(scc, body: Dict[str, object], timeout: float = 60, sleep=time.sleep) -> str:
    for attempt in (1, 2, 3):
        try:
            return created_id(*scc.create(body, timeout))
        except urllib.error.URLError as e:
            refused = isinstance(e.reason, ConnectionRefusedError)
            if refused and attempt < 3:
                sleep(5)
                continue
            raise SccError(f"could not reach {scc.base}: {e.reason}" + ("" if refused else
                           "; the release may exist - look in system-control-centre before releasing again")) from None
        except (socket.timeout, TimeoutError):
            raise SccError(f"no answer from {scc.base} in {timeout:g}s; the release may exist - "
                           "look in system-control-centre before releasing again") from None
    raise AssertionError("unreachable")


def create_unique(scc, body: Dict[str, object], suffix_on_conflict: bool, timeout: float = 60,
                  sleep=time.sleep, out=print, token=None) -> str:
    """create(), and once more under a new version name when SCC says the name was used.

    SCC keeps every old deployment at zero replicas and refuses a version name it has used
    before ("Deployment with version X already exists"). A refused create made no release, so
    the second attempt cannot double up. The image is untouched: only the K8s label changes.
    """
    try:
        return create(scc, body, timeout, sleep)
    except SccError as e:
        if not suffix_on_conflict or "already exists" not in str(e):
            raise
        suffix = "v" + (token or "%06x" % (int(time.time() * 1000) & 0xFFFFFF))
        renamed = dict(body, new_version=str(body["new_version"]) + suffix)
        if not K8S_LABEL.match(str(renamed["new_version"])):
            raise
        out(f"version {body['new_version']} was used before; releasing as {renamed['new_version']}")
        return create(scc, renamed, timeout, sleep)


def wait(scc, release_id: str, poll_s: float, max_misses: int,
         timeout: float = 30, sleep=time.sleep, out=print) -> None:
    """Poll until the release is terminal; raise SccError unless it COMPLETED."""
    last, misses = None, 0
    while True:
        try:
            status, text = scc.get(release_id, timeout)
            st = tracker_status(status, text)
        except (urllib.error.URLError, socket.timeout, TimeoutError, ConnectionError) as e:
            st, reason = None, getattr(e, "reason", e)
        else:
            reason = "no tracker status in the answer" if status < 400 else f"HTTP {status}: {' '.join(text.split())[:200]}"
        if st is None:
            misses += 1
            out(f"system-control-centre release {release_id}: no status ({reason}), {misses}/{max_misses}")
            if misses >= max_misses:
                raise SccError(f"lost track of release {release_id}: look in system-control-centre")
        else:
            misses = 0
            if st != last:
                out(f"system-control-centre release {release_id}: {st}")
                last = st
            if st == "COMPLETED":
                return
            if st in TERMINAL:
                raise SccError(f"release {release_id} ended {st}")
        sleep(poll_s)


def main(argv=None, environ=None) -> int:
    environ = os.environ if environ is None else environ
    ap = argparse.ArgumentParser(description="Create a Nandi release in system-control-centre and wait for it.")
    ap.add_argument("--product", default="BECKN", help="legacy name of the app group; use --app-group")
    ap.add_argument("--app-group", help="the SCC app group the service is in (NANDI_PROD, GIMS, ...); "
                                        "needed for a service that is not in the product's own group")
    ap.add_argument("--service", required=True)
    ap.add_argument("--env", required=True, choices=["PROD", "UAT"])
    ap.add_argument("--version", required=True, help="new_version: the deployment's K8s label")
    ap.add_argument("--image", required=True, help="the image tag")
    ap.add_argument("--release-tag", required=True)
    ap.add_argument("--note", required=True, help="description, info and change log")
    ap.add_argument("--change-log", help="the change log (default: the note); a GitHub compare link reads best")
    ap.add_argument("--compare-repo", help="owner/repo on GitHub: with the CI user, the change log is its compare link from the "
                                           "running version to this one (unless --change-log is given)")
    ap.add_argument("--release-manager", default="gtfs-editor")
    ap.add_argument("--tracker-type", choices=["BackendService", "BackendScheduler"],
                    help="SCC's tracker type; Nandi and GIMS are BackendScheduler")
    ap.add_argument("--pods", type=int, default=1,
                    help="pods of the new deployment in the one 100%% stage (prod Nandi and GIMS run 4)")
    ap.add_argument("--pre-approve", action="store_true",
                    help="create it approved: needs SCC_USER/SCC_PASS or SCC_PAT (SCC ignores approval from the sync key)")
    ap.add_argument("--suffix-on-conflict", action="store_true",
                    help="when SCC has used this version name before, release as <version>v<hex> instead")
    ap.add_argument("--poll", type=float, default=60, help="seconds between status checks")
    ap.add_argument("--max-misses", type=int, default=15,
                    help="consecutive status checks without an answer before giving up")
    ap.add_argument("--dry-run", action="store_true", help="print the body and send nothing")
    args = ap.parse_args(argv)

    try:
        body = release_body(args)
    except ValueError as e:
        ap.error(str(e))
    if args.pods < 1:
        ap.error("--pods must be at least 1")
    if args.dry_run:
        print(json.dumps(body, indent=2))
        return 0
    base = environ.get("SCC_URL", "").strip().rstrip("/")
    user = environ.get("SCC_USER", "").strip()
    password = environ.get("SCC_PASS", "")
    pat = environ.get("SCC_PAT", "").strip()
    key = environ.get("SCC_API_KEY", "")
    if not base or not ((user and password) or pat or key):
        print("set SCC_URL, and SCC_USER with SCC_PASS, or SCC_PAT, or SCC_API_KEY", file=sys.stderr)
        return 1
    if user and password:
        scc = CiUser(base, user, password)
    elif pat:
        scc = Pat(base, pat)
    else:
        scc = SyncKey(base, key)
    if args.pre_approve and not scc.can_approve:
        # SCC would create it unapproved without saying so, and the wait would
        # sit until someone approves it
        print("--pre-approve needs SCC_USER/SCC_PASS or SCC_PAT: system-control-centre ignores approval from the sync key",
              file=sys.stderr)
        return 1
    try:
        if isinstance(scc, CiUser):
            scc.login()
            if args.app_group:
                running = scc.running_version(args.app_group, args.service, 30)
                if running == args.version:
                    print(f"system-control-centre: {args.service} is already on {args.version}, nothing to release")
                    return 0
                print(f"system-control-centre: {args.service} runs {running or 'nothing known'}, releasing {args.version}",
                      flush=True)
                if args.compare_repo and running and not args.change_log:
                    # the running version may carry a v<n> suffix SCC added to make a unique name
                    body["change_log"] = (f"https://github.com/{args.compare_repo}/compare/"
                                          f"{re.sub(r'v[0-9a-f]*$', '', running)}...{re.sub(r'v[0-9a-f]*$', '', args.version)}")
        release_id = create_unique(scc, body, args.suffix_on_conflict, out=lambda m: print(m, flush=True))
        print(f"SCC_RELEASE_ID={release_id}")
        if isinstance(scc, CiUser) and args.pre_approve:
            scc.approve(release_id, scc.email, 30)
        print(f"system-control-centre release {release_id} created with the {scc.name}"
              + (", approved" if args.pre_approve else " - approve it there"), flush=True)
        wait(scc, release_id, args.poll, args.max_misses,
             out=lambda m: print(m, flush=True))
    except SccError as e:
        print(f"system-control-centre: {e}", file=sys.stderr)
        return 1
    finally:
        if isinstance(scc, CiUser):
            scc.logout()
    print(f"system-control-centre release {release_id}: COMPLETED")
    return 0


if __name__ == "__main__":
    sys.exit(main())
