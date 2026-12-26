#!/usr/bin/env python3
"""
Paper Forge (paperforgeminis.com) polite archival CLI.

- Parses the full mini catalog, tags, and attributes from /minis (Next.js flight payload)
- Auto-detects your unlocked Patreon tier from the authenticated header
- Saves full metadata + tags to catalog.json, catalog.csv, and per-mini metadata.json
- Tracks downloaded asset UUIDs in manifest.json so re-runs are incremental & resumable
- Throttles requests politely (--delay, default 2.5s) and backs off on 429/5xx
"""
from __future__ import annotations

import argparse
import csv
import json
import os
import re
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone
from pathlib import Path

BASE_URL = "https://www.paperforgeminis.com"
UA = "Mozilla/5.0 (compatible; paperforge-dl/1.0)"
TIER_ORDER = ["FREE", "COPPER", "IRON", "STEEL", "TITANIUM", "MITHRIL"]
TIER_RANK = {t: i for i, t in enumerate(TIER_ORDER)}


def slugify(text: str) -> str:
    s = re.sub(r"[^a-zA-Z0-9]+", "_", (text or "").strip()).strip("_")
    return s[:80] or "unnamed"


def clean_token(raw: str) -> str:
    s = raw.strip()
    if s.startswith("session="):
        s = s[len("session="):]
    return s.strip().strip('"').strip("'")


def load_token(cli_token: str | None) -> str:
    if cli_token:
        return clean_token(cli_token)
    env = os.environ.get("PF_SESSION", "").strip()
    if env:
        return clean_token(env)
    path = Path.home() / ".paperforge-session"
    if path.exists():
        return clean_token(path.read_text(encoding="utf-8"))
    raise SystemExit("No session token found. Pass --token, set PF_SESSION, or write ~/.paperforge-session")


def http_get_response(
    url: str,
    token: str | None,
    timeout: int = 120,
    max_retries: int = 4,
) -> tuple[bytes, str, dict]:
    headers = {"User-Agent": UA}
    if token:
        headers["Cookie"] = f"session={token}"
    delay = 5.0
    for attempt in range(max_retries):
        req = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                data = resp.read()
                hdrs = {k.lower(): v for k, v in resp.headers.items()}
                return data, resp.geturl(), hdrs
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 504) and attempt < max_retries - 1:
                retry_after = e.headers.get("Retry-After") if e.headers else None
                wait = float(retry_after) if retry_after else delay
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


def parse_minis_payload(html: str) -> tuple[dict, str | None]:
    chunks = re.findall(r'self\.__next_f\.push\(\[1,"((?:\\.|[^"])*)"\]\)', html)
    if not chunks:
        raise RuntimeError("Could not find Next.js flight payload on /minis page")
    combined = "".join(json.loads('"' + c + '"') for c in chunks)

    detected_tier: str | None = None
    m_tier = re.search(
        r'"children":\["(FREE|COPPER|IRON|STEEL|TITANIUM|MITHRIL)"\]',
        combined[:50000],
    )
    if m_tier:
        detected_tier = m_tier.group(1)

    idx = combined.find('{"minis":[')
    if idx < 0:
        raise RuntimeError("Could not locate minis JSON object in flight payload")
    obj, _ = json.JSONDecoder().raw_decode(combined[idx:])
    return obj, detected_tier


def extract_filename(headers: dict, final_url: str, fallback: str) -> str:
    cd = headers.get("content-disposition", "")
    m = re.search(r"filename\*=UTF-8''([^;]+)", cd, flags=re.IGNORECASE)
    if m:
        name = urllib.parse.unquote(m.group(1))
    else:
        m2 = re.search(r'filename="?([^";]+)"?', cd, flags=re.IGNORECASE)
        if m2:
            name = m2.group(1)
        else:
            parsed_path = urllib.parse.urlparse(final_url).path
            base = os.path.basename(urllib.parse.unquote(parsed_path))
            name = base if "." in base else fallback
    # Sanitize path separators
    name = name.replace("/", "_").replace("\\", "_").strip()
    return name or fallback


def build_lookups(obj: dict) -> tuple[dict[str, str], dict[str, tuple[str, str]]]:
    tag_map = {t["id"]: t["name"].strip() for t in obj.get("tags", []) if t.get("id") and t.get("name")}
    opt_map: dict[str, tuple[str, str]] = {}
    for attr in obj.get("attributes", []):
        aname = attr.get("name", "").strip()
        for opt in attr.get("options", []):
            if opt.get("id") and opt.get("name"):
                opt_map[opt["id"]] = (aname, opt["name"].strip())
    return tag_map, opt_map


def enrich_mini(m: dict, tag_map: dict[str, str], opt_map: dict[str, tuple[str, str]]) -> dict:
    tags = [tag_map[tid] for tid in (m.get("tags") or []) if tid in tag_map]
    attrs: dict[str, list[str]] = {}
    for aset in m.get("attributeSets") or []:
        for oid in aset.get("optionsSelected") or []:
            if oid in opt_map:
                aname, oname = opt_map[oid]
                attrs.setdefault(aname, [])
                if oname not in attrs[aname]:
                    attrs[aname].append(oname)
    downloads = [
        {"id": a["id"], "tier": a.get("tier", "FREE")}
        for a in (m.get("assets") or [])
        if a.get("type") == "DOWNLOAD" and a.get("id")
    ]
    return {
        "id": m.get("id"),
        "number": m.get("number"),
        "name": m.get("name", ""),
        "slug": m.get("slug", ""),
        "releaseDate": str(m.get("releaseDate", "")).lstrip("$D"),
        "updatedAt": str(m.get("updatedAt", "")).lstrip("$D"),
        "tags": tags,
        "attributes": attrs,
        "downloads": downloads,
    }


def write_catalog_files(dest: Path, enriched: list[dict]) -> None:
    (dest / "catalog.json").write_text(json.dumps(enriched, indent=2), encoding="utf-8")
    csv_path = dest / "catalog.csv"
    with csv_path.open("w", newline="", encoding="utf-8") as f:
        w = csv.writer(f)
        w.writerow([
            "number", "id", "name", "slug", "release_date", "tags",
            "type", "cr", "size", "source", "alignment", "treasure", "habitat",
            "download_count", "tiers",
        ])
        for m in enriched:
            attrs = m["attributes"]
            tiers = sorted(
                {d["tier"] for d in m["downloads"]},
                key=lambda t: TIER_RANK.get(t, 99),
            )
            w.writerow([
                m.get("number", ""),
                m.get("id", ""),
                m.get("name", ""),
                m.get("slug", ""),
                m.get("releaseDate", ""),
                ";".join(m["tags"]),
                ";".join(attrs.get("Type", [])),
                ";".join(attrs.get("Challenge Rating", [])),
                ";".join(attrs.get("Size", [])),
                ";".join(attrs.get("Source", [])),
                ";".join(attrs.get("Alignment", [])),
                ";".join(attrs.get("Treasure", [])),
                ";".join(attrs.get("Habitat", [])),
                len(m["downloads"]),
                ";".join(tiers),
            ])


def load_manifest(path: Path) -> dict:
    if path.exists():
        try:
            return json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            pass
    return {"downloaded_assets": {}, "updated_at": ""}


def save_manifest(path: Path, manifest: dict) -> None:
    manifest["updated_at"] = datetime.now(timezone.utc).isoformat()
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    tmp.replace(path)


def main() -> None:
    ap = argparse.ArgumentParser(description="Politely archive Paper Forge minis + tags")
    ap.add_argument("--dest", default=".", help="Output directory")
    ap.add_argument("--token", default=None, help="JWT session cookie value (or PF_SESSION / ~/.paperforge-session)")
    ap.add_argument("--delay", type=float, default=2.5, help="Seconds to sleep between requests (default: 2.5)")
    ap.add_argument("--max-tier", default="", choices=[""] + TIER_ORDER, help="Override detected tier (e.g. TITANIUM)")
    ap.add_argument("--limit", type=int, default=0, help="Max number of minis to process (0 = all)")
    ap.add_argument("--no-extract", action="store_true", help="Keep .zip files without extracting")
    ap.add_argument("--list-only", action="store_true", help="Only fetch catalog.json/catalog.csv, no downloads")
    args = ap.parse_args()

    token = load_token(args.token)
    dest = Path(args.dest).expanduser().resolve()
    dest.mkdir(parents=True, exist_ok=True)
    manifest_path = dest / "manifest.json"
    manifest = load_manifest(manifest_path)

    print("Fetching /minis catalog from paperforgeminis.com...", flush=True)
    html_bytes, _, _ = http_get_response(f"{BASE_URL}/minis", token, timeout=120)
    raw_obj, detected_tier = parse_minis_payload(html_bytes.decode("utf-8", errors="replace"))

    if args.max_tier:
        effective_tier = args.max_tier
    elif detected_tier:
        effective_tier = detected_tier
    else:
        effective_tier = "FREE"
    max_rank = TIER_RANK[effective_tier]
    print(f"Detected account tier: {detected_tier or 'unknown'} (fetching up to {effective_tier})", flush=True)

    tag_map, opt_map = build_lookups(raw_obj)
    enriched = [enrich_mini(m, tag_map, opt_map) for m in raw_obj.get("minis", [])]
    enriched.sort(key=lambda m: (m.get("number") if isinstance(m.get("number"), int) else 999999, m.get("name", "")))
    write_catalog_files(dest, enriched)
    print(f"Saved catalog.json and catalog.csv ({len(enriched)} minis, {len(tag_map)} tags)", flush=True)

    if args.list_only:
        return

    targets = enriched[: args.limit] if args.limit > 0 else enriched
    dl_count = 0
    skip_count = 0
    fail_count = 0

    for idx, m in enumerate(targets, 1):
        num = m.get("number")
        prefix = f"{num:04d}_" if isinstance(num, int) else ""
        name = m.get("name") or m.get("slug") or "unnamed"
        mini_dir = dest / f"{prefix}{slugify(name)}"

        eligible = [
            d for d in m["downloads"]
            if TIER_RANK.get(d["tier"], 99) <= max_rank
        ]
        if not eligible:
            continue

        pending = [d for d in eligible if d["id"] not in manifest["downloaded_assets"]]
        if not pending:
            skip_count += 1
            continue

        mini_dir.mkdir(parents=True, exist_ok=True)
        meta_tags = list(m["tags"])
        for attr_vals in m["attributes"].values():
            for v in attr_vals:
                if v not in meta_tags:
                    meta_tags.append(v)

        (mini_dir / "metadata.json").write_text(json.dumps({
            "id": m["id"],
            "number": m["number"],
            "name": m["name"],
            "slug": m["slug"],
            "releaseDate": m["releaseDate"],
            "source": "paper-forge",
            "tags": meta_tags,
            "attributes": m["attributes"],
        }, indent=2), encoding="utf-8")

        for d in pending:
            aid = d["id"]
            tier = d["tier"]
            time.sleep(args.delay)
            dl_url = f"{BASE_URL}/api/download/{aid}"
            try:
                data, final_url, hdrs = http_get_response(dl_url, token, timeout=180)
                fname = extract_filename(hdrs, final_url, f"{aid}.bin")
                out_path = mini_dir / fname
                out_path.write_bytes(data)
                dl_count += 1
                print(f"[{idx}/{len(targets)}] OK {tier} {name} -> {fname} ({len(data)} B)", flush=True)
                if not args.no_extract and fname.lower().endswith(".zip"):
                    extract_dir = mini_dir / out_path.stem
                    try:
                        with zipfile.ZipFile(out_path, "r") as zf:
                            zf.extractall(extract_dir)
                    except Exception as ze:
                        print(f"  WARN extract {fname}: {ze}", flush=True)
                manifest["downloaded_assets"][aid] = {
                    "mini_id": m["id"],
                    "mini_name": name,
                    "number": num,
                    "tier": tier,
                    "file": str(out_path.relative_to(dest)),
                    "size": len(data),
                    "downloaded_at": datetime.now(timezone.utc).isoformat(),
                }
                save_manifest(manifest_path, manifest)
            except urllib.error.HTTPError as e:
                fail_count += 1
                print(f"[{idx}/{len(targets)}] FAIL {tier} {name} ({aid}): HTTP {e.code}", flush=True)
                if e.code in (401, 403):
                    print("  Auth/tier error — check PF_SESSION expiration.", flush=True)
                    if e.code == 401:
                        return
            except Exception as e:
                fail_count += 1
                print(f"[{idx}/{len(targets)}] FAIL {tier} {name} ({aid}): {e}", flush=True)

    print(
        f"Finished: downloaded={dl_count} files, skipped_minis={skip_count}, failed={fail_count}",
        flush=True,
    )


if __name__ == "__main__":
    main()
