---- MODULE AccessRuleBroken ----
(***************************************************************************
 * Broken twin of AccessRule: decide admits AnotherDevice + Absent.
 * Used only to prove TLC can catch a grant-only regression.
 * Do not use this module as the product check.
 ***************************************************************************)

EXTENDS Naturals, Sequences, TLC

CONSTANTS
  UNANSWERED_LIMIT

ASSUME UNANSWERED_LIMIT = 3

Origin == {"ThisComputer", "AnotherDevice"}
Capability == {"Full", "Absent", "NotUnderstood"}
CapMapShape == {
  "NullMap", "NonObject", "NoKey", "KeyNull", "KeyEmptyObjects", "KeyOther"
}
Identity == {
  "Ok", "Tagged", "Shared", "Expired", "OtherUser", "Unauthorized", "Unreadable"
}
Role == {"Host", "Viewer"}
Session == {"None", "Open", "EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
Denial == {"ThisComputer", "NotGranted", "GrantNotUnderstood", "Unauthorized"}
Check == {"PeerFull", "PeerAbsent", "PeerNotUnderstood", "IdentityLost", "Unanswered"}

CapabilityOf[shape \in CapMapShape] ==
  CASE shape = "NullMap"         -> "Absent"
    [] shape = "NonObject"       -> "NotUnderstood"
    [] shape = "NoKey"           -> "Absent"
    [] shape = "KeyNull"         -> "Full"
    [] shape = "KeyEmptyObjects" -> "Full"
    [] shape = "KeyOther"        -> "NotUnderstood"

\* BUG: Absent is treated like Full for AnotherDevice.
Decide(origin, capability) ==
  CASE origin = "ThisComputer" -> "ThisComputer"
    [] /\ origin = "AnotherDevice"
       /\ capability \in {"Full", "Absent"}
       -> "Admit"
    [] /\ origin = "AnotherDevice"
       /\ capability = "NotUnderstood"
       -> "GrantNotUnderstood"

HostAdmit(identity, origin, capability) ==
  IF identity # "Ok"
  THEN "Unauthorized"
  ELSE Decide(origin, capability)

ViewerAdmit(identity) ==
  IF identity # "Ok" THEN "Unauthorized" ELSE "Admit"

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

VARIABLES
  role, identity, origin, capMap, capability, admission,
  session, unanswered, lastCheck, stepKind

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

IdleEnded ==
  /\ session \in {"EndedNotGranted", "EndedIdentityLost", "EndedUnverifiable"}
  /\ stepKind' = "Idle"
  /\ UNCHANGED <<role, identity, origin, capMap, capability, admission,
                 session, unanswered, lastCheck>>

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

HostOpenOnlyWithFullGrant ==
  /\ session = "Open"
  /\ role = "Host"
  => /\ identity = "Ok"
     /\ origin = "AnotherDevice"
     /\ capability = "Full"
     /\ admission = "Admit"

SelfNeverOpen ==
  /\ role = "Host"
  /\ origin = "ThisComputer"
  => session # "Open"

IdentityBeforeCapability ==
  identity # "Ok" => admission # "Admit"

ViewerNeverDeniedByGrant ==
  /\ role = "Viewer"
  /\ identity = "Ok"
  => admission \in {"None", "Admit"}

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
  admission \in {"None", "Admit"} \cup Denial

OpenImpliesLastAdmitOk ==
  session = "Open" => admission = "Admit"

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
