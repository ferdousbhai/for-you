#!/usr/bin/env python3
"""Resumable streaming binary downloader from a Colab session via Jupyter /files/ endpoint
(ADC auth refresh + HTTP Range resume on IncompleteRead / proxy resets)."""
import hashlib
import sys
import time
from pathlib import Path
from urllib.parse import quote
import requests
from colab_cli.common import AuthProvider, state

state.auth_provider = AuthProvider.ADC

if len(sys.argv) != 4:
    sys.exit("usage: colab_stream_download.py SESSION REMOTE_PATH LOCAL_PATH")

sess_name, remote_path, local_path = sys.argv[1], sys.argv[2], Path(sys.argv[3])
local_path.parent.mkdir(parents=True, exist_ok=True)
part_path = local_path.with_suffix(local_path.suffix + ".part")
if part_path.exists():
    part_path.unlink()

quoted = quote(remote_path.strip("/"), safe="/")
downloaded = 0
expected_total = None

for attempt in range(1, 9):
    try:
        s = state.get_session(sess_name)
        url = f"{s.url.rstrip('/')}/files/{quoted}"
        params = {"authuser": "0", "colab-runtime-proxy-token": s.token}
        headers = {"Range": f"bytes={downloaded}-"} if downloaded > 0 else {}
        with requests.get(url, params=params, headers=headers, stream=True, timeout=(30, 120)) as r:
            if r.status_code == 416 and expected_total is not None and downloaded >= expected_total:
                break
            r.raise_for_status()
            if r.status_code == 200:
                # Server ignored Range; restart from 0
                downloaded = 0
                mode = "wb"
                cl = r.headers.get("Content-Length")
                if cl:
                    expected_total = int(cl)
            elif r.status_code == 206:
                mode = "ab"
                cr = r.headers.get("Content-Range", "")
                if "/" in cr and cr.rsplit("/", 1)[1].isdigit():
                    expected_total = int(cr.rsplit("/", 1)[1])
            else:
                mode = "wb"
            with open(part_path, mode) as f:
                for chunk in r.iter_content(chunk_size=1024 * 1024):
                    if chunk:
                        f.write(chunk)
                        downloaded += len(chunk)
        if expected_total is None or downloaded >= expected_total:
            break
        print(f"[resume attempt {attempt}] got {downloaded}/{expected_total} bytes, resuming...", flush=True)
    except Exception as e:
        print(f"[download retry {attempt}/8 at {downloaded/(1024*1024):.1f} MiB] {e}", flush=True)
        if attempt == 8:
            raise
        time.sleep(min(15, 2 * attempt))

part_path.replace(local_path)
h = hashlib.sha256()
with open(local_path, "rb") as f:
    while True:
        buf = f.read(4 * 1024 * 1024)
        if not buf:
            break
        h.update(buf)
print(f"Streamed {downloaded / (1024*1024):.1f} MiB -> {local_path} (sha256={h.hexdigest()[:16]}...)")
