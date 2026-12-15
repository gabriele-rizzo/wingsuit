# Decision model (Laya) for routing

Wingsuit can ask a small decision model, alongside the fast brain's first turn,
"which single click does this whole request, or does it need more / the
picture?" (`crates/wingsuit-agent/src/route.rs`). If it confidently names a
control before the LLM acts, Wingsuit clicks it and interrupts the LLM.

Laya's base checkpoints can't do this zero-shot (see commit d842e91), so the
model is fine-tuned on Wingsuit's own question.

## Files

- `screens.json`: 130 synthetic app screens with LLM-labelled commands
  (click / pass / vision). None of the bench's apps are in it.
- `wingsuit_router_finetune.ipynb`: Kaggle notebook with the training data
  embedded. Fine-tunes, exports to ONNX, quantizes to int8, zips the result.
- `../route_cases.toml`: the held-out bench (69 cases). Never train on it.

## Retrain

```sh
# Collect real runs on Windows (finished LLM-run commands only):
wingsuit live --route-log            # appends to %APPDATA%\wingsuit\route-log.jsonl

# Build the training and eval files (same shortlist and question as run time):
cargo run -p wingsuit-agent --example route_dataset -- \
    --generated evals/laya/screens.json --log route-log.jsonl --out train.jsonl
cargo run -p wingsuit-agent --example route_dataset -- --cases evals/route_cases.toml --out eval.jsonl
```

Then swap the embedded data in the notebook (or upload the two files) and run
it on a GPU (Kaggle T4: GPU on, Internet on).

## Use and measure

```sh
cargo run --release -p wingsuit-agent --features laya --example route_bench -- --model <unzipped dir>
cargo run --release -p wingsuit-cli --features laya -- live --laya-model <unzipped dir> [--laya-act-at 0.9]
```

Pick `--laya-act-at` from the bench's sweep: the lowest threshold with zero
wrong clicks. A wrong click acts on the user's screen; a missed one only costs
an LLM call.