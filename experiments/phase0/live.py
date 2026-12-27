"""Linux GPU check with a local vLLM-compatible text model. No downloads."""

import argparse
from importlib.metadata import version
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time


def generate(model, mode, dest):
    from vllm import LLM, SamplingParams

    options = {}
    if mode != "stock":
        options["scheduler_cls"] = (
            "tm_phase0.AuditScheduler"
            if mode == "audit"
            else "tm_phase0.RotationScheduler"
        )
    engine = LLM(
        model=str(model),
        max_num_seqs=100,
        max_model_len=512,
        async_scheduling=True,
        enable_prefix_caching=False,
        **options,
    )
    params = SamplingParams(temperature=0, max_tokens=128, ignore_eos=True)
    prompts = [f"Example {i}. List the first twenty prime numbers." for i in range(100)]
    width = 20 if mode == "stock" else 100
    engine.generate(prompts[:20], params, use_tqdm=False)
    times = []
    reference = None
    for _ in range(1 if mode == "audit" else 3):
        out = []
        started = time.perf_counter()
        for pos in range(0, 100, width):
            out.extend(
                engine.generate(prompts[pos : pos + width], params, use_tqdm=False)
            )
        times.append(time.perf_counter() - started)
        tokens = [list(x.outputs[0].token_ids) for x in out]
        if len(tokens) != 100 or any(len(t) != 128 for t in tokens):
            raise RuntimeError("Incomplete generation")
        if reference is not None and tokens != reference:
            raise RuntimeError(f"{mode} output varied across repeated greedy runs")
        reference = tokens
    (dest / mode).write_text(json.dumps(dict(tokens=reference, seconds=times)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", type=Path)
    parser.add_argument("--child", choices=["stock", "audit", "rotation"])
    parser.add_argument("--dest", type=Path)
    args = parser.parse_args()
    if not args.model.is_dir() or version("vllm") != "0.35.0":
        parser.error("Requires local model directory and vLLM 0.35.0")
    if args.child:
        generate(args.model.resolve(), args.child, args.dest)
        return
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        trace = folder / "trace"
        results = {}
        env = dict(os.environ, TM_PHASE0_TRACE=str(trace), HF_HUB_OFFLINE="1")
        for mode in ("stock", "audit", "rotation"):
            subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).resolve()),
                    str(args.model),
                    "--child",
                    mode,
                    "--dest",
                    tmp,
                ],
                check=True,
                env=env,
                timeout=1800,
            )
            results[mode] = json.loads((folder / mode).read_text())
            if mode == "audit":
                if not trace.exists() or len(trace.read_text().splitlines()) < 5:
                    raise RuntimeError(
                        "Insufficient evidence of 100 resident / 20 active"
                    )
            mismatch = sum(
                a != b
                for a, b in zip(
                    results["stock"]["tokens"], results[mode]["tokens"], strict=True
                )
            )
            print(
                mode,
                "mismatched greedy sequences",
                mismatch,
                "end-to-end tokens/s",
                12800 / statistics.median(results[mode]["seconds"]),
            )
        if any(r["tokens"] != results["stock"]["tokens"] for r in results.values()):
            raise RuntimeError(
                "Investigate mismatches, including batch-dependent numerics"
            )


if __name__ == "__main__":
    main()
