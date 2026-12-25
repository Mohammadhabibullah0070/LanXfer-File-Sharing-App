// Cloudflare Worker that hands the LanXfer web client short-lived Cloudflare
// Realtime TURN credentials. The TURN key secret lives only in Worker secrets
// (TURN_KEY_ID and TURN_KEY_API_TOKEN), never in the public website code.
//
// Deploy from this folder:
//   npx wrangler deploy
//   npx wrangler secret put TURN_KEY_ID
//   npx wrangler secret put TURN_KEY_API_TOKEN

const ALLOWED_ORIGINS = new Set([
  "https://bilvro.vercel.app",
  "https://lanxfer-file-sharing-app-website.vercel.app",
  "null",
]);

const isAllowedOrigin = (origin) =>
  ALLOWED_ORIGINS.has(origin) ||
  /^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/.test(origin);

const TTL_SECONDS = 86400;

// Warm isolates can reuse Cloudflare's key-lookup cookie to skip repeated
// key lookups. Every request still returns fresh credentials.
let turnCookie;

async function generateIceServers(env) {
  const headers = {
    Authorization: `Bearer ${env.TURN_KEY_API_TOKEN}`,
    "Content-Type": "application/json",
  };
  if (turnCookie) headers["Cookie"] = turnCookie;

  const response = await fetch(
    `https://rtc.live.cloudflare.com/v1/turn/keys/${env.TURN_KEY_ID}/credentials/generate-ice-servers`,
    {
      method: "POST",
      headers,
      body: JSON.stringify({ ttl: TTL_SECONDS }),
    }
  );

  const setCookie = response.headers.get("Set-Cookie");
  if (setCookie) turnCookie = setCookie.split(";")[0];
  return response;
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const origin = request.headers.get("Origin");

    if (origin && !isAllowedOrigin(origin)) {
      return new Response("Forbidden", { status: 403 });
    }

    const headers = {
      "Cache-Control": "no-store",
      Vary: "Origin",
    };
    if (origin) {
      headers["Access-Control-Allow-Origin"] = origin;
      headers["Access-Control-Allow-Methods"] = "GET, OPTIONS";
      headers["Access-Control-Allow-Headers"] = "Content-Type";
    }

    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers });
    }
    if (request.method !== "GET" || url.pathname !== "/turn-credentials") {
      return new Response("Not found", { status: 404, headers });
    }
    if (!env.TURN_KEY_ID || !env.TURN_KEY_API_TOKEN) {
      return new Response("TURN key not configured", { status: 503, headers });
    }

    try {
      const upstream = await generateIceServers(env);
      if (!upstream.ok) {
        return new Response("Failed to generate TURN credentials", {
          status: 502,
          headers,
        });
      }
      const data = await upstream.json();
      return new Response(JSON.stringify({ iceServers: data.iceServers || [] }), {
        status: 200,
        headers: { ...headers, "Content-Type": "application/json" },
      });
    } catch (_) {
      return new Response("Failed to generate TURN credentials", {
        status: 502,
        headers,
      });
    }
  },
};
