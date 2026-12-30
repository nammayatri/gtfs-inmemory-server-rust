#!/usr/bin/env python3
"""Print the version system-control-centre runs for a service, and the code commit in it.

The GIMS job uses this for codeFrom=running: a data release must not carry new
GIMS code, so it builds the commit that is running now. GIMS versions are
<nandi data commit>-<gims commit> (nandi's GTFS data image, then this repo), with
a v<hex> suffix when SCC had used the name before. A release made by hand in SCC
may be named after the GIMS commit alone (b4117e, 30 Dec 2026); that is read too.

  SCC_URL, SCC_USER and SCC_PASS in the environment (the CI user).
  python3 scripts/jenkins/running_version.py --app-group GIMS --service BECKN_GTFS_INMEMORY_DATA_SERVER

Prints "VERSION=<running version>" and "CODE_COMMIT=<gims commit>"; exits 1, with
nothing on stdout, when SCC cannot tell or the version is not of that form. No
password is printed.
"""

import argparse
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import scc_release  # noqa: E402

VERSION = re.compile(r"^(?:[0-9a-f]{6,40}-)?([0-9a-f]{6,40})(?:v[0-9a-f]*)?$")


def code_commit(version: str):
    m = VERSION.match(version)
    return m.group(1) if m else None


def main(argv=None, environ=None) -> int:
    environ = os.environ if environ is None else environ
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--app-group", required=True)
    ap.add_argument("--service", required=True)
    args = ap.parse_args(argv)
    base = environ.get("SCC_URL", "").strip().rstrip("/")
    user, password = environ.get("SCC_USER", "").strip(), environ.get("SCC_PASS", "")
    if not (base and user and password):
        print("set SCC_URL, SCC_USER and SCC_PASS", file=sys.stderr)
        return 1
    scc = scc_release.CiUser(base, user, password)
    try:
        scc.login()
        version = scc.running_version(args.app_group, args.service, 30)
    except scc_release.SccError as e:
        print(f"system-control-centre: {e}", file=sys.stderr)
        return 1
    finally:
        scc.logout()
    if not version:
        print(f"system-control-centre does not know a running version of {args.service}", file=sys.stderr)
        return 1
    commit = code_commit(version)
    if not commit:
        print(f"running version {version!r} is not [<data commit>-]<gims commit>: give codeFrom a commit instead",
              file=sys.stderr)
        return 1
    print(f"VERSION={version}")
    print(f"CODE_COMMIT={commit}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
