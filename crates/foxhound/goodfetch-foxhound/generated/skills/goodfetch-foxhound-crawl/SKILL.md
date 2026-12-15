---
name: goodfetch-foxhound-crawl
description: "Crawls sites with goodfetch-foxhound from the CLI or MCP server: starts a Crawl, inspects and feeds the Frontier, reads and queries Datasets, writes Exports, retries failed requests, and reads Run reports. Use when a task needs many pages discovered, collected or exported."
---
# Crawling sites with goodfetch-foxhound

`goodfetch-foxhound` discovers and collects pages inside a Run: a Crawl manages its Frontier, stores committed Records in named Datasets, writes Exports, counts Usage against its Limits, and ends with a Run report.

## Starting a Crawl from the CLI

Start a code-free Crawl from one or more seed URLs. Add `--json` to read the answer as JSON, and `--detached` on a Daemon to let a code-free Crawl outlive the command:

```console
$ goodfetch-foxhound crawl start https://example.com/ --json
```

Inspect how the Frontier admitted each seed, or add another seed to a live Crawl:

```console
$ goodfetch-foxhound run seeds <run-id> --json
$ goodfetch-foxhound run add-seed --seed '{"url":"https://example.com/docs","label":"page"}' <run-id> --json
```

Check request outcomes, inspect failed requests, and re-admit failed requests in the same Run when needed:

```console
$ goodfetch-foxhound run outcomes <run-id> --json
$ goodfetch-foxhound run failed-requests <run-id> --json
$ goodfetch-foxhound run retry-failed <run-id> --json
```

Check progress, stop at a Safe point, or read the Run report (`goodfetch-foxhound run report-so-far` reads an interim report for a Continuous crawl):

```console
$ goodfetch-foxhound run progress <run-id> --json
$ goodfetch-foxhound run stop <run-id> --json
$ goodfetch-foxhound run report <run-id> --json
```

## Datasets and Exports

List the Datasets a Run declares, page through committed Records, search indexed text, or run a read-only SQL Dataset query:

```console
$ goodfetch-foxhound dataset list --run-id <run-id> --json
$ goodfetch-foxhound dataset page --run-id <run-id> --dataset pages --limit 50 --json
$ goodfetch-foxhound dataset search --run-id <run-id> --dataset pages --text 'pricing' --json
$ goodfetch-foxhound dataset query --runs <run-id> --sql "SELECT * FROM datasets('<run-id>')" --json
```

Write an Export of one Dataset to a Saved file (`json`, `jsonl`, `csv`, `parquet`, `markdown`, `xlsx`, and more):

```console
$ goodfetch-foxhound run export --format jsonl --out ./records.jsonl <run-id> pages --json
```

## Crawling over MCP

`goodfetch-foxhound mcp` defaults to the `crawl` profile, which adds Crawl tools (`crawl_start` for `crawl.start`, `run_add_seed` for `run.add_seed`, `run_outcomes` for `run.outcomes`, `run_failed_requests` for `run.failed_requests`, `run_retry_failed` for `run.retry_failed`, `run_records` for `run.records`, `run_rejected_records` for `run.rejected_records`, `run_export` for `run.export`, and `run_report` for `run.report`) beside the browser tools. Use `--profile data` for read-only Dataset and Export access (`dataset_list` for `dataset.list`, `dataset_page` for `dataset.page`, `dataset_query` for `dataset.query`, `dataset_search` for `dataset.search`, `record_search` for `record.search`, `run_records`, `run_rejected_records`, `run_export`, `run_list`, and `run_report`):

```console
$ goodfetch-foxhound mcp --profile crawl
$ goodfetch-foxhound mcp --profile data
```

## What only a person answers

Person-only and granting operations are never exposed as MCP tools and are refused with `person_required` outside a terminal. Stop and ask the person to run these at their own terminal:

- To erase a Dataset's Records, ask the person to run `goodfetch-foxhound dataset erase --run-id <run-id> --dataset <dataset>`.
- To erase personal data from a Run, ask the person to run `goodfetch-foxhound run erase <run-id>`.
- To raise a Limit, ask the person to run `goodfetch-foxhound usage raise`.
- To pin a host's changed key, ask the person to run `goodfetch-foxhound certs accept <host>`.
- To remove a host's pin, ask the person to run `goodfetch-foxhound certs forget <host>`.
