---
title: n8n
description: Connect n8n workflows to the Daemon over a local Daemon, an Exposed Daemon or a tunnel.
---

# n8n

{/* products: collie */}
Goodfetch Collie's verified n8n community node (`@goodfetch/n8n-nodes-collie`) drives runs and subscribes to Notifications over the Daemon's HTTP listener (ADRs 0027, 0070, 0090 and 0095).
{/* end products */}
{/* products: foxhound */}
Goodfetch Foxhound's verified n8n community node (`@goodfetch/n8n-nodes-foxhound`) drives runs and subscribes to Notifications over the Daemon's HTTP listener (ADRs 0027, 0070, 0090 and 0095).
{/* end products */}

## Which setup reaches n8n

| Setup | Self-hosted n8n | n8n Cloud | Requirements |
|---|---|---|---|
| **Local Daemon** | Works | Does not reach | Enable the Daemon's HTTP listener on loopback or a reachable private address (`http://127.0.0.1:7801`). |
| **Exposed Daemon** | Works | Works | Expose the Daemon over TLS with a Bearer token (ADR 0017). |
| **Tunnel** | Works | Works | Expose the Daemon's HTTP listener over HTTPS through a tunnel with a Bearer token. |

## Install

Install the community node package in n8n:

{/* products: collie */}
```sh
npm install @goodfetch/n8n-nodes-collie
```
{/* end products */}
{/* products: foxhound */}
```sh
npm install @goodfetch/n8n-nodes-foxhound
```
{/* end products */}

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
