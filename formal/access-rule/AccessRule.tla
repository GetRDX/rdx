---- MODULE AccessRule ----
(***************************************************************************
 * Model of RDX's host Tailscale access rule and open-session watch.
 *
 * Code this describes (one step here = one indivisible step there):
 *   crates/rdx-session/src/access.rs
 *     Capability::of          — CapMap shape → Capability
 *     decide                  — Origin × Capability → admit or Denial
 *   crates/rdx-session/src/connection.rs
 *     ConnectionIdentity::origin  — same node ids ⇒ ThisComputer
 *     Verdict::for_role / by_rule — Host judges; Viewer never judges
 *   crates/rdx-session/src/tailscale.rs
 *     fails_identity / shown  — identity before CapMap; fail ⇒ no PeerView
 *   crates/rdx-session/src/access/watch.rs
 *     Watch::rechecked        — Peer / IdentityLost / Unanswered → Revoked?
 *     UNANSWERED_LIMIT = 3
 *
 * Not modeled: LAN pairing (the other way in), wall-clock vouching timeout,
 * notification-bus extra looks that return Unanswered (dropped, not counted),
 * CapMap JSON bytes beyond the shapes Capability::of distinguishes,
 * the Refused wire frame, host saved files (they are not read for decide).
 ***************************************************************************)

EXTENDS Naturals, Sequences, TLC

CONSTANTS
  UNANSWERED_LIMIT   \* watch.rs: 3

ASSUME UNANSWERED_LIMIT = 3

\* ---- Values that name the code's enums ---------------------------------

Origin == {"ThisComputer", "AnotherDevice"}

Capability == {"Full", "Absent", "NotUnderstood"}

\* Whois CapMap shapes Capability::of distinguishes (access.rs).
CapMapShape == {
  "NullMap",           \* Value::Null → Absent
  "NonObject",         \* not an object → NotUnderstood
  "NoKey",             \* object without getrdx.io/cap/rdx → Absent
  "KeyNull",           \* key → null → Full
  "KeyEmptyObjects",   \* key → [ {}, ... ] → Full
  "KeyOther"           \* any other value → NotUnderstood
}

\* Identity outcomes before CapMap is consulted (tailscale.rs shown/fails_identity).
Identity == {
  "Ok",            \* approved, untagged, same owner, address matches, …
  "Tagged",
  "Shared",
  "Expired",
  "OtherUser",
  "Unauthorized",  \* machine_authorized false / local not true, etc.
  "Unreadable"     \* parse failure / whois unanswered at admission
}

Role == {"Host", "Viewer"}

\* Session after a host admitted; Ended reasons mirror AccessEnd / Revoked.
Session == {"None", "Open", "EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}

Denial == {"ThisComputer", "NotGranted", "GrantNotUnderstood", "Unauthorized"}

Check == {"PeerFull", "PeerAbsent", "PeerNotUnderstood", "IdentityLost", "Unanswered"}

\* ---- Capability::of (access.rs) ----------------------------------------

CapabilityOf[shape \in CapMapShape] ==
  CASE shape = "NullMap"         -> "Absent"
    [] shape = "NonObject"       -> "NotUnderstood"
    [] shape = "NoKey"           -> "Absent"
    [] shape = "KeyNull"         -> "Full"
    [] shape = "KeyEmptyObjects" -> "Full"
    [] shape = "KeyOther"        -> "NotUnderstood"

\* ---- decide (access.rs) ------------------------------------------------

Decide(origin, capability) ==
  CASE origin = "ThisComputer" -> "ThisComputer"
    [] /\ origin = "AnotherDevice"
       /\ capability = "Full"
       -> "Admit"
    [] /\ origin = "AnotherDevice"
       /\ capability = "Absent"
       -> "NotGranted"
    [] /\ origin = "AnotherDevice"
       /\ capability = "NotUnderstood"
       -> "GrantNotUnderstood"

\* ---- Host admission after identity (connection.rs Verdict::by_rule) ----
\* Identity failure never reaches decide (shown returns None).

HostAdmit(identity, origin, capability) ==
  IF identity # "Ok"
  THEN "Unauthorized"
  ELSE Decide(origin, capability)

\* Viewer never calls decide (Verdict::for_role Role::Viewer).
ViewerAdmit(identity) ==
  IF identity # "Ok" THEN "Unauthorized" ELSE "Admit"

\* ---- Watch::rechecked (access/watch.rs) --------------------------------
\* WATCHED origin is always AnotherDevice for an open session.

Rechecked(unanswered, check) ==
  CASE check = "IdentityLost" ->
         [revoked |-> "IdentityLost", unanswered |-> unanswered]
    [] check = "Unanswered" ->
         LET n == unanswered + 1 IN
         IF n >= UNANSWERED_LIMIT
         THEN [revoked |-> "Unverifiable", unanswered |-> n]
         ELSE [revoked |-> "None", unanswered |-> n]
    [] check \in {"PeerFull", "PeerAbsent", "PeerNotUnderstood"} ->
         LET cap == CASE check = "PeerFull" -> "Full"
                      [] check = "PeerAbsent" -> "Absent"
                      [] OTHER -> "NotUnderstood"
             decision == Decide("AnotherDevice", cap)
         IN IF decision = "Admit"
            THEN [revoked |-> "None", unanswered |-> 0]
            ELSE [revoked |-> "NotGranted", unanswered |-> 0]

\* ---- State -------------------------------------------------------------

VARIABLES
  role,            \* which end this computer is on the connection
  identity,        \* last whois identity outcome at admission
  origin,          \* ThisComputer iff verified node ids match
  capMap,          \* CapMap shape from whois (only meaningful when identity Ok)
  capability,      \* Capability::of(capMap)
  admission,       \* result of HostAdmit / ViewerAdmit
  session,         \* None | Open | Ended…
  unanswered,      \* consecutive Unanswered rechecks while Open
  lastCheck,       \* most recent watch Check, or "None"
  stepKind         \* Init | AdmitAttempt | Recheck | Idle

vars == <<role, identity, origin, capMap, capability, admission,
          session, unanswered, lastCheck, stepKind>>

TypeOK ==
  /\ role \in Role
  /\ identity \in Identity
  /\ origin \in Origin
  /\ capMap \in CapMapShape
  /\ capability \in Capability
  /\ admission \in {"None"} \cup {"Admit"} \cup Denial
  /\ session \in Session
  /\ unanswered \in 0..UNANSWERED_LIMIT
  /\ lastCheck \in Check \cup {"None"}
  /\ stepKind \in {"Init", "AdmitAttempt", "Recheck", "Idle"}

Init ==
  /\ role = "Host"
  /\ identity = "Ok"
  /\ origin = "AnotherDevice"
  /\ capMap = "NoKey"
  /\ capability = "Absent"
  /\ admission = "None"
  /\ session = "None"
  /\ unanswered = 0
  /\ lastCheck = "None"
  /\ stepKind = "Init"

\* One admission attempt: pick role, identity, origin, CapMap; apply the rule.
AdmitAttempt ==
  /\ session = "None"
  /\ \E r \in Role, id \in Identity, o \in Origin, shape \in CapMapShape :
       /\ role' = r
       /\ identity' = id
       /\ origin' = o
       /\ capMap' = shape
       /\ capability' = CapabilityOf[shape]
       /\ IF r = "Host"
          THEN admission' = HostAdmit(id, o, CapabilityOf[shape])
          ELSE admission' = ViewerAdmit(id)
       /\ IF admission' = "Admit"
          THEN session' = "Open"
          ELSE session' = "None"
       /\ unanswered' = 0
       /\ lastCheck' = "None"
       /\ stepKind' = "AdmitAttempt"

\* One watch look while the session is open (host only; viewer keeps no watch).
Recheck ==
  /\ session = "Open"
  /\ role = "Host"
  /\ \E c \in Check :
       LET result == Rechecked(unanswered, c) IN
       /\ lastCheck' = c
       /\ unanswered' = result.unanswered
       /\ IF result.revoked = "None"
          THEN session' = "Open"
          ELSE session' = CASE result.revoked = "NotGranted" -> "EndedNotGranted"
                            [] result.revoked = "IdentityLost" -> "EndedIdentityLost"
                            [] result.revoked = "Unverifiable" -> "EndedUnverifiable"
       /\ UNCHANGED <<role, identity, origin, capMap, capability, admission>>
       /\ stepKind' = "Recheck"

\* After an end, stay ended (no silent re-admit without a new AdmitAttempt).
IdleEnded ==
  /\ session \in {"EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
  /\ stepKind' = "Idle"
  /\ UNCHANGED <<role, identity, origin, capMap, capability, admission,
                 session, unanswered, lastCheck>>

\* Reset to try another admission (models a new connection, not a third way in).
NewConnection ==
  /\ session \in {"None", "EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
  /\ session' = "None"
  /\ admission' = "None"
  /\ unanswered' = 0
  /\ lastCheck' = "None"
  /\ stepKind' = "Init"
  /\ UNCHANGED <<role, identity, origin, capMap, capability>>

Next == AdmitAttempt \/ Recheck \/ IdleEnded \/ NewConnection

Spec == Init /\ [][Next]_vars

\* ---- State predicates (TLC INVARIANT; each []-holds under Spec) ---------

\* Property: grant-only over Tailscale for a host.
\* Harm if broken: a device without getrdx.io/cap/rdx reaches the desktop.
HostOpenOnlyWithFullGrant ==
  /\ session = "Open"
  /\ role = "Host"
  => /\ identity = "Ok"
     /\ origin = "AnotherDevice"
     /\ capability = "Full"
     /\ admission = "Admit"

\* Property: a host never lets its own computer in, whatever CapMap says.
\* (A viewer does not apply decide; self-join refusal is the host's rule.)
\* Harm if broken: any local program can view the person's own screen.
SelfNeverOpen ==
  /\ role = "Host"
  /\ origin = "ThisComputer"
  => session # "Open"

\* Property: identity failure never yields Admit (capability cannot rescue).
\* Harm if broken: a tagged/shared/other-user node with a wide grant gets in.
IdentityBeforeCapability ==
  identity # "Ok" => admission # "Admit"

\* Property: a viewer does not apply decide; identity alone settles Admit.
ViewerNeverDeniedByGrant ==
  /\ role = "Viewer"
  /\ identity = "Ok"
  => admission \in {"None", "Admit"}

\* Property: removing the grant (or making it unreadable) ends as not_granted.
\* Harm if broken: the session keeps the desktop after access is taken away.
GrantRemovalEndsNotGranted ==
  /\ stepKind = "Recheck"
  /\ lastCheck \in {"PeerAbsent", "PeerNotUnderstood"}
  => session = "EndedNotGranted"

\* Property: identity lost on a recheck ends as identity_lost.
IdentityLostEnds ==
  /\ stepKind = "Recheck"
  /\ lastCheck = "IdentityLost"
  => session = "EndedIdentityLost"

\* Property: the unanswered streak never exceeds the code's limit, and hitting
\* the limit ends the session as unverifiable.
UnansweredBound ==
  /\ unanswered <= UNANSWERED_LIMIT
  /\ ( /\ stepKind = "Recheck"
       /\ lastCheck = "Unanswered"
       /\ unanswered = UNANSWERED_LIMIT
       => session = "EndedUnverifiable" )

\* Property: no host-side widen — admission inputs are only identity, origin, CapMap.
\* (Modeled by construction: Next has no HostFile / saved-switch variable.)
NoThirdWayInputs ==
  admission \in {"None", "Admit"} \cup Denial

\* Open session always came from a successful Admit.
OpenImpliesLastAdmitOk ==
  session = "Open" => admission = "Admit"

\* ---- Combined safety for TLC ------------------------------------------

Safety ==
  /\ TypeOK
  /\ HostOpenOnlyWithFullGrant
  /\ SelfNeverOpen
  /\ IdentityBeforeCapability
  /\ ViewerNeverDeniedByGrant
  /\ GrantRemovalEndsNotGranted
  /\ IdentityLostEnds
  /\ UnansweredBound
  /\ OpenImpliesLastAdmitOk
  /\ NoThirdWayInputs

====
