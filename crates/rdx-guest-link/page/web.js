// Web Connect (docs/web-connect.md): the page opened from a computer on the account's page at
// getrdx.io. It is the guest page in another mode: it dials the relay's `/w/<host id>` with a
// grant the account service signed for this computer and for a browser key made in this tab, and
// a guest link's parts (the id, the secret, the choice of the app) play no part.

const HOST_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const RELAY = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)+(:[0-9]{1,5})?$/;
const GRANT_LEN = 206;
const KEY_LEN = 32;
// RFC 8410 PKCS#8 DER prefix for a 32-byte X25519 private key (48 bytes total).
const X25519_PKCS8_PREFIX = new Uint8Array([
  0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06,
  0x03, 0x2b, 0x65, 0x6e, 0x04, 0x22, 0x04, 0x20,
]);

export const WEB_REFUSAL = "This computer can't be opened from the web now.";

// The connection password (docs/web-connect.md, "The connection password").
export const PASSWORD_ASK = "This computer has a connection password. Type it to connect.";
export const PASSWORD_WRONG = "That isn't this computer's connection password. Type it again.";
export const PASSWORD_LENGTH = "A connection password has 8 to 256 characters.";
export const PASSWORD_CHECKING = "Checking the password…";
export const PASSWORD_PAUSED = "This computer takes no connection password for a while after several wrong ones. Its owner can end the pause on the computer.";

// What the account service's refusals say to the person (`web-connect`'s codes). Anything else
// reads as the one refusal.
const SENTENCES = {
  offline: "This computer is offline. It needs to be on and signed in to your RDX account.",
  disabled: "Web Connect is turned off on this computer.",
  host_signed_out: "This computer is no longer signed in to your RDX account.",
  no_time: "Your Web Connect time for this month is used up.",
  rate_limited: "Too many connections were started just now. Wait a few minutes and try again.",
  unknown_host: "This computer is no longer on your RDX account.",
  signed_out: "You're signed out. Sign in again from getrdx.io.",
  unavailable: "RDX can't be reached right now. Try again in a moment.",
  busy: "The connection service is busy right now. Try again in a moment.",
};

const HOST_PLATFORMS = new Set(["macos", "windows", "linux"]);

/// The page's Web Connect settings from its root element's data attributes: the computer's host
/// id, the relay (host[:port]), the same-origin path that hands out grants, whether the
/// computer last said it has a connection password ("1" or "0"), and optional host platform.
/// A page without a host id is a guest link's; one with any part missing or malformed is neither,
/// and opens nothing.
export function readWeb(dataset) {
  const host = dataset?.webHost;
  if (host === undefined) return null;
  const relay = dataset.webRelay;
  const grantPath = dataset.webGrant;
  const password = dataset.webPassword;
  const platform = typeof dataset.webPlatform === "string" && HOST_PLATFORMS.has(dataset.webPlatform)
    ? dataset.webPlatform
    : null;
  const isWhole = typeof host === "string" && HOST_ID.test(host)
    && typeof relay === "string" && RELAY.test(relay)
    && typeof grantPath === "string" && grantPath.startsWith("/") && !grantPath.startsWith("//")
    && (password === "1" || password === "0");
  return isWhole
    ? { host, relay, grantPath, password: password === "1", ...(platform ? { platform } : {}) }
    : { broken: true };
}

/// The relay's address for this computer, as the browser's side.
export function webSocketUrl(web, secure) {
  return `${secure ? "wss" : "ws"}://${web.relay}/w/${web.host}?side=guest`;
}

export function webSentence(reason) {
  return typeof reason === "string" && Object.hasOwn(SENTENCES, reason) ? SENTENCES[reason] : WEB_REFUSAL;
}

export function toBase64Url(bytes) {
  let text = "";
  for (const byte of bytes) text += String.fromCharCode(byte);
  return btoa(text).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function fromBase64Url(text) {
  if (typeof text !== "string" || !/^[A-Za-z0-9_-]*$/.test(text)) return null;
  const padded = text.replace(/-/g, "+").replace(/_/g, "/") + "=".repeat((4 - (text.length % 4)) % 4);
  let binary;
  try {
    binary = atob(padded);
  } catch (_error) {
    return null;
  }
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

/// Asks the site for a grant for this computer and `browserKey` (the public half of the tab's
/// key). `{ ok: true, grant, hostKey }`, or `{ ok: false, reason }` with the account service's
/// code, `unavailable` for anything the page cannot read.
export async function fetchGrant({ fetch, web, browserKey }) {
  let response;
  try {
    response = await fetch(web.grantPath, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ host: web.host, browser_key: toBase64Url(browserKey) }),
    });
  } catch (_error) {
    return { ok: false, reason: "unavailable" };
  }
  let body = null;
  try {
    body = await response.json();
  } catch (_error) {
    body = null;
  }
  if (!response.ok) {
    const reason = typeof body?.error === "string" ? body.error : "unavailable";
    return { ok: false, reason };
  }
  const grant = fromBase64Url(body?.grant);
  const hostKey = fromBase64Url(body?.host_key);
  if (grant?.length !== GRANT_LEN || hostKey?.length !== KEY_LEN) {
    return { ok: false, reason: "invalid" };
  }
  return { ok: true, grant, hostKey };
}

/// Generates an ephemeral X25519 browser key pair using WebCrypto when supported so Web Connect
/// can overlap `fetchGrant` with WASM initialization. The exported PKCS#8 buffer is wiped
/// immediately, and the caller MUST call `wipe()` as soon as `privateKey` is handed to WASM (or
/// on abort/error). Returns null when WebCrypto X25519 is unavailable.
export async function makeBrowserKey(subtle = globalThis.crypto?.subtle) {
  if (!subtle || typeof subtle.generateKey !== "function" || typeof subtle.exportKey !== "function") {
    return null;
  }
  let pkcs8 = null;
  try {
    const pair = await subtle.generateKey({ name: "X25519" }, true, ["deriveBits"]);
    const [rawPublic, exportedPrivate] = await Promise.all([
      subtle.exportKey("raw", pair.publicKey),
      subtle.exportKey("pkcs8", pair.privateKey),
    ]);
    const publicKey = new Uint8Array(rawPublic);
    pkcs8 = new Uint8Array(exportedPrivate);
    if (publicKey.length !== KEY_LEN || pkcs8.length !== X25519_PKCS8_PREFIX.length + KEY_LEN) {
      return null;
    }
    for (let i = 0; i < X25519_PKCS8_PREFIX.length; i += 1) {
      if (pkcs8[i] !== X25519_PKCS8_PREFIX[i]) return null;
    }
    const privateKey = pkcs8.slice(X25519_PKCS8_PREFIX.length);
    return {
      publicKey,
      privateKey,
      wipe() {
        privateKey.fill(0);
      },
    };
  } catch (_error) {
    return null;
  } finally {
    pkcs8?.fill(0);
  }
}
