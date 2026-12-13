// Cloudflare Workers Free (`workerd`) entry point backed by `@cap.js/server@4.0.5`
// (#4637). Serves `/<site_key>/challenge`, `/<site_key>/redeem`, and fail-closed
// constant-time `POST /<site_key>/siteverify` using `PROVING_GROUND_CAP_SECRET`,
// backed by Cloudflare D1 (`env.CAP_DB`) in production or an in-memory Map in
// hermetic tests.
import Cap from "@cap.js/server";

const fallbackChallenges = new Map();
const fallbackTokens = new Map();
let schemaInitialized = false;

const CORS_HEADERS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "POST, OPTIONS",
  "access-control-allow-headers": "content-type",
};

function jsonResponse(body, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "content-type": "application/json; charset=utf-8",
      ...CORS_HEADERS,
    },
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

async function ensureD1Schema(db) {
  if (schemaInitialized) {
    return;
  }
  await db
    .prepare(
      "CREATE TABLE IF NOT EXISTS cap_challenges (token TEXT PRIMARY KEY, data TEXT NOT NULL, expires INTEGER NOT NULL)",
    )
    .run();
  await db
    .prepare(
      "CREATE TABLE IF NOT EXISTS cap_tokens (token_key TEXT PRIMARY KEY, expires INTEGER NOT NULL)",
    )
    .run();
  schemaInitialized = true;
}

function createStorage(env) {
  const db = env.CAP_DB;
  if (db && typeof db.prepare === "function") {
    return {
      challenges: {
        async store(token, challengeData) {
          await ensureD1Schema(db);
          await db
            .prepare(
              "INSERT OR REPLACE INTO cap_challenges (token, data, expires) VALUES (?, ?, ?)",
            )
            .bind(token, JSON.stringify(challengeData), challengeData.expires)
            .run();
        },
        async read(token) {
          await ensureD1Schema(db);
          const row = await db
            .prepare("SELECT data FROM cap_challenges WHERE token = ?")
            .bind(token)
            .first();
          return row ? JSON.parse(row.data) : null;
        },
        async delete(token) {
          await ensureD1Schema(db);
          await db.prepare("DELETE FROM cap_challenges WHERE token = ?").bind(token).run();
        },
        async deleteExpired() {
          await ensureD1Schema(db);
          await db.prepare("DELETE FROM cap_challenges WHERE expires < ?").bind(Date.now()).run();
        },
      },
      tokens: {
        async store(tokenKey, expires) {
          await ensureD1Schema(db);
          await db
            .prepare("INSERT OR REPLACE INTO cap_tokens (token_key, expires) VALUES (?, ?)")
            .bind(tokenKey, expires)
            .run();
        },
        async get(tokenKey) {
          await ensureD1Schema(db);
          const row = await db
            .prepare("SELECT expires FROM cap_tokens WHERE token_key = ?")
            .bind(tokenKey)
            .first();
          return row ? Number(row.expires) : null;
        },
        async delete(tokenKey) {
          await ensureD1Schema(db);
          await db.prepare("DELETE FROM cap_tokens WHERE token_key = ?").bind(tokenKey).run();
        },
        async deleteExpired() {
          await ensureD1Schema(db);
          await db.prepare("DELETE FROM cap_tokens WHERE expires < ?").bind(Date.now()).run();
        },
      },
    };
  }
  return {
    challenges: {
      async store(token, challengeData) {
        fallbackChallenges.set(token, challengeData);
      },
      async read(token) {
        return fallbackChallenges.get(token) ?? null;
      },
      async delete(token) {
        fallbackChallenges.delete(token);
      },
      async deleteExpired() {
        const now = Date.now();
        for (const [token, data] of fallbackChallenges.entries()) {
          if (data.expires < now) {
            fallbackChallenges.delete(token);
          }
        }
      },
    },
    tokens: {
      async store(tokenKey, expires) {
        fallbackTokens.set(tokenKey, expires);
      },
      async get(tokenKey) {
        return fallbackTokens.get(tokenKey) ?? null;
      },
      async delete(tokenKey) {
        fallbackTokens.delete(tokenKey);
      },
      async deleteExpired() {
        const now = Date.now();
        for (const [key, expires] of fallbackTokens.entries()) {
          if (expires < now) {
            fallbackTokens.delete(key);
          }
        }
      },
    },
  };
}

function createCapInstance(env) {
  return new Cap({
    noFSState: true,
    disableAutoCleanup: true,
    storage: createStorage(env),
  });
}

function positiveInt(value, fallback) {
  const parsed = Number.parseInt(String(value ?? ""), 10);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : fallback;
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: CORS_HEADERS });
    }

    const url = new URL(request.url);
    const siteKey = env.CAP_SITE_KEY;
    const expectedSecret = env.PROVING_GROUND_CAP_SECRET;

    if (!siteKey || !expectedSecret) {
      return jsonResponse({ success: false, "error-codes": ["missing-input-secret"] }, 500);
    }

    const prefix = `/${siteKey}`;
    if (url.pathname === `${prefix}/challenge`) {
      if (request.method !== "POST") {
        return jsonResponse({ success: false, "error-codes": ["bad-request"] }, 405);
      }
      const cap = createCapInstance(env);
      const challenge = await cap.createChallenge({
        challengeCount: positiveInt(env.CAP_CHALLENGE_COUNT, 50),
        challengeSize: positiveInt(env.CAP_CHALLENGE_SIZE, 32),
        challengeDifficulty: positiveInt(env.CAP_CHALLENGE_DIFFICULTY, 4),
      });
      return jsonResponse(challenge, 200);
    }

    if (url.pathname === `${prefix}/redeem`) {
      if (request.method !== "POST") {
        return jsonResponse({ success: false, "error-codes": ["bad-request"] }, 405);
      }
      let payload;
      try {
        payload = await request.json();
      } catch {
        return jsonResponse({ success: false, message: "Invalid JSON body" }, 400);
      }
      const cap = createCapInstance(env);
      const redeemed = await cap.redeemChallenge({
        token: payload?.token,
        solutions: payload?.solutions,
      });
      return jsonResponse(redeemed, redeemed?.success ? 200 : 400);
    }

    if (url.pathname === `${prefix}/siteverify`) {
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
      const cap = createCapInstance(env);
      const verified = await cap.validateToken(token);
      return jsonResponse(
        verified?.success
          ? { success: true }
          : {
              success: false,
              "error-codes": ["invalid-input-response"],
            },
        200,
      );
    }

    return jsonResponse({ success: false, "error-codes": ["not-found"] }, 404);
  },
};
