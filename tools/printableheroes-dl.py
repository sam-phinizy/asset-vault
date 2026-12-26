#!/usr/bin/env python3
"""
Printable Heroes polite archival CLI.

- Detects your unlocked tier via /api/user/getusertier
- Saves full metadata + tags to catalog.json and catalog.csv
- Tracks downloaded files in manifest.json so re-runs only fetch new items
- Throttles requests politely (--delay, default 2.5s) and backs off on 429/5xx
"""
from __future__ import annotations
import argparse
import csv
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone
from pathlib import Path

API_BASE = "https://api.printableheroes.com"
UA = "Mozilla/5.0 (compatible; printableheroes-dl/1.0)"


def slugify(text: str) -> str:
    s = re.sub(r"[^a-zA-Z0-9]+", "_", (text or "").strip()).strip("_")
    return s[:80] or "unnamed"


def load_token(cli_token: str | None) -> str:
    if cli_token:
        return cli_token.strip().removeprefix("Bearer ").removeprefix("Bearer%20").strip()
    env = os.environ.get("PH_TOKEN", "").strip()
    if env:
        return env.removeprefix("Bearer ").removeprefix("Bearer%20").strip()
    path = Path.home() / ".printableheroes-token"
    if path.exists():
        return path.read_text().strip().removeprefix("Bearer ").removeprefix("Bearer%20").strip()
    raise SystemExit("No token found. Pass --token, set PH_TOKEN, or write ~/.printableheroes-token")


def http_get(url: str, token: str, timeout: int = 60, max_retries: int = 4) -> bytes:
    headers = {"Authorization": f"Bearer {token}", "User-Agent": UA}
    delay = 5.0
    for attempt in range(max_retries):
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read()
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 504) and attempt < max_retries - 1:
                wait = float(e.headers.get("Retry-After") or delay)
                print(f"  HTTP {e.code}, backing off {wait:.1f}s...", flush=True)
                time.sleep(wait)
                delay *= 2
                continue
            raise
        except Exception as e:
            if attempt < max_retries - 1:
                print(f"  Network error ({e}), retrying in {delay:.1f}s...", flush=True)
                time.sleep(delay)
                delay *= 2
                continue
            raise
    raise RuntimeError(f"Failed after {max_retries} attempts: {url}")


def write_catalog_files(dest: Path, minis: list[dict]) -> None:
    (dest / "catalog.json").write_text(json.dumps(minis, indent=2), encoding="utf-8")
    csv_path = dest / "catalog.csv"
    with csv_path.open("w", newline="", encoding="utf-8") as f:
        w = csv.writer(f)
        w.writerow([
            "id", "name", "super_type", "sub_type", "cr", "size",
            "min_tier", "tags", "environments", "description", "variant_count",
        ])
        for m in minis:
            mt = m.get("MiniType") or {}
            tags = ";".join(t.get("Name", "") for t in (m.get("Tags") or []) if t.get("Name"))
            envs = ";".join(e.get("Name", "") for e in (m.get("Environments") or []) if e.get("Name"))
            w.writerow([
                m.get("Id"), m.get("Name", ""), mt.get("SuperType", ""), mt.get("SubType", ""),
                m.get("ChallengeRating", ""), m.get("Size", ""), m.get("MinTier", ""),
                tags, envs, (m.get("Description") or "").replace("\n", " "),
                len(m.get("MiniVariants") or []),
            ])


def load_manifest(path: Path) -> dict:
    if path.exists():
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            pass
    return {"downloaded": {}, "updated_at": ""}


def save_manifest(path: Path, manifest: dict) -> None:
    manifest["updated_at"] = datetime.now(timezone.utc).isoformat()
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    tmp.replace(path)


def main() -> None:
    ap = argparse.ArgumentParser(description="Politely archive Printable Heroes minis + tags")
    ap.add_argument("--dest", default=".", help="Output directory")
    ap.add_argument("--token", default=None, help="JWT Bearer token (or PH_TOKEN / ~/.printableheroes-token)")
    ap.add_argument("--delay", type=float, default=2.5, help="Seconds to sleep between requests (default: 2.5)")
    ap.add_argument("--supertype", action="append", default=[], help="Filter by SuperType (repeatable)")
    ap.add_argument("--limit", type=int, default=0, help="Max number of minis to process (0 = all)")
    ap.add_argument("--max-tier", type=int, default=-1, help="Override detected user tier")
    ap.add_argument("--all-tiers", action="store_true", help="Download all tiers <= your tier (default: highest unlocked only)")
    ap.add_argument("--no-extract", action="store_true", help="Keep .zip files without extracting PNG/VTT tokens")
    ap.add_argument("--list-only", action="store_true", help="Only fetch catalog.json/catalog.csv, no file downloads")
    args = ap.parse_args()

    token = load_token(args.token)
    dest = Path(args.dest).expanduser().resolve()
    dest.mkdir(parents=True, exist_ok=True)
    manifest_path = dest / "manifest.json"
    manifest = load_manifest(manifest_path)

    user_tier = int(http_get(f"{API_BASE}/api/user/getusertier", token).decode().strip())
    effective_tier = user_tier if args.max_tier < 0 else min(user_tier, args.max_tier)
    print(f"Detected account tier: {user_tier} (fetching up to tier {effective_tier})", flush=True)

    raw_minis = http_get(f"{API_BASE}/api/minis/getall", token)
    minis = json.loads(raw_minis.decode("utf-8"))
    write_catalog_files(dest, minis)
    print(f"Saved catalog.json and catalog.csv ({len(minis)} minis)", flush=True)

    if args.list_only:
        return

    wanted_types = {t.lower() for t in args.supertype}
    targets = []
    for m in minis:
        st = ((m.get("MiniType") or {}).get("SuperType") or "Other")
        if wanted_types and st.lower() not in wanted_types:
            continue
        targets.append(m)
    if args.limit > 0:
        targets = targets[: args.limit]

    print(f"Processing {len(targets)} minis with --delay {args.delay}s...", flush=True)
    dl_count = 0
    skip_count = 0

    for idx, m in enumerate(targets, 1):
        mid = m["Id"]
        name = m.get("Name", f"mini_{mid}")
        super_type = ((m.get("MiniType") or {}).get("SuperType") or "Other")
        mini_dir = dest / slugify(super_type) / f"{mid:04d}_{slugify(name)}"

        # Skip querying if we already completed this mini at this tier (unless --all-tiers)
        mkey = str(mid)
        prev = manifest["downloaded"].get(mkey)
        if prev and prev.get("version") == m.get("Version") and prev.get("tier_fetched", -1) >= effective_tier and not args.all_tiers:
            skip_count += 1
            continue

        time.sleep(args.delay)
        try:
            files_map = json.loads(
                http_get(f"{API_BASE}/api/minifiles/get?miniId={mid}", token).decode("utf-8")
            )
        except Exception as e:
            print(f"[{idx}/{len(targets)}] FAIL listing {mid} ({name}): {e}", flush=True)
            continue

        avail_tiers = sorted(
            [int(k) for k in files_map.keys() if k.isdigit() and int(k) <= effective_tier and files_map[k]]
        )
        if not avail_tiers:
            manifest["downloaded"][mkey] = {
                "name": name, "super_type": super_type, "version": m.get("Version"),
                "tier_fetched": effective_tier, "files": [], "note": "no files <= tier",
            }
            save_manifest(manifest_path, manifest)
            continue

        chosen_tiers = avail_tiers if args.all_tiers else [avail_tiers[-1]]
        mini_dir.mkdir(parents=True, exist_ok=True)
        meta_file = mini_dir / "metadata.json"
        meta_file.write_text(json.dumps({
            "id": mid,
            "name": name,
            "superType": super_type,
            "subType": (m.get("MiniType") or {}).get("SubType", ""),
            "challengeRating": m.get("ChallengeRating"),
            "size": m.get("Size"),
            "tags": [t.get("Name") for t in (m.get("Tags") or []) if t.get("Name")],
            "environments": [e.get("Name") for e in (m.get("Environments") or []) if e.get("Name")],
            "description": m.get("Description", ""),
            "tiersDownloaded": chosen_tiers,
        }, indent=2), encoding="utf-8")

        fetched_files = []
        for t in chosen_tiers:
            for finfo in files_map.get(str(t), []):
                fname = finfo.get("FileName", "")
                if not fname:
                    continue
                out_path = mini_dir / fname
                if out_path.exists() and out_path.stat().st_size > 0:
                    fetched_files.append(fname)
                    continue
                time.sleep(args.delay)
                dl_url = f"{API_BASE}/files?tier={t}&mini_id={mid}&file_name={urllib.parse.quote(fname)}"
                try:
                    data = http_get(dl_url, token, timeout=180)
                    out_path.write_bytes(data)
                    fetched_files.append(fname)
                    dl_count += 1
                    print(f"[{idx}/{len(targets)}] OK t{t} {name} -> {fname} ({len(data)} B)", flush=True)
                    if not args.no_extract and fname.lower().endswith(".zip"):
                        extract_dir = mini_dir / out_path.stem
                        try:
                            with zipfile.ZipFile(out_path, "r") as zf:
                                zf.extractall(extract_dir)
                        except Exception as ze:
                            print(f"  WARN extract {fname}: {ze}", flush=True)
                except Exception as e:
                    print(f"[{idx}/{len(targets)}] FAIL t{t} {name} -> {fname}: {e}", flush=True)

        manifest["downloaded"][mkey] = {
            "name": name,
            "super_type": super_type,
            "sub_type": (m.get("MiniType") or {}).get("SubType", ""),
            "tags": [t.get("Name") for t in (m.get("Tags") or []) if t.get("Name")],
            "version": m.get("Version"),
            "tier_fetched": effective_tier,
            "tiers": chosen_tiers,
            "files": fetched_files,
            "downloaded_at": datetime.now(timezone.utc).isoformat(),
        }
        save_manifest(manifest_path, manifest)

    print(f"Finished: downloaded={dl_count} files, skipped_unchanged={skip_count} minis", flush=True)


if __name__ == "__main__":
    main()
