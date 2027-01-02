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

Capability == {
  "LegacyFull",
  "StructuredOwnerView",
  "StructuredOwnerControl",
  "StructuredDelegatedView",
  "StructuredDelegatedControl",
  "Absent",
  "NotUnderstood"
}

CapMapShape == {
  "NullMap",
  "NonObject",
  "NoKey",
  "KeyNull",
  "KeyEmptyObjects",
  "StructuredEmptyModes",
  "StructuredOwnerView",
  "StructuredOwnerControl",
  "StructuredDelegatedView",
  "StructuredDelegatedControl",
  "MixedLegacyEmptyAndDelegatedView",
  "MixedOwnerControlAndDelegatedView",
  "KeyOther"
}

Identity == {
  "SameOwnerUntagged",
  "DelegatedTaggedOrCrossUser",
  "Shared",
  "Expired",
  "NotAuthorized",
  "OtherInvalid"
}

ValidIdentity == {"SameOwnerUntagged", "DelegatedTaggedOrCrossUser"}

OwnerAdmittingCapabilities == {
  "LegacyFull",
  "StructuredOwnerView",
  "StructuredOwnerControl",
  "StructuredDelegatedView",
  "StructuredDelegatedControl"
}

DelegatedCapabilities == {
  "StructuredDelegatedView",
  "StructuredDelegatedControl"
}

Policy == {
  "None",
  "OwnerView",
  "OwnerControl",
  "DelegatedView",
  "DelegatedControl"
}

Role == {"Host", "Viewer"}

Session == {"None", "Open", "EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}

Denial == {"ThisComputer", "NotGranted", "GrantNotUnderstood", "Unauthorized"}

PeerChecks == {
  "PeerLegacyFull",
  "PeerStructuredOwnerView",
  "PeerStructuredOwnerControl",
  "PeerStructuredDelegatedView",
  "PeerStructuredDelegatedControl",
  "PeerMixedLegacyEmptyAndDelegatedView",
  "PeerMixedOwnerControlAndDelegatedView",
  "PeerAbsent",
  "PeerNotUnderstood"
}

Check == PeerChecks \cup {"IdentityLost", "Unanswered"}

OwnerCapabilityOf[shape \in CapMapShape] ==
  CASE shape = "NullMap"                            -> "Absent"
    [] shape = "NonObject"                          -> "NotUnderstood"
    [] shape = "NoKey"                              -> "Absent"
    [] shape = "KeyNull"                            -> "LegacyFull"
    [] shape = "KeyEmptyObjects"                    -> "LegacyFull"
    [] shape = "StructuredEmptyModes"               -> "Absent"
    [] shape = "StructuredOwnerView"                -> "StructuredOwnerView"
    [] shape = "StructuredOwnerControl"             -> "StructuredOwnerControl"
    [] shape = "StructuredDelegatedView"            -> "StructuredDelegatedView"
    [] shape = "StructuredDelegatedControl"         -> "StructuredDelegatedControl"
    [] shape = "MixedLegacyEmptyAndDelegatedView"   -> "StructuredOwnerControl"
    [] shape = "MixedOwnerControlAndDelegatedView"  -> "StructuredOwnerControl"
    [] shape = "KeyOther"                           -> "NotUnderstood"

DelegatedCapabilityOf[shape \in CapMapShape] ==
  CASE shape = "NullMap"                            -> "Absent"
    [] shape = "NonObject"                          -> "NotUnderstood"
    [] shape = "NoKey"                              -> "Absent"
    [] shape = "KeyNull"                            -> "LegacyFull"
    [] shape = "KeyEmptyObjects"                    -> "LegacyFull"
    [] shape = "StructuredEmptyModes"               -> "Absent"
    [] shape = "StructuredOwnerView"                -> "Absent"
    [] shape = "StructuredOwnerControl"             -> "Absent"
    [] shape = "StructuredDelegatedView"            -> "StructuredDelegatedView"
    [] shape = "StructuredDelegatedControl"         -> "StructuredDelegatedControl"
    [] shape = "MixedLegacyEmptyAndDelegatedView"   -> "StructuredDelegatedView"
    [] shape = "MixedOwnerControlAndDelegatedView"  -> "StructuredDelegatedView"
    [] shape = "KeyOther"                           -> "NotUnderstood"

CapabilityFor(id, shape) ==
  IF id = "DelegatedTaggedOrCrossUser"
  THEN DelegatedCapabilityOf[shape]
  ELSE OwnerCapabilityOf[shape]

CheckShape[c \in PeerChecks] ==
  CASE c = "PeerLegacyFull"                         -> "KeyEmptyObjects"
    [] c = "PeerStructuredOwnerView"                -> "StructuredOwnerView"
    [] c = "PeerStructuredOwnerControl"             -> "StructuredOwnerControl"
    [] c = "PeerStructuredDelegatedView"            -> "StructuredDelegatedView"
    [] c = "PeerStructuredDelegatedControl"         -> "StructuredDelegatedControl"
    [] c = "PeerMixedLegacyEmptyAndDelegatedView"   -> "MixedLegacyEmptyAndDelegatedView"
    [] c = "PeerMixedOwnerControlAndDelegatedView"  -> "MixedOwnerControlAndDelegatedView"
    [] c = "PeerAbsent"                             -> "NoKey"
    [] c = "PeerNotUnderstood"                      -> "KeyOther"

PolicyOf(id, cap) ==
  CASE id = "SameOwnerUntagged" ->
         CASE cap = "LegacyFull"                 -> "OwnerControl"
           [] cap = "StructuredOwnerView"        -> "OwnerView"
           [] cap = "StructuredOwnerControl"     -> "OwnerControl"
           [] cap = "StructuredDelegatedView"    -> "OwnerView"
           [] cap = "StructuredDelegatedControl" -> "OwnerControl"
           [] OTHER                              -> "None"
    [] id = "DelegatedTaggedOrCrossUser" ->
         CASE cap = "StructuredDelegatedView"    -> "DelegatedView"
           [] cap = "StructuredDelegatedControl" -> "DelegatedControl"
           [] OTHER                              -> "None"
    [] OTHER -> "None"

Covers(required, live) ==
  CASE required = "OwnerView"        -> live \in {"OwnerView", "OwnerControl"}
    [] required = "OwnerControl"     -> live = "OwnerControl"
    [] required = "DelegatedView"    -> live \in {"DelegatedView", "DelegatedControl"}
    [] required = "DelegatedControl" -> live = "DelegatedControl"
    [] OTHER                         -> FALSE

Decide(id, origin, cap, optIn) ==
  CASE origin = "ThisComputer" -> "ThisComputer"
    [] /\ origin = "AnotherDevice"
       /\ id = "SameOwnerUntagged"
       /\ cap \in OwnerAdmittingCapabilities
       -> "Admit"
    [] /\ origin = "AnotherDevice"
       /\ id = "SameOwnerUntagged"
       /\ cap = "Absent"
       -> "NotGranted"
    [] /\ origin = "AnotherDevice"
       /\ id = "SameOwnerUntagged"
       /\ cap = "NotUnderstood"
       -> "GrantNotUnderstood"
    [] /\ origin = "AnotherDevice"
       /\ id = "DelegatedTaggedOrCrossUser"
       /\ cap \in DelegatedCapabilities
       /\ optIn = TRUE
       -> "Admit"
    [] /\ origin = "AnotherDevice"
       /\ id = "DelegatedTaggedOrCrossUser"
       /\ cap = "NotUnderstood"
       -> "GrantNotUnderstood"
    [] /\ origin = "AnotherDevice"
       /\ id = "DelegatedTaggedOrCrossUser"
       -> "NotGranted"

HostAdmit(id, origin, cap, optIn) ==
  IF id \notin ValidIdentity
  THEN "Unauthorized"
  ELSE Decide(id, origin, cap, optIn)

ViewerAdmit(id) ==
  IF id \notin ValidIdentity THEN "Unauthorized" ELSE "Admit"

StillAdmitted(id, admittedPol, cap, optIn) ==
  /\ Decide(id, "AnotherDevice", cap, optIn) = "Admit"
  /\ Covers(admittedPol, PolicyOf(id, cap))

Rechecked(id, admittedPol, curUnanswered, check, optIn) ==
  CASE check = "IdentityLost" ->
         [revoked |-> "IdentityLost", unanswered |-> curUnanswered]
    [] /\ id = "DelegatedTaggedOrCrossUser"
       /\ ~optIn ->
         [revoked |-> "NotGranted", unanswered |-> 0]
    [] check = "Unanswered" ->
         LET n == curUnanswered + 1 IN
         IF n >= UNANSWERED_LIMIT
         THEN [revoked |-> "Unverifiable", unanswered |-> n]
         ELSE [revoked |-> "None", unanswered |-> n]
    [] check \in PeerChecks ->
         LET cap == CapabilityFor(id, CheckShape[check]) IN
         IF StillAdmitted(id, admittedPol, cap, optIn)
         THEN [revoked |-> "None", unanswered |-> 0]
         ELSE [revoked |-> "NotGranted", unanswered |-> 0]

VARIABLES
  role,
  identity,
  origin,
  HostDelegatedOptIn,
  capMap,
  capability,
  admittedPolicy,
  admission,
  session,
  unanswered,
  lastCheck,
  stepKind

vars == <<role, identity, origin, HostDelegatedOptIn, capMap, capability,
          admittedPolicy, admission, session, unanswered, lastCheck, stepKind>>

TypeOK ==
  /\ role \in Role
  /\ identity \in Identity
  /\ origin \in Origin
  /\ HostDelegatedOptIn \in BOOLEAN
  /\ capMap \in CapMapShape
  /\ capability \in Capability
  /\ admittedPolicy \in Policy
  /\ admission \in {"None"} \cup {"Admit"} \cup Denial
  /\ session \in Session
  /\ unanswered \in 0..UNANSWERED_LIMIT
  /\ lastCheck \in Check \cup {"None"}
  /\ stepKind \in {"Init", "AdmitAttempt", "Recheck", "Idle"}

Init ==
  /\ role = "Host"
  /\ identity = "SameOwnerUntagged"
  /\ origin = "AnotherDevice"
  /\ HostDelegatedOptIn = FALSE
  /\ capMap = "NoKey"
  /\ capability = "Absent"
  /\ admittedPolicy = "None"
  /\ admission = "None"
  /\ session = "None"
  /\ unanswered = 0
  /\ lastCheck = "None"
  /\ stepKind = "Init"

AdmitAttempt ==
  /\ session = "None"
  /\ \E r \in Role, id \in Identity, o \in Origin, shape \in CapMapShape, optIn \in BOOLEAN :
       LET cap == CapabilityFor(id, shape) IN
       /\ role' = r
       /\ identity' = id
       /\ origin' = o
       /\ HostDelegatedOptIn' = optIn
       /\ capMap' = shape
       /\ capability' = cap
       /\ IF r = "Host"
          THEN admission' = HostAdmit(id, o, cap, optIn)
          ELSE admission' = ViewerAdmit(id)
       /\ IF r = "Host" /\ admission' = "Admit"
          THEN admittedPolicy' = PolicyOf(id, cap)
          ELSE admittedPolicy' = "None"
       /\ IF admission' = "Admit"
          THEN session' = "Open"
          ELSE session' = "None"
       /\ unanswered' = 0
       /\ lastCheck' = "None"
       /\ stepKind' = "AdmitAttempt"

Recheck ==
  /\ session = "Open"
  /\ role = "Host"
  /\ \E c \in Check, optIn \in BOOLEAN :
       LET result == Rechecked(identity, admittedPolicy, unanswered, c, optIn) IN
       /\ HostDelegatedOptIn' = optIn
       /\ lastCheck' = c
       /\ unanswered' = result.unanswered
       /\ IF result.revoked = "None"
          THEN session' = "Open"
          ELSE session' = CASE result.revoked = "NotGranted" -> "EndedNotGranted"
                            [] result.revoked = "IdentityLost" -> "EndedIdentityLost"
                            [] result.revoked = "Unverifiable" -> "EndedUnverifiable"
       /\ UNCHANGED <<role, identity, origin, capMap, capability, admittedPolicy, admission>>
       /\ stepKind' = "Recheck"

IdleEnded ==
  /\ session \in {"EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
  /\ stepKind' = "Idle"
  /\ UNCHANGED <<role, identity, origin, HostDelegatedOptIn, capMap, capability,
                 admittedPolicy, admission, session, unanswered, lastCheck>>

NewConnection ==
  /\ session \in {"None", "EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
  /\ session' = "None"
  /\ admission' = "None"
  /\ admittedPolicy' = "None"
  /\ unanswered' = 0
  /\ lastCheck' = "None"
  /\ stepKind' = "Init"
  /\ UNCHANGED <<role, identity, origin, HostDelegatedOptIn, capMap, capability>>

Next == AdmitAttempt \/ Recheck \/ IdleEnded \/ NewConnection

Spec == Init /\ [][Next]_vars

HostOpenOnlyWithValidGrant ==
  /\ session = "Open"
  /\ role = "Host"
  => /\ origin = "AnotherDevice"
     /\ admission = "Admit"
     /\ ( \/ ( /\ identity = "SameOwnerUntagged"
               /\ capability \in OwnerAdmittingCapabilities
               /\ admittedPolicy \in {"OwnerView", "OwnerControl"} )
          \/ ( /\ identity = "DelegatedTaggedOrCrossUser"
               /\ capability \in DelegatedCapabilities
               /\ admittedPolicy \in {"DelegatedView", "DelegatedControl"}
               /\ HostDelegatedOptIn = TRUE ) )

DelegatedRequiresBothGrantAndOptIn ==
  /\ ( /\ role = "Host"
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ session = "Open"
       => /\ capability \in DelegatedCapabilities
          /\ admittedPolicy \in {"DelegatedView", "DelegatedControl"}
          /\ HostDelegatedOptIn = TRUE )
  /\ ( /\ role = "Host"
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ stepKind = "AdmitAttempt"
       /\ admission = "Admit"
       => /\ capability \in DelegatedCapabilities
          /\ HostDelegatedOptIn = TRUE )

DelegatedNeverInheritsNonDelegated ==
  /\ ( /\ role = "Host"
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ capMap \in {"MixedLegacyEmptyAndDelegatedView", "MixedOwnerControlAndDelegatedView"}
       /\ session = "Open"
       => admittedPolicy = "DelegatedView" )
  /\ ( /\ role = "Host"
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ stepKind = "Recheck"
       /\ admittedPolicy = "DelegatedControl"
       /\ lastCheck \in {"PeerMixedLegacyEmptyAndDelegatedView", "PeerMixedOwnerControlAndDelegatedView"}
       => session = "EndedNotGranted" )

LegacyEmptyGrantNeverAdmitsDelegated ==
  /\ role = "Host"
  /\ identity = "DelegatedTaggedOrCrossUser"
  /\ capability = "LegacyFull"
  => /\ admission # "Admit"
     /\ session # "Open"

SharedOrExpiredNeverAdmitted ==
  identity \in {"Shared", "Expired"}
  => /\ admission # "Admit"
     /\ session # "Open"

SelfNeverOpen ==
  /\ role = "Host"
  /\ origin = "ThisComputer"
  => session # "Open"

IdentityBeforeCapability ==
  identity \notin ValidIdentity => admission # "Admit"

ViewerNeverDeniedByGrant ==
  /\ role = "Viewer"
  /\ identity \in ValidIdentity
  => admission \in {"None", "Admit"}

GrantNarrowingOrRemovalRevokes ==
  /\ ( /\ stepKind = "Recheck"
       /\ lastCheck \in PeerChecks
       /\ ~StillAdmitted(identity, admittedPolicy, CapabilityFor(identity, CheckShape[lastCheck]), HostDelegatedOptIn)
       => session = "EndedNotGranted" )
  /\ ( /\ stepKind = "Recheck"
       /\ lastCheck # "IdentityLost"
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ ~HostDelegatedOptIn
       => session = "EndedNotGranted" )

GrantRemovalEndsNotGranted ==
  /\ stepKind = "Recheck"
  /\ lastCheck \in {"PeerAbsent", "PeerNotUnderstood"}
  => session = "EndedNotGranted"

IdentityLostEnds ==
  /\ stepKind = "Recheck"
  /\ lastCheck = "IdentityLost"
  => session = "EndedIdentityLost"

UnansweredBound ==
  /\ unanswered <= UNANSWERED_LIMIT
  /\ ( /\ stepKind = "Recheck"
       /\ lastCheck = "Unanswered"
       /\ unanswered = UNANSWERED_LIMIT
       => session = "EndedUnverifiable" )

NoThirdWayInputs ==
  /\ admission \in {"None", "Admit"} \cup Denial
  /\ ( /\ role = "Host"
       /\ HostDelegatedOptIn = TRUE
       /\ identity = "SameOwnerUntagged"
       /\ capability \in {"Absent", "NotUnderstood"}
       => admission # "Admit" )
  /\ ( /\ role = "Host"
       /\ HostDelegatedOptIn = TRUE
       /\ identity = "DelegatedTaggedOrCrossUser"
       /\ capability \notin DelegatedCapabilities
       => admission # "Admit" )

OpenImpliesLastAdmitOk ==
  session = "Open" => admission = "Admit"

Safety ==
  /\ TypeOK
  /\ HostOpenOnlyWithValidGrant
  /\ DelegatedRequiresBothGrantAndOptIn
  /\ DelegatedNeverInheritsNonDelegated
  /\ LegacyEmptyGrantNeverAdmitsDelegated
  /\ SharedOrExpiredNeverAdmitted
  /\ SelfNeverOpen
  /\ IdentityBeforeCapability
  /\ ViewerNeverDeniedByGrant
  /\ GrantNarrowingOrRemovalRevokes
  /\ GrantRemovalEndsNotGranted
  /\ IdentityLostEnds
  /\ UnansweredBound
  /\ OpenImpliesLastAdmitOk
  /\ NoThirdWayInputs

====
