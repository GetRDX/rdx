// The direct route's handout, the page's side (docs/superpowers/specs/2026-11-23-guest-route-handout-design.md
// §3.1, §5.3, §9.3): how the page asks the protected relay for one, what counts as one, and where it then dials.
// Nothing here touches the page: guest.js keeps the session's states. The page checks the ticket's form only;
// the direct machine alone verifies its signature.
import { readText } from "./datagram.js";

/// How long the page waits for the relay's answer to its ask, for the direct machine's socket to open, and then
/// for the host's first message on it (§9.3, §12).
export const HANDOUT_ASK_WAIT_MS = 7_000;
export const DIRECT_OPEN_WAIT_MS = 4_000;
export const DIRECT_ANSWER_WAIT_MS = 8_000;

const TICKET_BYTES = 185;
const TICKET_TEXT = /^[A-Za-z0-9_-]{247}$/;
const TICKET_MAGIC = "RDX-ROUTE-TKT/1\0";
const GUEST_SIDE = 0x02;
const AUTHORITY_LIMIT = 255;
const BASE64URL = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// The page's ask for a handout, as `fetch(url, init)` takes it: a POST with the one header that names the route,
/// sending no cookie, following no redirect and naming no referrer. `origin` is the page's own.
export function handoutAsk(origin, id, signal) {
  return {
    url: `${origin}/g/${encodeURIComponent(id)}?side=handout`,
    init: {
      method: "POST",
      headers: { "x-rdx-route": "1" },
      cache: "no-store",
      credentials: "omit",
      redirect: "error",
      referrerPolicy: "no-referrer",
      signal,
    },
  };
}

/// The handout in the body of a 200 answer, as `{ url, ticket }`: the direct machine's address to dial and the
/// 185 bytes the page sends first there. Null for anything else: a `no-handout`, a body the relay's text rules
/// refuse, an authority that is not a browser's own spelling, a private IP literal on a secure non-rig page, or
/// a ticket that is not the guest's.
export function readHandout(body, { isSecure, id, isRig = false }) {
  const message = readText(body);
  if (message?.t !== "handout") return null;
  const url = directUrl(message.authority, isSecure, id, isRig);
  const ticket = guestTicket(message.ticket);
  return url && ticket ? { url, ticket } : null;
}

function isPrivateV4(a, b, c, d) {
  return (
    a === 0 ||
    a === 10 ||
    a === 127 ||
    (a === 100 && (b & 0xc0) === 64) ||
    (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a >= 224 && a <= 239) ||
    (a === 255 && b === 255 && c === 255 && d === 255)
  );
}

function parseIpv6(text) {
  const halves = text.split("::");
  if (halves.length > 2) return null;
  const parsePart = (part) => {
    if (part === "") return [];
    const groups = part.split(":");
    const out = [];
    for (const group of groups) {
      if (!/^[0-9a-f]{1,4}$/.test(group)) return null;
      out.push(parseInt(group, 16));
    }
    return out;
  };
  const head = parsePart(halves[0]);
  if (head === null) return null;
  if (halves.length === 1) return head.length === 8 ? head : null;
  const tail = parsePart(halves[1]);
  if (tail === null) return null;
  const missing = 8 - head.length - tail.length;
  if (missing < 1) return null;
  return [...head, ...Array(missing).fill(0), ...tail];
}

function isPrivateV6(segs) {
  const isMapped =
    segs[0] === 0 &&
    segs[1] === 0 &&
    segs[2] === 0 &&
    segs[3] === 0 &&
    segs[4] === 0 &&
    segs[5] === 0xffff;
  if (isMapped) {
    return isPrivateV4(segs[6] >> 8, segs[6] & 0xff, segs[7] >> 8, segs[7] & 0xff);
  }
  const isUnspecified = segs.every((seg) => seg === 0);
  const isLoopback =
    segs[0] === 0 &&
    segs[1] === 0 &&
    segs[2] === 0 &&
    segs[3] === 0 &&
    segs[4] === 0 &&
    segs[5] === 0 &&
    segs[6] === 0 &&
    segs[7] === 1;
  const isUniqueLocal = (segs[0] & 0xfe00) === 0xfc00;
  const isLinkLocal = (segs[0] & 0xffc0) === 0xfe80;
  const isMulticast = (segs[0] & 0xff00) === 0xff00;
  return isUnspecified || isLoopback || isUniqueLocal || isLinkLocal || isMulticast;
}

/// Mirrors `dial/direct.rs:is_private_literal`: rejects loopback, unspecified, RFC 1918,
/// CGNAT/Tailscale shared space, link-local, multicast, broadcast, IPv6 ULA, private
/// IPv4-mapped IPv6 literals, and `localhost` / `*.localhost`.
export function isPrivateLiteral(hostname) {
  if (typeof hostname !== "string" || hostname === "") return true;
  const lower = hostname.toLowerCase();
  const trimmed = lower.replace(/\.+$/, "");
  if (trimmed === "localhost" || trimmed.endsWith(".localhost")) return true;
  if (lower.startsWith("[")) {
    if (!lower.endsWith("]")) return true;
    const segs = parseIpv6(lower.slice(1, -1));
    return segs === null ? true : isPrivateV6(segs);
  }
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(lower);
  if (!v4) return false;
  const octets = v4.slice(1).map((n) => Number(n));
  if (octets.some((n) => n > 255)) return false;
  return isPrivateV4(octets[0], octets[1], octets[2], octets[3]);
}

/// The direct machine's guest seat, or null unless `authority` is exactly what the browser makes of it as a
/// host and port, with no user information, and (on secure non-rig pages) not a private IP literal.
function directUrl(authority, isSecure, id, isRig) {
  if (typeof authority !== "string" || authority === "" || authority.length > AUTHORITY_LIMIT) return null;
  const scheme = isSecure ? "wss" : "ws";
  let parsed;
  try {
    parsed = new URL(`${scheme}://${authority}/`);
  } catch (_error) {
    return null;
  }
  if (parsed.host !== authority || parsed.username !== "" || parsed.password !== "") return null;
  if (isSecure && !isRig && isPrivateLiteral(parsed.hostname)) return null;
  return `${scheme}://${authority}/g/${encodeURIComponent(id)}?side=guest`;
}

/// The ticket's bytes from its text form, decoded strictly (no padding, and no bits set past the last byte),
/// or null unless they begin with the magic and name the guest's side.
function guestTicket(text) {
  if (typeof text !== "string" || !TICKET_TEXT.test(text)) return null;
  const bytes = new Uint8Array(TICKET_BYTES);
  let value = 0;
  let bits = 0;
  let at = 0;
  for (const char of text) {
    value = (value << 6) | BASE64URL.indexOf(char);
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      bytes[at] = (value >> bits) & 0xff;
      at += 1;
    }
    value &= (1 << bits) - 1;
  }
  if (value !== 0) return null;
  const hasMagic = [...TICKET_MAGIC].every((char, index) => bytes[index] === char.charCodeAt(0));
  return hasMagic && bytes[TICKET_MAGIC.length] === GUEST_SIDE ? bytes : null;
}
