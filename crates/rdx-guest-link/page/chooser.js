// The choice between the RDX app and the browser, for a page that is opened from a link the apps
// can open. It runs before the page connects: a guest link has one seat, and the app may want it.
// Its warning before the route without the proxy is also the one the page shows in mid-session.

const APP_WAIT_MS = 1500;
const CHOOSE_TEXT = "Open this screen share";

/// The two routes a page can connect by: through Cloudflare's protective network, or without it.
export const PROXIED = "proxied";
export const UNPROXIED = "unproxied";

// Draft words: Design reviews them. They must keep the facts of the route-choice scope (§4).
export const UNPROXIED_LABEL = "Connect directly…";
const WARNING_TITLE = "Connect directly?";
const WARNING_DETAILS = [
  "This sends the picture and sound straight to RDX's relay server, without Cloudflare's protective network in between. It can make the screen respond faster, depending on where you are.",
  "Your internet address then reaches the relay server directly instead of through Cloudflare, so the relay's hosting provider can see it too. On either relay route, RDX's relay and the person who sent this link can see your address. The computer you're viewing cannot unless you and the host later allow direct peer-to-peer.",
  "On either route the screen, sound and input stay encrypted between this browser and that computer. If connecting directly doesn't work, the session carries on over the protected route.",
];
export const PROTECTED_LABEL = "Use the protected route";
const CONFIRM_LABEL = "Connect directly";
const MISSING_TEXT = "RDX didn't open. If it isn't installed, get it at getrdx.io.";
// Under the first card, wherever there is a route to choose (#753 D4): the address facts of both routes, R4(a)'s
// settled sentence. The relay's hosting provider sees the address on the direct route only, so only the warning
// names it, as a category and never as a company (owner's answer to Q44, 2026-11-24).
const ADDRESS_FACTS = "On either relay route, RDX's relay and the person who sent this link can see your internet address. The computer you're viewing cannot unless you and the host later allow direct peer-to-peer.";
// After a fallback to the protected route, or a move that could not be made (W1 of the handout spec, §10.2), and
// the indicator of a session on the direct route (W2). These three lines are Design's, settled word for word.
export const FALLBACK_NOTICE = "Connecting directly didn't work, so this session uses the protected route.";
export const DIRECT_INDICATOR = "Connected directly";

/// Where the app takes a guest link: the splice's `host` (host[:port], as the page was served
/// from) says where the app dials, as the app's parser reads it. A custom scheme can be claimed
/// by any other app, so a universal link is preferred once the apps support them.
export function deepLink(host, id, secret) {
  return `rdx://guest/${host}/g/${encodeURIComponent(id)}#${secret}`;
}

/// Whether the page has been left (hidden, or lost focus) since it started to watch: what a
/// browser does when the system opens an app.
export function watchLeaving(doc, win) {
  let hasLeft = false;
  const left = () => {
    hasLeft = true;
  };
  doc.addEventListener("visibilitychange", left);
  win.addEventListener("blur", left);
  return {
    hasLeft: () => hasLeft,
    stop() {
      doc.removeEventListener("visibilitychange", left);
      win.removeEventListener("blur", left);
    },
  };
}

/// Shows the warning before the route without the proxy, the same at connect and in mid-session, and calls
/// `chose(route)` once the person has chosen: "Connect directly" gives `UNPROXIED`, and "Use the protected
/// route", which comes first, is focused and is what Escape runs, gives `PROXIED`. A card shown over it calls
/// nothing.
export function warnOfDirectRoute(showCard, chose) {
  const protectedRoute = { label: PROTECTED_LABEL, isPrimary: true, isCancel: true, run: () => chose(PROXIED) };
  const confirm = { label: CONFIRM_LABEL, isPrimary: false, run: () => chose(UNPROXIED) };
  showCard(WARNING_TITLE, [protectedRoute, confirm], WARNING_DETAILS);
}

/// Shows the choice and resolves, once the person has chosen, with the route the page connects by:
/// `PROXIED` or `UNPROXIED`.
///
/// `showCard(text, actions, details)` shows a card whose actions are `{ label, isPrimary, isCancel, run }`
/// (`isCancel` is what Escape runs) and whose `details` are paragraphs under its message; `navigate(url)`
/// leaves for the app; `hasLeft()` says whether the page was left since; `wait(ms)` resolves after a while.
/// `offersApp` and `offersUnproxied` say which choices the page offers. Nothing resolves, so nothing is
/// dialled, until the person has pressed an action that chooses.
export function chooseHowToOpen({ host, id, secret, offersApp, offersUnproxied, showCard, hideCard, navigate, hasLeft, wait }) {
  return new Promise((resolve) => {
    const choose = (route) => () => {
      hideCard();
      resolve(route);
    };
    const browser = {
      label: "Continue in browser",
      isPrimary: !offersApp,
      run: choose(PROXIED),
    };
    const unproxied = {
      label: UNPROXIED_LABEL,
      isPrimary: false,
      run: () => warnOfDirectRoute(showCard, (route) => choose(route)()),
    };
    const inBrowser = offersUnproxied ? [browser, unproxied] : [browser];
    const app = {
      label: "Open in RDX",
      isPrimary: true,
      async run() {
        navigate(deepLink(host, id, secret));
        await wait(APP_WAIT_MS);
        if (!hasLeft()) {
          showCard(MISSING_TEXT, inBrowser);
        }
      },
    };
    showCard(CHOOSE_TEXT, offersApp ? [app, ...inBrowser] : inBrowser, offersUnproxied ? [ADDRESS_FACTS] : []);
  });
}
