---
title: Activepieces
description: Connect Activepieces flows to the Daemon over a local Daemon, an Exposed Daemon or a tunnel.
---

# Activepieces

Goodfetch {{connection}}'s Activepieces piece (`{{executable}}`) drives runs and subscribes to Notifications over the Daemon's HTTP listener (ADRs 0027, 0070, 0090 and 0095).

## Which setup reaches Activepieces

| Setup | Self-hosted Activepieces | Activepieces Cloud | Requirements |
|---|---|---|---|
| **Local Daemon** | Works | Does not reach | Enable the Daemon's HTTP listener on loopback or a reachable private address (`http://127.0.0.1:7801`). |
| **Exposed Daemon** | Works | Works | Expose the Daemon over TLS with a Bearer token (ADR 0017). |
| **Tunnel** | Works | Works | Expose the Daemon's HTTP listener over HTTPS through a tunnel with a Bearer token. |

## Install

Install the Activepieces piece package:

```sh
npm install {{executable}}
```

## Actions and trigger

- `start-recipe` (`recipe.start`, detached)
- `start-catalog-run` (`catalog_run.start`, detached)
- `get-run-report` (`run.report`)
- `get-run-progress` (`run.progress`)
- `notification` trigger (`notification.subscribe` and `notification.unsubscribe`, verifying Standard Webhooks signatures and deduplicating by `event_id`)

## Equivalent SDK run

Every action calls the same engine operations as the SDK:

```ts
import { {{connection}} } from "{{npm}}";

const connection = await {{connection}}.connect();
const run = await connection.start();
const report = await run.finish();
if (!report.runId) {
  throw new Error("expected a runId");
}
await connection.close();
```
