// Cloudflare Workers Free (`workerd`) entry point for `capd@4.0.23` (#4637).
// Delegates `/<site_key>/challenge` and `/<site_key>/redeem` to `capd`'s
// workerd export and enforces fail-closed constant-time secret verification on
// `POST /<site_key>/siteverify` using `PROVING_GROUND_CAP_SECRET`.
import { createCapWorker } from "capd/workerd";

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });
}

function timingSafeEqualUtf8(left, right) {
  const encoder = new TextEncoder();
  const a = encoder.encode(left);
  const b = encoder.encode(right);
  if (a.length !== b.length) {
    return false;
  }
  let diff = 0;
  for (let i = 0; i < a.length; i += 1) {
    diff |= a[i] ^ b[i];
  }
  return diff === 0;
}

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    const siteKey = env.CAP_SITE_KEY;
    const expectedSecret = env.PROVING_GROUND_CAP_SECRET;

    if (!siteKey || !expectedSecret) {
      return jsonResponse({ success: false, "error-codes": ["missing-input-secret"] }, 500);
    }

    const siteverifyPath = `/${siteKey}/siteverify`;
    if (url.pathname === siteverifyPath) {
      if (request.method !== "POST") {
        return jsonResponse({ success: false, "error-codes": ["bad-request"] }, 405);
      }
      let payload;
      try {
        payload = await request.json();
      } catch {
        return jsonResponse({ success: false, "error-codes": ["bad-request"] }, 400);
      }
      const secret = typeof payload?.secret === "string" ? payload.secret : "";
      const token = typeof payload?.response === "string" ? payload.response : "";
      if (!secret || !timingSafeEqualUtf8(secret, expectedSecret)) {
        return jsonResponse({ success: false, "error-codes": ["invalid-input-secret"] }, 403);
      }
      if (!token) {
        return jsonResponse({ success: false, "error-codes": ["missing-input-response"] }, 200);
      }
      const cap = createCapWorker({ env, siteKey });
      const verified = await cap.verifyToken(token);
      return jsonResponse(
        verified?.success
          ? { success: true }
          : {
              success: false,
              "error-codes": verified?.["error-codes"] ?? ["invalid-input-response"],
            },
        200,
      );
    }

    const cap = createCapWorker({ env, siteKey });
    return cap.fetch(request, env, ctx);
  },
};
