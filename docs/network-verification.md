# Verify a disposable UDP outage

This workflow passed both deadline and parent-loss cases on the tested two-Mac Tailscale path in IPv4 and native IPv6. It tests a fixed ten-second PF lease against disposable UDP sockets. It does not drive RDX, establish media recovery, or satisfy poor-network acceptance.

## Prepare the test

Use two authorized Macs with existing IP connectivity and an SSH alias that supports batch authentication and strict host-key checking. Use Python 3.10 or newer locally and an absolute Python path on the remote Mac. The local interpreter must already have authorized noninteractive `sudo` access for the lease helper. The verifier uses `sudo -n`; it does not collect passwords or change sudo policy.

Local PF must already be enabled with the supported Apple anchor structure. The helper rejects unfamiliar rules or state output, an existing conflicting target state, and anchor collisions. It does not enable or disable PF, change its ownership references, replace global rules, flush states, or alter interfaces, routes, Tailscale, or SSH configuration.

Create ignored `.codex/outage-probe.local.json` with exactly these four fields. The addresses below are documentation-reserved examples. Replace them only in the ignored file with the authorized endpoints. The local address must belong to a local interface.

```json
{
	"ssh_host": "verification-mac",
	"local_address": "192.0.2.10",
	"remote_address": "192.0.2.20",
	"remote_python": "/absolute/path/to/python3"
}
```

Both endpoints must be distinct canonical unicast addresses in the same family. Native IPv6 permits ULA addresses but rejects scoped, link-local, mapped, loopback, unspecified, and multicast addresses. IPv4 retains its existing restrictions. Keep actual addresses in the ignored configuration and confirm they are assigned on the respective Macs.

The SSH alias permits letters, digits, dots, underscores, and hyphens and starts with a letter or digit. Do not add ports, raw rules, protocols, or lease durations to the configuration. The verifier binds separate target and control UDP sockets on available high ports and records their ownership. IPv6 sockets use `IPV6_V6ONLY`; receive addresses must have the expected family and zero scope. It stages and hashes both its remote echo helper and shared endpoint validator through SSH.

## Run the selected case

Run from the repository's `.codex` directory.

```sh
python3 ../scripts/verify_pf_udp_outage.py --config /absolute/path/to/outage-probe.local.json --mode both
```

The supported modes are:

| Mode | Required behavior |
| --- | --- |
| `deadline` | The active lease reaches its fixed ten-second deadline and removes its rules. |
| `parent-loss` | The verifier kills only its owned unprivileged lease coordinator while the lease is active. The detached lease observes pipe EOF and removes its rules. The main verifier remains alive to check restoration. |
| `both` | Run both cases serially. This is the default. |

The privileged `scripts/pf_udp_lease.py` process alone loads and clears two filter rules in a newly generated private anchor. The rules derive `inet` or `inet6` from the validated endpoint family and match the target UDP addresses and ports in each direction. Separate control UDP sockets and SSH remain outside that tuple. Exact normalized readback must match the requested rules before the helper emits `ACTIVE`. Only an exact endpoint's host mask may be omitted during comparison: `/32` for IPv4 or `/128` for IPv6. Broader networks and family changes fail the check.

The helper runs in its own session and watches the coordinator pipe, cancellation, and a monotonic deadline. It has no persistent service or renewable lease. PF has no kernel TTL. If the privileged lease process is killed or the OS cannot run cleanup, rules can outlive the requested interval. Treat an unconfirmed cleanup as a failure and retain the exact owned anchor and evidence. Never substitute a global flush or reset.

## Inspect the evidence

Require all of the following before reporting the selected case as passed:

- Fresh target challenges succeed in both directions before applying the lease.
- Both owned rule counters increase. During the outage challenge phase, each peer sends target traffic but receives no target request or reply for that phase.
- Independent UDP control replies and nonce-acknowledged SSH pings continue, with no observed gap above one second.
- The deadline case records at least ten seconds from `ACTIVE` to release. The parent-loss case records the owned coordinator's exit and `owner_eof` as the lease release cause.
- Fresh target challenges succeed in both directions after release. A new phase identifier prevents delayed packets from satisfying restoration.
- The owned anchor is confirmed empty, the lease process is absent, and unrelated rules remain unchanged. PF reference PID, process-name, and token identities must match, with valid elapsed ages that do not decrease. Traffic may change the state table; byte-for-byte state equality is not required.
- The local sockets close and the remote echo helper exits with its close receipt. Cleanup evidence survives the run.

Positive PF counters alone do not prove the requested outage. Target loss alone does not prove isolation. If the network path bypasses the anchor or the observations cannot establish these conditions, report the run as failed or incomplete.

The verifier writes schema-1 reports under ignored `.codex/evidence/pf-udp-*/`. Reports include exact artifact and configuration hashes, socket binds, phase challenges, lease receipts, rule counters, restoration, and cleanup. Privileged lease evidence remains in root-owned `/private/tmp/rdx-pf-lease.<id>/`; remote scratch remains under `/tmp/rdx-outage-echo.<id>/`. These locations can contain addresses and raw PF observations. Keep them private and retained after success or failure.

The passing IPv4 deadline case remained active for 10.0146 seconds. Its parent-loss case released after 0.8603 seconds with `owner_eof` after the owned coordinator was killed. Both cases recorded target sends and positive drop counters in each direction, with no target requests or replies received during the outage phase. Maximum observed gaps were about 0.133 seconds for control UDP and 0.273 seconds for SSH. Fresh traffic restored in both directions. Both anchors were confirmed empty, both lease owners were absent, unrelated PF ownership and rules matched, and socket and peer cleanup completed.

The native IPv6 run passed the same two cases. Its deadline lease remained active for 10.0010 seconds, and coordinator loss released the other lease after 0.8665 seconds. Maximum observed gaps were about 0.221 seconds for control UDP and 0.267 seconds for SSH. Both directions showed target loss and fresh restoration. Both exact anchors were confirmed empty, both lease owners were absent, and local sockets and the remote peer closed. The reports contained no lease errors and confirmed unchanged unrelated PF rules and ownership.

The first deadline run remains recorded as failed. It observed loss, restoration, and cleanup, but compared raw PF reference elapsed-age strings for equality. The corrected check preserves PID, process-name, and token identity while allowing valid ages to increase. The subsequent two-mode pass does not relabel that earlier result.

Exit 0 means the selected disposable UDP checks and cleanup passed. Exit 1 is not a partial success. This live pass establishes only the tested outage mechanism. RDX connection-loss detection, restored pixels, input and audio continuity, and replay prevention require separate tests from the recovery feature map.
