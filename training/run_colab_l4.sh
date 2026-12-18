#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
COLAB="${COLAB_BIN:-$HOME/.local/bin/colab} --auth=adc"
COLAB_PY="${COLAB_PYTHON:-$HOME/.local/share/uv/tools/google-colab-cli/bin/python3}"
SESS="${COLAB_SESSION:-foryou-dec-train}"
DATA_DIR="${1:-$SCRIPT_DIR/data_v3}"
OUT="$SCRIPT_DIR/out/colab"
mkdir -p "$OUT"

cleanup() {
    echo "=== [trap] Stopping Colab session $SESS ==="
    $COLAB stop -s "$SESS" || true
    $COLAB usage || true
}
trap cleanup EXIT

echo "=== 1. Packing unified training & 200-case eval bundle ==="
BUNDLE="$OUT/train_bundle.tar.gz"
tar -czf "$BUNDLE" \
    -C "$SCRIPT_DIR" train.py ghost_decision_eval.py lanes_eval.py probe_google_teacher.py ghost_systemone_eval.py ghost_triage_eval.py \
    -C "$DATA_DIR" train.jsonl val.jsonl
ls -lh "$BUNDLE"

alloc_and_verify() {
    local gpu="$1"
    echo "=== 2. Allocating Colab $gpu GPU VM ($SESS) ==="
    $COLAB stop -s "$SESS" 2>/dev/null || true
    $COLAB new --gpu "$gpu" -s "$SESS" || return 1
    $COLAB sessions
    sleep 4
    echo "=== 2b. Verifying kernel websocket handshake (bounded 30s) ==="
    timeout --kill-after=5 30 $COLAB exec -s "$SESS" --timeout 20 <<< 'print("KERNEL_READY", flush=True)'
}

if ! alloc_and_verify L4; then
    echo "[retry] Retrying L4 once..."
    alloc_and_verify L4
fi

echo "=== 3. Uploading bundle into /content/train_bundle_v3.tar.gz (with retry) ==="
for try in 1 2 3; do
    if $COLAB upload -s "$SESS" "$BUNDLE" "/content/train_bundle_v3.tar.gz"; then
        break
    fi
    [ "$try" -eq 3 ] && exit 1
    echo "[retry] Upload attempt $try failed; retrying in 5s..."
    sleep 5
done

echo "=== 4. Launching DETACHED v3 training job on Colab GPU ==="
LAUNCH_PY="$OUT/colab_launch_detached.py"
cat > "$LAUNCH_PY" <<'PYEOF'
import os, subprocess, textwrap

runner = textwrap.dedent("""\
#!/usr/bin/env bash
set -uo pipefail
LOG="/content/ghost_decision/out/train.log"
mkdir -p /content/ghost_decision/out /content/ghost_decision/data_v3
exec > "$LOG" 2>&1
set -e
tar -xzf /content/train_bundle_v3.tar.gz -C /content/ghost_decision
mv /content/ghost_decision/train.jsonl /content/ghost_decision/val.jsonl /content/ghost_decision/data_v3/
nvidia-smi --query-gpu=name,memory.total --format=csv,noheader
pip install -q --upgrade 'transformers>=5.17' peft accelerate safetensors sentencepiece gguf huggingface-hub tokenizers
python3 -c 'import torch, transformers, peft, jinja2; from transformers import AutoModelForImageTextToText; print("Verified:", torch.__version__, torch.cuda.get_device_name(0), "transformers="+transformers.__version__, "peft="+peft.__version__)'
PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True python3 -u /content/ghost_decision/train.py --work-dir /content/ghost_decision --data-dir /content/ghost_decision/data_v3 --out-dir /content/ghost_decision/out
ls -lh /content/ghost_decision/out/
""")

os.makedirs("/content/ghost_decision/out", exist_ok=True)
with open("/content/run_detached.sh", "w") as f:
    f.write(runner)
os.chmod("/content/run_detached.sh", 0o755)

cmd = 'nohup bash -c "/content/run_detached.sh; echo \\$? > /content/ghost_decision/out/EXIT_CODE" </dev/null >/dev/null 2>&1 & echo $!'
pid = subprocess.check_output(cmd, shell=True, text=True).strip()
print(f"DETACHED_PID={pid}", flush=True)
PYEOF

timeout --kill-after=10 60 $COLAB exec -s "$SESS" --timeout 45 -f "$LAUNCH_PY"

echo "=== 5. Monitoring via stateless HTTPS + 4m kernel keepalive heartbeat ==="
"$COLAB_PY" - "$SESS" "${COLAB_BIN:-$HOME/.local/bin/colab}" <<'PYEOF'
import subprocess, sys, time, requests
from colab_cli.common import AuthProvider, state

state.auth_provider = AuthProvider.ADC
sess_name, colab_bin = sys.argv[1], sys.argv[2]
t0 = time.monotonic()
last_hb = t0
max_secs = 6600  # 110m safety ceiling
last_len = 0
consecutive_errs = 0

def get_file(rel_path):
    s = state.get_session(sess_name)
    url = f"{s.url.rstrip('/')}/files/{rel_path.lstrip('/')}"
    return requests.get(url, params={"authuser": "0", "colab-runtime-proxy-token": s.token}, timeout=(15, 30))

while time.monotonic() - t0 < max_secs:
    if time.monotonic() - last_hb >= 240:
        last_hb = time.monotonic()
        try:
            subprocess.run(
                ["timeout", "--kill-after=5", "25", colab_bin, "--auth=adc", "exec", "-s", sess_name, "--timeout", "15"],
                input="1 + 1\n", text=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        except Exception:
            pass

    try:
        r_log = get_file("content/ghost_decision/out/train.log")
        if r_log.status_code == 200:
            txt = r_log.text
            if len(txt) > last_len:
                print(txt[last_len:], end="", flush=True)
                last_len = len(txt)
            consecutive_errs = 0
        r_rc = get_file("content/ghost_decision/out/EXIT_CODE")
        if r_rc.status_code == 200:
            r_log2 = get_file("content/ghost_decision/out/train.log")
            if r_log2.status_code == 200 and len(r_log2.text) > last_len:
                print(r_log2.text[last_len:], end="", flush=True)
            rc = int(r_rc.text.strip())
            print(f"\n=== Detached Colab job finished with EXIT_CODE={rc} ({time.monotonic()-t0:.0f}s) ===", flush=True)
            if rc != 0:
                raise SystemExit(rc)
            break
    except SystemExit:
        raise
    except Exception as e:
        consecutive_errs += 1
        print(f"\n[monitor warn #{consecutive_errs}] {e}", flush=True)
        if consecutive_errs >= 15:
            raise SystemExit("Too many consecutive HTTPS monitor failures")
    time.sleep(20)
else:
    raise SystemExit("Timed out after 110m waiting for detached Colab job")
PYEOF

echo "=== 6. Streaming reports, LoRA backup, jinja templates, and ONE Q8_0 GGUF (resumable HTTP Range) ==="
# Only stream ONE 774 MiB GGUF — we stamp the `nimble` text-Q8_0 header locally in 2s from identical Q8_0 weights!
for fn in \
    training_report.json \
    systemone.jinja \
    systemone_vision.jinja \
    eval100_ghost_decision_0.8b_v3_q8.json \
    eval60_lanes_ghost_decision_0.8b_v3_q8.json \
    eval40_ghost_decision_0.8b_v3_q8.json \
    eval100_ghost_decision_0.8b_v3_text_q8.json \
    eval60_lanes_ghost_decision_0.8b_v3_text_q8.json \
    eval40_ghost_decision_0.8b_v3_text_q8.json \
    ghost_decision_lora.tar.gz \
    ghost-decision-0.8b-Q8_0.gguf
do
    "$COLAB_PY" "$SCRIPT_DIR/colab_stream_download.py" "$SESS" "content/ghost_decision/out/$fn" "$OUT/$fn"
done

ls -lh "$OUT"
echo "=== DONE! Colab VM will now stop cleanly via EXIT trap. ==="
