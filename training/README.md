# Local Decision Model Training & Updates

This directory contains the reproducible dataset, distillation, LoRA fine-tuning, and 200-case `/v1/systemone` evaluation pipeline for the local `0.8B` decision model (`ferdous/ghost-decision-0.8b-GGUF`, Apache-2.0, fine-tuned from `labqoat/qev-0.8b`).

Binary weights (`.gguf`, LoRA `.tar.gz`) live on Hugging Face (`ferdous/ghost-decision-0.8b-GGUF`), not in git. Only synthetic zero-PII shards (`raw_shards/*.jsonl`), held-out eval suites, and scripts live here.

## 1. Pull an upstream model update (no GPU needed)

`ghost-decision-0.8b` is managed by `omarchy-local-ai`. Pull updates directly through `omarchy-local-ai` (or via `foryou setup`):

```sh
foryou setup --update-decision
# equivalent: omarchy models update ghost-decision-0.8b
```

To remove the local model:

```sh
foryou setup --remove-decision
# equivalent: omarchy models remove ghost-decision-0.8b
```

## 2. Export your local overrides and/or fresh Google teacher labels

Export items where you disagreed with the local model (`undone`, `dismissed`, `manual_archive`, `manual_spam`, `manual_trash`, `manual_block`) into a mode-`0600` JSONL shard:

```sh
# Owner overrides only (100% local, zero cloud calls):
foryou decide audit --overrides-only --export ~/.local/state/foryou/overrides.jsonl

# Owner overrides + fresh Google teacher shadow labels on a stratified sample:
foryou decide audit --teacher --sample 80 --export ~/.local/state/foryou/feedback.jsonl

# Or target a newer Google decision model when available:
foryou decide audit --teacher-model google/gemini-decision-2 --sample 80 --export ~/.local/state/foryou/feedback.jsonl
```

Never commit exported personal audit shards to git.

## 3. Rebuild the distilled dataset (latest Google teacher + owner overrides)

```sh
# Validate base shards + zero overlap against the 200 held-out eval cases:
python3 training/build_dataset.py --dry-run

# Distill base shards with the latest Google decision model and merge your overrides:
python3 training/build_dataset.py \
  --teacher-model gemini-decision-2 \
  --extra-shard ~/.local/state/foryou/feedback.jsonl \
  --override-weight 2

# Distill lanes/privacy routing shards and merge into training/data_v3/:
python3 training/build_lanes_and_merge.py --teacher-model gemini-decision-2
```

Pass `--no-cache` when re-distilling against an updated Google decision model that shares the same model ID.

## 4. Fine-tune, calibrate, export GGUF, and install locally

On Colab L4 (`colab-cli`) or any CUDA GPU:

```sh
# Colab L4 end-to-end (upload, LoRA train, temperature calibration, GGUF Q8_0 export, 200-case eval, download):
bash training/run_colab_l4.sh

# Or run directly on a local CUDA machine:
python3 training/train.py --work-dir ./training --data-dir ./training/data_v3 --out-dir ./training/out
```

Serve a locally built custom GGUF for testing with `llama-server` (and point `LLAMA_DECISION_BASE_URL` at it, or bind port `9932`):

```sh
llama-server -m training/out/colab/ghost-decision-0.8b-Q8_0.gguf \
  --alias ghost-decision-0.8b --host 127.0.0.1 --port 9932 -ngl 0 -c 8192 --no-webui
```
