---
title: Operations
description: Find the Daemon's logs, bound them on each deployment target, name EKS on Fargate to Chromium's sandbox probe, see when a new Limit holds a Run already going, and turn off the age notice.
products: [collie]
---

# Operations

This guide is for the operator of a Goodfetch Collie Daemon on a server, a VM or a container platform. It is Collie's page: Foxhound runs the same Daemon, so it shows this page under the heading that names Collie.

## Where the logs are

Where the Daemon writes its logs depends on how it was started.

- **`goodfetch-collie daemon run`**, the foreground Daemon that a server, a VM, Compose or Kubernetes runs, writes JSON lines to stdout, and writes log files too only when `log.output` is `file`. Its platform collects stdout and rotates it: see [How each target bounds the logs](#how-each-target-bounds-the-logs).
- **Every other Daemon** writes JSON lines to files of its own in the log folder. That is a Daemon started on demand by a program, by `goodfetch-collie daemon start`, by the per-user service `daemon install` registers, or by the Windows logon task.
- **Any other process** writes a log file only when `log.output` is `file` in its configuration. That includes the Attached engine a Lambda function or a Cloud Run job starts for each invocation: its stdout is its program's protocol channel, so what it logs reaches the platform through the program's log events and stderr.

The log folder is the `logs` folder of the Goodfetch home:

| Where | Log folder |
|---|---|
| Linux | `~/.local/share/goodfetch/logs`, or `$XDG_DATA_HOME/goodfetch/logs` when `XDG_DATA_HOME` is set |
| macOS | `~/Library/Application Support/goodfetch/logs` |
| Windows | `%APPDATA%\goodfetch\logs` |
| `GOODFETCH_HOME` is set | `$GOODFETCH_HOME/logs` |

In the log folder:

- A Daemon writes `daemon-<major>.jsonl`, such as `daemon-1.jsonl`, one set of files across its restarts. During `0.y` previews each minor counts as a major, so the file is `daemon-0.4.jsonl`.
- Any other process writes `goodfetch-collie-<process ID>.jsonl`. When it starts, it keeps the `log.file.max_files` (5) sets of `goodfetch-collie-<process ID>` files written last, its own included, and removes the older sets.
- When the next line would take a file past `log.file.max_size` (10 MiB), the file rotates: `daemon-1.jsonl` becomes `daemon-1.1.jsonl`, the older files move one number up, and the oldest goes. `log.file.max_files` (5) files are kept, the current one included, so a Daemon's logs stay under about 50 MiB.
- A log write never blocks a Run. A line that cannot be written, because the writer's buffer or the disk is full, is dropped and counted, and a line with `fields.dropped` says how many were dropped before the next one.

At the default `log.level`, `info`, the Daemon logs state changes only: a Run started, resumed or stopped, a storage level changing, a Daemon draining. A line per request or per fetch is `debug`, so the volume follows what happens to Runs, not the number of requests.

## How each target bounds the logs

What `daemon run` writes to stdout, and what a Lambda function's or a Cloud Run job's program logs, is the platform's to keep and rotate. Each deployment target bounds it as follows.

| Target | Where stdout goes | What bounds it |
|---|---|---|
| Compose | Docker's `local` logging driver | Set `logging: driver: local` on the Daemon's service in your Compose file. The `local` driver rotates and compresses, keeping 100 MB per container by default. Docker's default driver, `json-file`, never rotates. Run `goodfetch-collie init --deploy compose` to write `compose.yaml`, `operator-policy.toml` and `seccomp-profile.json` with `local` already set (see [Docker Compose](#docker-compose) below). Read the logs with `docker compose logs daemon`. |
| systemd | journald | A unit that runs `daemon run` sends its stdout to journald by default (`StandardOutput=journal`), which caps its files at 10 % of their filesystem and at most 4 GiB (`SystemMaxUse` in `journald.conf`). This release ships no system unit: write your own, or wait for `goodfetch-collie init --deploy systemd`, which will write one, in a later release. Read the logs with `journalctl -u <your unit>`. |
| Kubernetes | The node's container log files | The kubelet rotates each container's log at 10 MiB and keeps 5 files by default (`containerLogMaxSize`, `containerLogMaxFiles`). The shared Helm chart (`packaging/helm/goodfetch/`, published per Product as an OCI chart) runs `daemon run` and relies on that kubelet rotation, as does any pod of your own running `daemon run`. Read the logs with `kubectl logs`. |
| Cloud Run | Cloud Logging | Cloud Logging keeps a log bucket's entries for its retention period, 30 days for the `_Default` bucket. Change the bucket's retention to keep less or more. |
| Lambda | Amazon CloudWatch Logs | A function's log group keeps its entries forever unless you set its retention. Set a retention period on the log group. |

## Docker Compose

Run `goodfetch-collie init --deploy compose` to write `compose.yaml`, `operator-policy.toml` and `seccomp-profile.json` for your installed executable's version. The generated files below are rendered from the same deployment template set:

{/* deploy: compose */}

## Chromium's sandbox on EKS on Fargate

Some platforms allow no browser sandbox and offer no fix: AWS Lambda, Fargate under ECS or EKS, and Azure Container Apps. On those, the engine switches `security.browser_sandbox` off by default, and every Run reports it as a switched-off control in its results and the Audit log. Lambda, ECS on Fargate and Azure Container Apps set a variable the engine reads.

EKS on Fargate sets no such variable. Instead, EKS labels each pod it runs on Fargate with its Fargate profile (`eks.amazonaws.com/fargate-profile`). Pass that label to the Daemon's container through the downward API:

```yaml
env:
  - name: GOODFETCH_EKS_FARGATE_PROFILE
    valueFrom:
      fieldRef:
        fieldPath: metadata.labels['eks.amazonaws.com/fargate-profile']
```

On a node of any other kind the label is absent and the value is empty. `GOODFETCH_EKS_FARGATE_PROFILE` is the one deployment variable that may be empty, so the same pod spec works on every node. Without it, a pod on Fargate looks like any pod under Kubernetes' `RuntimeDefault` seccomp profile, and every browser launch is refused with `browser_sandbox_unavailable`. Don't let a browser without a sandbox open sites you don't trust.

## Checking a file after a failed save

Before replacement, a failed save leaves the previous file in place, or the path absent if there was no file. After replacement, synchronizing the parent directory can still fail. In that case the complete new file was installed, but a power cut could lose the change (ADR 0116).

If you see `file_write_failed`, check the destination before retrying. For a file saved by your program over a Daemon connection, check the program's machine. Confirm the file belongs to this save before doing anything with it. Another writer may already have replaced it again. Avoid deleting it or repeating a browser action just because the save reported an error.

## When a Limit holds a Run already going

A Limit set or raised while a Run is going (`usage set`, `usage raise`) holds the Run's next charge when the process that changed it is the one working the Run: the Daemon you asked, or a program's own engine. A Run another process works, such as an engine a program started itself while you ask the Daemon, reads the Limits again before it takes its next Slice, and `usage.ledger_read_interval` after its last read at the latest: one second unless you set it. Until then it charges only what its Slices already hold, and a Run no Limit held goes on for at most that interval.

To have such a Limit reach a going Run sooner, set `usage.ledger_read_interval`, in milliseconds, in the user configuration or an Operator policy (the files [the age notice](#the-age-notice) below names); a Run reads it as it opens. `0` reads the Limits at every charge, at the cost of one ledger read per charge:

```toml
version = "0.1"

[settings.usage]
ledger_read_interval = 100
```

## Charges after an interrupted Run

Check the Usage ledger before retrying work after a crash. A default Collie Run accounts for journaled charges and outstanding Reservations. If the state is unreadable, a whole outstanding Slice can remain charged for review. A stronger setting on resume cannot recover evidence lost before the restart.

## Storage pressure thresholds

The Resource governor samples each filesystem holding run state, the Goodfetch home, temporary storage, Run traces, and configured WARC folders once per device or volume, resolving nonexistent destinations through their nearest existing parent. To override the built-in `low` (min of 5 GiB or 10 %) and `critical` (min of 1 GiB or 2 %) thresholds, set `[settings.storage]` in user configuration or an Operator policy:

```toml
version = "0.1"

[settings.storage]
low_free = 5368709120
critical_free = 1073741824
```

Setting either threshold to `0` switches that level off and records it under the Run report's `weakened` list. While a filesystem is below `storage.low_free`, live progress reports the current worst affected folder and free space, and each affected device keeps one `storage_low` warning across resumes. In `needs_you`, `storage_level` reports only the current filesystem condition and clears once space recovers; check `run_stopped_by_storage` or the Run's own state separately before resuming any Run.

When an essential destination (run state, the Goodfetch home holding the Usage ledger and Politeness file, or an applicable WARC output folder) reaches `critical`, affected Runs stop admitting new work and reach a safe stop while unaffected Runs continue; a Page under a person's control keeps the handback rule until release unless an essential write fails first, while a page waiting in a Human pause with nobody on it ends with its Run without inferring approval. A durably recorded stop commits the Run's final batch into its run state (`run.sqlite` in the default per-run layout), reports `stopped` / `incomplete` through progress, Run reads, and `run_stopped_by_storage`, and stays stopped until an explicit resume passes a fresh storage check. If the final stop write itself fails, the waiting call receives `resources_exhausted`, progress and Run reads report the Run as interrupted (`running` with `writer: none`, or `run_interrupted` on reopen) with no `run_stopped_by_storage` entry. After a confirmed stop, the run state (`run.sqlite` in the default per-run layout) holds the recoverable evidence independently of any optional Checkpoint copy, and `run.checkpoint` evaluates storage at its own target destination (succeeding on a separate healthy filesystem and refusing a critical target without writing a copy).

## The age notice

An executable more than three months past its own release date prints one line a day on stderr. The line says that newer versions carry security fixes and a current Chrome, and gives the upgrade command. It compares dates only and makes no network call. It never appears in `--json` output or on a protocol stream, and the Daemon process `daemon start` launches in the background, which has no terminal, does not print it. `daemon run` prints it when it starts, at most once a day, so it shows in the platform's logs above. The day it was last shown is kept per user in the Goodfetch home.

To turn it off, set `version.age_notice` to `false` in the user configuration or in an Operator policy. Both are files in the per-major folder of the Goodfetch home whose `logs` folder the table above names: the user configuration is `configuration.toml` there, such as `~/.local/share/goodfetch/1/configuration.toml` on Linux for major 1 (the folder is `0.4` during the `0.4` previews), and the Operator policy is `operator-policy.toml` beside it, such as `~/.local/share/goodfetch/1/operator-policy.toml`. A settings file starts with its format's version, so a new file holds:

```toml
version = "0.1"

[settings.version]
age_notice = false
```

In a file that already exists, keep its `version` line and add the `[settings.version]` table.

A Run reads both files once, when it starts, and keeps the values it resolved until it ends. A change to either file, whether you edit it by hand or the engine writes it (`config.policy_write`, `config.user_write`), a tightened Operator policy cap included, reaches the next Run, not the Runs already going.

The engine keeps one copy of the machine's settings, the Operator policy and user configuration, for what serves every Run at once: the Resource governor's samples, the Audit log's retention, the managed Limits and the deadline of a forwarded call. It reads them when it starts, again whenever it writes either file itself, and again whenever it reads them for something else, such as a Run's start or `config explain`. So the engine's own write is seen at once, by the next sample and the next Audit log entry, while a hand edit is seen at the engine's next read of the files, when the next Run starts at the latest.
