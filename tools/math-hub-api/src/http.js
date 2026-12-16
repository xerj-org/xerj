export class HttpError extends Error {
  constructor(status, code, message) {
    super(message);
    this.name = "HttpError";
    this.status = status;
    this.code = code;
  }
}

const CORS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "GET, OPTIONS",
  "access-control-allow-headers": "Content-Type, Accept",
  "access-control-max-age": "86400",
};

export function jsonResponse(body, status = 200) {
  const headers = {
    "content-type": "application/json; charset=utf-8",
    "cache-control": status === 200 ? "public, max-age=60" : "no-store",
    ...CORS,
  };
  return new Response(JSON.stringify(body), { status, headers });
}

export function emptyResponse(status = 204) {
  return new Response(null, {
    status,
    headers: { "cache-control": "no-store", ...CORS },
  });
}

export function errorResponse(status, code, message) {
  const headers = {
    "content-type": "application/json; charset=utf-8",
    "cache-control": "no-store",
    ...CORS,
  };
  if (status === 405) headers.allow = "GET, OPTIONS";
  return new Response(JSON.stringify({ error: code, message }), { status, headers });
}
