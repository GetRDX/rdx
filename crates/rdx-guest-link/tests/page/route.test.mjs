// The page's reading of the protected relay's handout (`page/route.js`): what counts as a handout, and the
// direct machine's address the page then dials. docs/superpowers/specs/2026-11-23-guest-route-handout-design.md
// is the contract: §3.1 the ticket's text form, §5.3 the answer, §9.3 the checks the page makes.
import assert from "node:assert/strict";
import { test } from "node:test";

import { readHandout } from "../../page/route.js";

// §3.3's vector: the guest's ticket and the host's, which differ in the side byte alone.
const GUEST_TICKET =
  "UkRYLVJPVVRFLVRLVC8xAAKLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9" +
  "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAFKiGmuJ" +
  "ZfPG5r5PaWuSPbOEmtMVPpnGWhHKaFWZc0FknnjweUSFBs3zmF-fyKvQqR0IRqpHdHas6t19xXe70Qg";
const HOST_TICKET =
  "UkRYLVJPVVRFLVRLVC8xAAGLsE4cG4Pd3zEfW83ffFDt48CAL0fseW4qExz0EpjZ83BxcnN0dXZ3eHl6e3x9" +
  "fn9QUVJTVFVWV1hZWltcXV5fT9CZzNR9eJPf6ewkQU7LDZtUICMqrTDZHEZb4zy-ZcQAAAGjGFxQAHWkQb9b" +
  "npYy5Mih5V4AWesmYTA1cTLXvMbeLGv_mVf-O2clP5cwROxBQKCbydGv7_0lTq_xK3-pWsICqmX_ww8";
const AUTHORITY = "203.0.113.7";
const HANDOUT = { v: 1, t: "handout", authority: AUTHORITY, ticket: GUEST_TICKET };
const SECURE = { isSecure: true, id: "LINK" };
const text = (message) => (typeof message === "string" ? message : JSON.stringify(message));
const read = (message, page = SECURE) => readHandout(text(message), page);
// A DNS name of `length` characters (from 194 on): three labels of 63, then the rest.
const nameOf = (length) => `${"a".repeat(63)}.${"b".repeat(63)}.${"c".repeat(63)}.${"d".repeat(length - 192)}`;

test("a handout is the direct machine's url and the 185 bytes of the guest's ticket", () => {
  const handout = read(HANDOUT);
  assert.equal(handout.url, "wss://203.0.113.7/g/LINK?side=guest");
  assert.deepEqual([...handout.ticket], [...Buffer.from(GUEST_TICKET, "base64url")]);
  assert.equal(handout.ticket.length, 185);
  assert.equal(read({ ...HANDOUT, later: { nested: [1] } })?.url, handout.url, "an unknown field is ignored");
  assert.equal(read(HANDOUT, { isSecure: false, id: "LINK" }).url, "ws://203.0.113.7/g/LINK?side=guest", "an http page dials ws");
});

test("an authority is kept only in a browser's own spelling of host and port", () => {
  const kept = [
    ["an IPv4 address", AUTHORITY, SECURE],
    ["a port", "203.0.113.7:8443", SECURE],
    ["a bracketed IPv6 address", "[2001:db8::1]:8443", SECURE],
    ["a DNS name", "direct.example", SECURE],
    ["443 on an http page, where it is not the default", "203.0.113.7:443", { isSecure: false, id: "LINK" }],
    ["255 characters", nameOf(255), SECURE],
  ];
  for (const [name, authority, page] of kept) {
    assert.equal(read({ ...HANDOUT, authority }, page)?.url, `${page.isSecure ? "wss" : "ws"}://${authority}/g/LINK?side=guest`, name);
  }
  const refused = [
    ["user information", "user@203.0.113.7"],
    ["a password", "user:pass@203.0.113.7"],
    ["a path", "203.0.113.7/x"],
    ["a query", "203.0.113.7?x"],
    ["a fragment", "203.0.113.7#x"],
    ["the default port spelled out", "203.0.113.7:443"],
    ["upper case", "Direct.Example"],
    ["an IPv6 address unbracketed", "2001:db8::1"],
    ["an IPv6 address the browser spells shorter", "[2001:db8:0::1]"],
    ["not a host", "[2001:db8::1"],
    ["a space", "direct example"],
    ["nothing", ""],
    ["256 characters", nameOf(256)],
    ["not a string", 7],
  ];
  for (const [name, authority] of refused) {
    assert.equal(read({ ...HANDOUT, authority }), null, name);
  }
});

test("a ticket is the guest's, in its strict text form, or there is no handout", () => {
  const swap = (at, char) => GUEST_TICKET.slice(0, at) + char + GUEST_TICKET.slice(at + 1);
  const refused = [
    ["the host's ticket", HOST_TICKET],
    ["246 characters", GUEST_TICKET.slice(0, -1)],
    ["248 characters", GUEST_TICKET + "A"],
    ["padding", GUEST_TICKET.slice(0, -1) + "="],
    ["a character of base64, not base64url", swap(10, "+")],
    ["a final character with bits past the 185th byte", swap(246, "h")],
    ["another magic", swap(0, "V")],
    ["not a string", 185],
    ["missing", undefined],
  ];
  for (const [name, ticket] of refused) {
    assert.equal(read({ ...HANDOUT, ticket }), null, name);
  }
});

test("an answer that is not a handout under the relay's text rules is no handout", () => {
  const refused = [
    ["no-handout", { v: 1, t: "no-handout" }],
    ["another v", { ...HANDOUT, v: 2 }],
    ["another kind", { ...HANDOUT, t: "carrier" }],
    ["no kind", { v: 1, authority: AUTHORITY, ticket: GUEST_TICKET }],
    ["a duplicate key", `{"v":1,"t":"handout","authority":"${AUTHORITY}","authority":"198.51.100.1","ticket":"${GUEST_TICKET}"}`],
    ["over 1024 bytes", { ...HANDOUT, padding: "x".repeat(800) }],
    ["not JSON", "handout"],
    ["not an object", `["handout"]`],
    ["null", "null"],
  ];
  for (const [name, message] of refused) {
    assert.equal(read(message), null, name);
  }
});

test("private IP literals are refused on secure non-rig pages and allowed on rig or insecure pages", () => {
  // Built from octets/segments (as dial/direct.rs does) so committed tests carry no literal private IPs.
  const v4 = (...octets) => octets.join(".");
  const mapped = (a, b, c, d) =>
    `[::ffff:${((a << 8) | b).toString(16)}:${((c << 8) | d).toString(16)}]`;
  const v6 = (head, tail) => `[${head.toString(16)}::${tail.toString(16)}]`;

  const privateAuthorities = [
    v4(127, 0, 0, 1),
    `${v4(127, 0, 0, 1)}:8443`,
    v4(0, 0, 0, 0),
    v4(0, 1, 2, 3),
    v4(10, 0, 0, 1),
    v4(172, 16, 0, 1),
    `${v4(172, 31, 255, 254)}:8443`,
    v4(192, 168, 1, 1),
    v4(100, 64, 0, 1),
    v4(100, 127, 255, 255),
    v4(169, 254, 10, 10),
    "[::1]",
    "[::]:8443",
    v6(0xfc00, 1),
    v6(0xfdff, 1),
    v6(0xfe80, 1),
    v6(0xfebf, 1),
    mapped(127, 0, 0, 1),
    mapped(10, 0, 0, 1),
    mapped(100, 64, 0, 1),
    mapped(169, 254, 0, 1),
    "localhost",
    "localhost:8443",
    "sub.localhost",
    "a.b.localhost:8443",
  ];
  for (const authority of privateAuthorities) {
    assert.equal(read({ ...HANDOUT, authority }, { isSecure: true, id: "LINK" }), null, `secure rejects ${authority}`);
    assert.equal(
      read({ ...HANDOUT, authority }, { isSecure: true, id: "LINK", isRig: true })?.url,
      `wss://${authority}/g/LINK?side=guest`,
      `rig accepts ${authority}`,
    );
    assert.equal(
      read({ ...HANDOUT, authority }, { isSecure: false, id: "LINK" })?.url,
      `ws://${authority}/g/LINK?side=guest`,
      `http accepts ${authority}`,
    );
  }
  const publicAuthorities = [
    "192.0.2.1",
    "198.51.100.7:8443",
    v4(172, 32, 0, 1),
    v4(100, 128, 0, 1),
    v4(100, 63, 255, 255),
    v4(192, 169, 0, 1),
    v4(169, 255, 0, 1),
    "[2001:db8::1]",
    v6(0xfec0, 1),
    mapped(192, 0, 2, 1),
    "direct.example",
  ];
  for (const authority of publicAuthorities) {
    assert.equal(
      read({ ...HANDOUT, authority }, SECURE)?.url,
      `wss://${authority}/g/LINK?side=guest`,
      `secure accepts ${authority}`,
    );
  }
});
