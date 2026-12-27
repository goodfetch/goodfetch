import { once } from "node:events";
import { createServer, type IncomingHttpHeaders } from "node:http";
import { TestSupportError } from "./errors.ts";

interface Delivery {
  readonly rawBody: string;
  readonly headers: IncomingHttpHeaders;
}

/** Capture the Daemon's POST unchanged so each platform can consume the original payload. */
export async function startWebhookReceiver(): Promise<{
  readonly url: string;
  firstDelivery(): Promise<Delivery & { readonly body: Record<string, unknown> }>;
  close(): Promise<void>;
}> {
  const first = Promise.withResolvers<Delivery>();
  const server = createServer((request, response) => {
    const chunks: Buffer[] = [];
    request.on("data", (chunk: Buffer) => chunks.push(chunk));
    request.on("end", () => {
      first.resolve({ rawBody: Buffer.concat(chunks).toString("utf8"), headers: request.headers });
      response.writeHead(200, { "Content-Type": "application/json" });
      response.end('{"ok":true}');
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (address === null || typeof address === "string") {
    server.close();
    throw new TestSupportError("integration_harness_failed", "failed to bind webhook receiver");
  }
  return {
    url: `http://127.0.0.1:${address.port}/webhook`,
    async firstDelivery() {
      const timer = setTimeout(() => {
        first.reject(
          new TestSupportError(
            "integration_harness_failed",
            "timed out waiting for Daemon webhook",
          ),
        );
      }, 15_000);
      try {
        const delivery = await first.promise;
        const body: unknown = JSON.parse(delivery.rawBody);
        if (typeof body !== "object" || body === null || Array.isArray(body)) {
          throw new TestSupportError("integration_harness_failed", "expected a webhook object");
        }
        return { ...delivery, body: Object.fromEntries(Object.entries(body)) };
      } finally {
        clearTimeout(timer);
      }
    },
    close: () => new Promise<void>((resolve) => server.close(() => resolve())),
  };
}
