"""Small CLI: add sites and sync against the SQLite store."""

from __future__ import annotations

import argparse
import asyncio
import json
import os

from .store import Store
from .sync import sync_all, sync_site


def main() -> int:
    parser = argparse.ArgumentParser(prog="castellan")
    parser.add_argument("--db", default=os.environ.get("CASTELLAN_DB", "castellan.db"))
    sub = parser.add_subparsers(dest="cmd", required=True)

    add = sub.add_parser("add-site")
    add.add_argument("--name", required=True)
    add.add_argument("--url", required=True)
    add.add_argument("--token-env", required=True)

    syncp = sub.add_parser("sync")
    syncp.add_argument("--site")

    sub.add_parser("sites")
    args = parser.parse_args()
    store = Store(args.db)

    if args.cmd == "add-site":
        site = store.add_site(args.name, args.url.rstrip("/"), args.token_env)
        print(json.dumps({"id": site["id"], "name": site["name"]}, indent=2))
        return 0
    if args.cmd == "sites":
        print(json.dumps(store.list_sites(), indent=2, default=str))
        return 0
    if args.cmd == "sync":
        if args.site:
            result = asyncio.run(sync_site(store, args.site))
            print(json.dumps(result, indent=2, default=str))
        else:
            results = asyncio.run(sync_all(store))
            print(json.dumps(results, indent=2, default=str))
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
