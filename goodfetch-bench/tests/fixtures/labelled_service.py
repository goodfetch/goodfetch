"""Crawl with the Python scaffold and report this job's service observation."""

import runpy
import sys
import tomllib
from pathlib import Path
from typing import Any

adapter = Path(sys.argv.pop(1))
reported = int(sys.argv.pop(1))
target_job = int(sys.argv.pop(1))
scaffold = runpy.run_path(str(adapter))
base = Path(__file__).parent
mode = "warm" if "--warm" in sys.argv else "cold"
with (base / "starts").open("a", encoding="utf-8") as starts:
    print(mode, file=starts)

# The same service can report a leak even without a label guard in the controller.
manifest = adapter.parents[2] / "competitors/firecrawl-local/competitor.toml"
pod = tomllib.loads(manifest.read_text(encoding="utf-8"))["container"]
service = pod["services"][0]
member = {key: service[key] for key in ("name", "role", "executable", "image_digest")}
member.update(
    peak_sum_pss_bytes=1024,
    peak_sum_uss_bytes=512,
    cpu_user_seconds=0.01,
    cpu_system_seconds=0.0,
    cpu_total_seconds=0.01,
    processes_observed=1,
    cpu_source="dedicated-cgroup-v2",
)


def _reply(spec: dict[str, Any]) -> dict[str, Any]:
    with (base / "jobs").open("a+", encoding="utf-8") as jobs:
        jobs.seek(0)
        ordinal = sum(1 for _ in jobs) + 1
        print(mode, file=jobs)
    reply: dict[str, Any] = scaffold["_run_trial"](spec)
    reply["container_pod"] = {
        "deployment_shape": pod["deployment_shape"],
        "pod_name": "fixture",
        "executable": pod["executable"],
        "image_digest": pod["image_digest"],
        "effective_options": pod["effective_options"],
        "unavailable_hosted_features": pod["unavailable_hosted_features"],
        "accounted_containers": [member["name"]],
        "per_container": {member["name"]: member},
        "total_peak_sum_pss_bytes": 1024,
        "total_ram_gb_seconds": 0.01,
        "total_cpu_user_seconds": 0.01,
        "total_cpu_system_seconds": 0.0,
        "total_cpu_total_seconds": 0.01,
        "total_processes_observed": 1,
        "memory_samples": 2,
        "surviving_containers": reported if ordinal == target_job else 0,
    }
    return reply


if mode == "warm":
    raise SystemExit(scaffold["rt"].run_sync_warm_loop(_reply))
raise SystemExit(scaffold["rt"].run_sync_adapter_cli(_reply))
