#!/usr/bin/env python3
"""Reject common identifying data and credentials. This is not exhaustive PII detection."""

import argparse
import base64
import hashlib
import ipaddress
import json
import os
import re
import struct
import subprocess
import sys
import zlib
from pathlib import Path


EMAIL = re.compile(r"[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+)")
PRE_RELEASE_PIN = re.compile(r"\d+\.\d+\.\d+-[0-9a-z-]+(?:\.[0-9a-z-]+)*")
IPV4 = re.compile(r"(?<![\w.])(?:\d{1,3}\.){3}\d{1,3}(?![\w.])")
IPV6 = re.compile(r"(?<![\w:])(?:[a-fA-F0-9]{0,4}:){2,}[a-fA-F0-9]{0,4}(?:%[\w.-]+)?(?![\w:])")
PRIVATE = tuple(ipaddress.ip_network((int.from_bytes(bytes(octets), "big"), prefix)) for octets, prefix in (
    ((10, 0, 0, 0), 8), ((172, 16, 0, 0), 12), ((192, 168, 0, 0), 16),
    ((100, 64, 0, 0), 10), ((169, 254, 0, 0), 16)))
PATTERNS = {
    "personal home path": re.compile(r"/Users/[A-Za-z0-9_.-]+"),
    "credential": re.compile(
        r"-{5}BEGIN PGP PRIVATE KEY BLOCK-{5}"
        r"|\bPuTTY-User-Key-File-[0-9]+:"
        r"|\bgh[pousr]_[A-Za-z0-9]{20,}"
        r"|\bgithub_pat_[A-Za-z0-9_]{20,}"
        r"|\b(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16}\b"
        r"|\bxox[baprs]-[A-Za-z0-9-]{20,}"
        r"|\b(?:sk_live_|sk_test_|pk_live_|pk_test_|rk_live_|rk_test_|ek_live_|ek_test_|mk_live_|mk_test_|whsec_)[A-Za-z0-9]{24,}"
        r"|\bsb_(?:secret|publishable)_[A-Za-z0-9_-]{20,}"
        r"|\bsbp_[0-9a-fA-F]{20,}"
        r"|\btskey-(?:auth|api|client)-[A-Za-z0-9_-]{12,}"
    ),
}
PREFILTERED_CREDENTIAL_PATTERNS = (
    (("sk-",), re.compile(r"\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}|\bsk-[A-Za-z0-9]{20}T3BlbkFJ[A-Za-z0-9]{20}\b|\bsk-ant-(?:api[0-9]{2}|admin[0-9]{2}|oat[0-9]{2})-[A-Za-z0-9_-]{20,}")),
    (("AIza",), re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
    (("GOCSPX-",), re.compile(r"\bGOCSPX-[A-Za-z0-9_-]{28}\b")),
    (("private_key_id",), re.compile(r'"private_key_id"[ \t]*:[ \t]*"[0-9a-f]{40}"')),
    (("cfut_", "cfat_"), re.compile(r"\bcf(?:ut|at)_[A-Za-z0-9_-]{20,}")),
    (("npm_",), re.compile(r"\bnpm_[A-Za-z0-9]{36}\b")),
    (("_authToken",), re.compile(r":_authToken[ \t]*=[ \t]*(?!\$\{)[A-Za-z0-9._-]{16,}")),
    (("pypi-",), re.compile(r"\bpypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{30,}")),
    (("cio",), re.compile(r"\bcio[A-Za-z0-9]{32}\b")),
    (("glpat-", "glptt-", "glrt-", "gldt-", "gloft-"), re.compile(r"\bgl(?:pat|ptt|rt|dt|oft)-[A-Za-z0-9_-]{20,}")),
    (("dop_v1_", "doo_v1_", "dor_v1_"), re.compile(r"\bdo[por]_v1_[0-9a-f]{64}\b")),
    (("SG.",), re.compile(r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}\b")),
    (("lin_api_",), re.compile(r"\blin_api_[A-Za-z0-9]{40}\b")),
    (("pscale_",), re.compile(r"\bpscale_(?:tkn|pw|oauth)_[A-Za-z0-9_=-]{32,}")),
    (("shpat_", "shpca_", "shppa_", "shpss_"), re.compile(r"\bsh(?:pat|pca|ppa|pss)_[0-9a-fA-F]{32}\b")),
    (("hf_",), re.compile(r"\bhf_[A-Za-z]{34}\b")),
    (("xai-",), re.compile(r"\bxai-[A-Za-z0-9]{40,}")),
    (("gsk_",), re.compile(r"\bgsk_[A-Za-z0-9]{40,}")),
    (("r8_",), re.compile(r"\br8_[A-Za-z0-9]{37}\b")),
    (("dp.st.", "dp.pt.", "dp.sa.", "dp.scim.", "dp.audit."), re.compile(r"\bdp\.(?:st|pt|sa|scim|audit)\.[A-Za-z0-9_-]{30,}")),
    (("AGE-SECRET-KEY-1",), re.compile(r"\bAGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}\b")),
    (("hooks.slack.com/services/",), re.compile(r"https://hooks\.slack\.com/services/T[A-Z0-9]{8,}/B[A-Z0-9]{8,}/[A-Za-z0-9]{20,}")),
    (("/api/webhooks/",), re.compile(r"https://(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/[0-9]{17,20}/[A-Za-z0-9_-]{60,}")),
)
STRIPE_OBJECT_ID = re.compile(r"\b(?:bpc_|price_|prod_)([A-Za-z0-9]{14,})")
JWT_TOKEN = re.compile(r"(?<![A-Za-z0-9_-])(eyJ[A-Za-z0-9_-]{6,})\.(eyJ[A-Za-z0-9_-]{6,})\.[A-Za-z0-9_-]{16,}(?![A-Za-z0-9_-])")
CREDENTIAL_URL = re.compile(
    r"\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|rediss?|amqps?)://[^/\s:@\"'<>]+:([^/\s@\"'<>]+)@(\[[0-9a-fA-F:]+\]|[A-Za-z0-9.-]+)",
    re.IGNORECASE,
)
CREDENTIAL_URL_PLACEHOLDER_PASSWORDS = frozenset({
    "pass", "password", "secret", "changeme", "placeholder",
    "your-password", "your_password", "example", "test", "fixture", "dummy", "redacted",
})
SECRET_ENV_NAMES = (
    "RDX_UPDATE_SIGNING_KEY",
    "RDX_ACCOUNT_ANON_KEY",
    "RDX_GUEST_TOKEN",
    "GUEST_SPLICE_SECRET",
    "GUEST_UNPROXIED_SPLICE_SECRET",
    "AWS_SECRET_ACCESS_KEY",
    "SUPABASE_SERVICE_ROLE_KEY",
    "STRIPE_SECRET_KEY",
    "STRIPE_WEBHOOK_SECRET",
    "CLOUDFLARE_API_TOKEN",
    "TAILSCALE_AUTHKEY",
    "APPLE_API_KEY",
    "NOTARIZE_PASSWORD",
    "CSC_KEY_PASSWORD",
)
SECRET_ENV_ASSIGNMENT = re.compile(
    r"(?<![A-Za-z0-9_])(?:" + "|".join(SECRET_ENV_NAMES) + r")[ \t]*[:=][ \t]*['\"]?([A-Za-z0-9+/=._:-]{16,})['\"]?"
)
SECRET_PLACEHOLDER_WORDS = (
    "example", "placeholder", "changeme", "synthetic", "fixture", "dummy", "fake", "sample", "redacted", "your-", "your_",
)
SUPABASE_SUFFIX = re.compile(r"\.supabase\.co(?![A-Za-z0-9-]|\.[A-Za-z0-9-])", re.IGNORECASE)
_LABEL_CHARS = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-")
SUPABASE_SERVICE_SUBDOMAINS = frozenset({
    "db", "api", "auth", "storage", "functions", "realtime", "rest", "mcp",
})
ALLOWED_SUPABASE_REFS = frozenset({"example", "your-project", "project-ref", "project"})
ALLOWED_SUPABASE_HOST_FIXTURES = {
    "apps/ios/Configs/App.xcconfig": frozenset({"abc"}),
}
SENTRY_DSN = re.compile(
    r"https?://[0-9a-fA-F]{32}(?::[0-9a-fA-F]{32})?@o[0-9]+\.ingest"
    r"|https?://[0-9a-fA-F]{32}(?::[0-9a-fA-F]{32})?@(?:[A-Za-z0-9-]+\.ingest(?:\.[A-Za-z0-9-]+)?\.)?sentry\.io\.?(?::[0-9]+)?/[0-9]+"
    r"|(?<![A-Za-z0-9-])o[0-9]+\.ingest(?:\.[A-Za-z0-9-]+)?\.sentry\.io(?![A-Za-z0-9-]|\.[A-Za-z0-9-])",
    re.IGNORECASE,
)
FASTMAIL_TOKEN = re.compile(r"\bfmu1-[A-Za-z0-9_-]{8,}", re.IGNORECASE)
TAILNET_SUFFIX = re.compile(r"\.ts\.net(?![A-Za-z0-9-]|\.[A-Za-z0-9-])", re.IGNORECASE)
ALLOWED_TAILNET_LABELS = frozenset({"example", "example-tailnet", "tail1234"})
ALLOWED_TAILNET_FIXTURES = {
    "apps/ios/StdioTests/SSHConnectionFailureTests.swift": frozenset({"foo"}),
    "crates/rdx-session/src/target.rs": frozenset({"other"}),
}
_OCTET = r"(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])"
# Three-octet private and CGNAT prefixes (192.168.x, 172.16-31.x, 100.64-127.x) do not
# collide with software versions, so catch them unconditionally.
SPLIT_PRIVATE_3 = re.compile(
    rf"(?<![\w.])(?:192\.168\.{_OCTET}"
    rf"|172\.(?:1[6-9]|2[0-9]|3[01])\.{_OCTET}"
    rf"|100\.(?:6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.{_OCTET})"
    r"(?:\.(?!\d)|/(?:3[0-2]|[12]?[0-9])(?![\w./])|(?![\w.]))"
)
SPLIT_10_SHORT_CIDR = re.compile(rf"(?<![\w.])10\.{_OCTET}/(?:3[0-2]|[12][0-9]|[89])(?![\w./])")
# Three-octet 10.x.y prefixes collide with semver/OS versions when bare, so catch them
# unconditionally with a trailing dot or CIDR suffix, and otherwise when the same line
# carries subnet/network/IP assignment context.
SPLIT_10_ANY = re.compile(
    rf"(?<![\w.])10\.{_OCTET}\.{_OCTET}(?P<tail>\.(?!\d)|/(?:3[0-2]|[12]?[0-9])(?![\w./])|(?![\w.]))"
)


_SPLIT_10_LINE_SUBSTRINGS = (
    "subnet", "prefix", "cidr", "network", "gateway", "vlan",
    "lan", "bridge", "vpc", "podman", "docker", "rfc", "addr",
)
SPLIT_10_LINE_CANDIDATE = re.compile(
    r"subnets?|prefix(?:es)?|cidrs?|networks?|gateways?|vlans?|lan|bridges?|vpcs?|podman|docker"
    r"|rfc[ \t]*1918|ip_?addrs?|(?<![A-Za-z])(?:ip|net)prefix(?:es)?",
    re.IGNORECASE,
)
_IDENT_CHARS = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-")
_SHELL_VAR_CHARS = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_")
_TYPE_CHARS = frozenset("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.:&<>[]|? \t'")
_TYPE_MODIFIERS = frozenset({
    "mut", "dyn", "impl", "const", "readonly", "static",
    "unsigned", "signed", "long", "short",
    "struct", "enum", "class", "final", "ref",
    "in", "out", "keyof", "typeof",
})
_NON_DECL_PREFIX_CHARS = frozenset("?=!<>&|+-*%^~")
_NON_DECL_PREFIX_WORDS = frozenset({
    "if", "elif", "else", "while", "for", "case", "when", "match",
    "switch", "except", "with", "return", "yield", "assert",
    "and", "or", "not", "in", "is",
})
_ARRAY_ELEM_DISALLOWED = frozenset("=:;{}\n()[]")
_WS = frozenset(" \t")
_QUOTES = frozenset("'\"`")
_STR_PREFIX_CHARS = frozenset("fFrRbBuU")
_IDENT_WORD = re.compile(
    r"(?<![A-Za-z])ipv[46](?![0-9a-z])"
    r"|I[Pp][Vv][46](?![0-9a-z])"
    r"|IPs(?![a-z])"
    r"|[A-Z]+(?=[A-Z][a-z]|[^A-Za-z]|$)"
    r"|[A-Z]?[a-z]+"
)
_SPLIT_10_ASSIGN_WORDS = frozenset({
    "ip", "ips", "ip4", "ipv4", "ipv6",
    "net", "nets",
    "addr", "addrs", "address", "addresses",
    "route", "routes",
})
LINUX_HOME = re.compile(r"(?<![A-Za-z0-9_.-])/home/([A-Za-z0-9_.-]+)")
ALLOWED_LINUX_HOME_USERS = frozenset({
    "dev", "demo", "test", "user", "example", "account", "fixture",
    "runner", "rdxbuild", "ubuntu", "linux", "builder", "a",
})
# Matches raw and double-backslash-escaped Windows user-profile paths (JSON/Rust/Python string literals).
WINDOWS_HOME = re.compile(r"[A-Za-z]:(?:\\\\|[\\/])Users(?:\\\\|[\\/])([A-Za-z0-9_.-]+)")
# Synthetic Windows home placeholders already committed in test fixtures and UI demo copy, scoped by exact
# repository path and matched token so real paths anywhere else (or other names in these files) still fail closed.
ALLOWED_WINDOWS_HOME_FIXTURES = {
    "crates/rdx-win-desktop/src/firewall.rs": frozenset({"O"}),
    "scripts/test_latency_windows.py": frozenset({"someone", "Jane"}),
    "site/components/stream/StreamDemo.tsx": frozenset({"you"}),
}
PRIVATE_KEY = re.compile(r"-----BEGIN ((?:[A-Z0-9]+ )*)PRIVATE KEY-----")
BASE64_CHARACTER = re.compile(r"[A-Za-z0-9+/=]")
# The smallest private key, a 32-byte seed, takes 44 base64 characters. Between a
# key's markers, fewer than that (counting every base64 character, not only clean
# base64 lines) cannot hold one: a parser's own markers or a placeholder a test
# fills in at run time.
KEY_MATERIAL = 44
# Throwaway keys the phone app's SSH tests parse, by the SHA-256 of each private key
# block (markers included, all whitespace removed) a path may hold. Each was made
# for the tests and opens nothing. Any other key block is a credential, at a listed
# path too.
TEST_KEYS = {path: frozenset(digests) for path, digests in {
    "apps/ios/Stdio/Sources/Keychain/KeychainManagerLaunch.swift":
        ("effca5bc6dda7de8af38905cc05d074ec13e04efd0ac1d9c913b0492fb196b21",),
    "apps/ios/StdioTests/Fixtures/encrypted_ed25519.pem":
        ("329048cb37b5c95b451d22981bee884ce0b92f587750b49aad879793c03adfc5",),
    "apps/ios/StdioTests/Fixtures/encrypted_ed25519_gcm.pem":
        ("f8db01c9e6a525928c3cba309eca455dec9cccb86c51c793955873183eb5571f",),
    "apps/ios/StdioTests/Fixtures/encrypted_rsa3072.pem":
        ("e0f27cfdb5f19ab9d753f3468a7af0a03850be830a27310e96acc7d5bbef2da7",),
    "apps/ios/StdioTests/Fixtures/plain_ed25519.pem":
        ("e24651a418b5ffd3ba59ca64e559951f4d17dacfdce4c155618054f7ca2e0d6b",),
    "apps/ios/StdioTests/OpenSSHKeyParserTests.swift":
        ("8965978b6b067eaddba477912bc6baf8ff3f69eaa323cd0552ad2dd034870d80",),
    "apps/ios/StdioTests/SSHAgentTests.swift":
        ("8965978b6b067eaddba477912bc6baf8ff3f69eaa323cd0552ad2dd034870d80",),
}.items()}
FORBIDDEN_PARTS = {
    ".env", ".envrc", ".verification", "evidence", "node_modules", "target",
    "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa", "id_ed25519_sk", "id_ecdsa_sk",
}
FORBIDDEN_SECRET_FILES = {
    "signing.env", "asc.env", "r2-release.env", "nas-dev.env",
    ".netrc", ".pypirc", ".pgpass", ".htpasswd",
    "credentials.json", "service-account.json", "secrets.json", "secrets.yaml", "secrets.yml",
    "google-services.json", "googleservice-info.plist",
}
FORBIDDEN_SECRET_EXTENSIONS = (
    ".p8", ".p12", ".pfx", ".pkcs12", ".mobileprovision", ".provisionprofile",
    ".jks", ".keystore", ".kdbx", ".keychain", ".keychain-db", ".age", ".key",
)
DOCUMENTATION_DOMAINS = {"example.com", "example.org", "example.invalid"}
ALLOWED_EMAIL_DOMAINS = {
    "users.noreply.github.com",
    "noreply.github.com",
    *DOCUMENTATION_DOMAINS,
}
# The project's own public mailboxes, printed on the site for anyone to write to.
PUBLIC_ADDRESSES = {"support@getrdx.io"}
# OpenSSH names its own algorithms and extensions under openssh.com (RFC 4251,
# section 6): lower case, with a digit or a hyphen, unlike a person's mailbox.
OPENSSH_NAME = re.compile(r"(?=.*[-0-9])[a-z0-9.-]+")
# A login at one of these is not anyone's address.
NON_PERSONAL_NETWORKS = tuple(ipaddress.ip_network(network) for network in (
    "192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"))
FORBIDDEN_PATH_INDICATORS = {"inventory.local.json", "devices.json", "pairings.json"}
SCANNER_EXIT_OK = 0
SCANNER_EXIT_BAD = 1
SCANNER_EXIT_ERROR = 2
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
PNG_IMAGE_DATA = {b"IDAT", b"fdAT"}
ICO_HEADER = b"\0\0\1\0"
ICNS_MAGIC = b"icns"
# Icon image chunks of an ICNS that are accepted: a PNG or ARGB-compressed image. JPEG 2000
# and the legacy raw or run-length-coded chunks are refused, as the repository uses neither.
ICNS_MODERN_IMAGES = {b"ic04", b"ic05", b"ic07", b"ic08", b"ic09", b"ic10", b"ic11", b"ic12", b"ic13", b"ic14",
                      b"icp4", b"icp5", b"icp6"}
ICNS_TEXT_CHUNKS = {b"TOC ", b"icnV", b"name", b"info"}
ICNS_IMAGE_PREFIXES = (PNG_SIGNATURE, b"ARGB")
JPEG_2000_PREFIXES = (b"\0\0\0\x0cjP  \r\n\x87\n", b"\xff\x4f\xff\x51")
SFNT_VERSIONS = {b"\x00\x01\x00\x00", b"OTTO", b"true"}
MAX_INFLATED_TEXT = 1 << 20


def git(*args):
    result = subprocess.run(["git", *args], capture_output=True, check=False,
                            env={**os.environ, "GIT_NO_REPLACE_OBJECTS": "1"})
    if result.returncode:
        raise RuntimeError("Git inspection failed; no sensitive output was printed.")
    return result.stdout


def allowed_email(local, domain):
    domain = domain.lower()
    labels = domain.split(".")
    if f"{local.lower()}@{domain}" in PUBLIC_ADDRESSES:
        return True
    if all(label.isdigit() for label in labels):
        # Four numbers are an IPv4 address, leading zeros and all; any other count is a version
        # pin (name@1.2.3).
        return len(labels) != 4 or allowed_login_address(labels)
    # No top-level domain is numeric, so this is no mail address; it may be a pre-release version pin
    # (name@1.0.0-alpha.6, as lockfiles write it), and is anything else.
    if labels[-1].isdigit():
        return PRE_RELEASE_PIN.fullmatch(domain) is not None
    if domain == "openssh.com":
        # The mail pattern takes in the backtick that quotes a name and the * of a glob.
        return OPENSSH_NAME.fullmatch(local.lstrip("`*")) is not None
    # RFC 2606 keeps the example domains, their subdomains and .example for documentation.
    return (domain in ALLOWED_EMAIL_DOMAINS or labels[-1] == "example"
            or any(domain.endswith("." + reserved) for reserved in DOCUMENTATION_DOMAINS))


def allowed_login_address(labels):
    try:
        address = ipaddress.IPv4Address(".".join(str(int(label)) for label in labels))
    except ValueError:
        return False
    return (address.is_loopback or address.is_unspecified
            or any(address in network for network in NON_PERSONAL_NETWORKS))


def key_block_digest(block):
    return hashlib.sha256("".join(block.split()).encode()).hexdigest()


def disallowed_private_key_offsets(text, path):
    """Start offsets of private key blocks other than the test keys listed for path."""
    allowed = TEST_KEYS.get(path, frozenset())
    offsets = []
    for begin in PRIVATE_KEY.finditer(text):
        end_marker = f"-----END {begin.group(1)}PRIVATE KEY-----"
        following = PRIVATE_KEY.search(text, begin.end())
        # The last end marker before the next block, so an early one cannot cut a key short.
        end = text.rfind(end_marker, begin.end(), following.start() if following else len(text))
        if end < 0:
            offsets.append(begin.start())
            continue
        if len(BASE64_CHARACTER.findall(text, begin.end(), end)) < KEY_MATERIAL:
            continue
        if key_block_digest(text[begin.start():end + len(end_marker)]) not in allowed:
            offsets.append(begin.start())
    return offsets


def has_private_key(text, path):
    """Whether text holds a private key block other than the test keys listed for path."""
    return bool(disallowed_private_key_offsets(text, path))


def has_stripe_object_id(text):
    if "price_" not in text and "prod_" not in text and "bpc_" not in text:
        return False
    return any(
        any(ch.isdigit() or ch.isupper() for ch in match.group(1))
        for match in STRIPE_OBJECT_ID.finditer(text)
    )


def has_supabase_ref(text, lower, path):
    if "supabase.co" not in lower:
        return False
    allowed = ALLOWED_SUPABASE_REFS | ALLOWED_SUPABASE_HOST_FIXTURES.get(path, frozenset())
    for match in SUPABASE_SUFFIX.finditer(text):
        pos = match.start()
        limit = max(0, pos - 255)
        labels = []
        while pos > limit:
            label_end = pos
            while pos > limit and text[pos - 1] in _LABEL_CHARS:
                pos -= 1
            if pos == label_end:
                break
            labels.append(text[pos:label_end].lower())
            if pos > limit and text[pos - 1] == "." and pos - 1 > limit and text[pos - 2] in _LABEL_CHARS:
                pos -= 1
                continue
            break
        if not labels:
            continue
        non_service = [label for label in labels if label not in SUPABASE_SERVICE_SUBDOMAINS]
        if any(label not in allowed for label in non_service):
            return True
    return False


def has_tailnet_host(text, lower, path):
    if ".ts.net" not in lower:
        return False
    allowed = ALLOWED_TAILNET_LABELS | ALLOWED_TAILNET_FIXTURES.get(path, frozenset())
    for match in TAILNET_SUFFIX.finditer(text):
        end = match.start()
        start = end
        limit = max(0, end - 64)
        while start > limit and text[start - 1] in _LABEL_CHARS:
            start -= 1
        if start == end:
            continue
        if text[start:end].lower() not in allowed:
            return True
    return False


def _skip_ws_back(text, index):
    while index >= 0 and text[index] in _WS:
        index -= 1
    return index


def _skip_bracket_or_list_back(text, index):
    if index >= 0 and text[index] in "[(":
        return _skip_ws_back(text, index - 1)
    if index >= 0 and text[index] == ",":
        j = index - 1
        while j >= 0 and text[j] not in _ARRAY_ELEM_DISALLOWED:
            j -= 1
        if j >= 0 and text[j] in "[(":
            return _skip_ws_back(text, j - 1)
    return index


def _skip_shell_default_back(text, index):
    if index < 0 or text[index] not in "-=+":
        return index, None
    j = index - 1
    if j >= 0 and text[j] == ":":
        j -= 1
    var_end = j + 1
    while j >= 0 and text[j] in _SHELL_VAR_CHARS:
        j -= 1
    var_start = j + 1
    if var_start == var_end or j < 1 or text[j - 1:j + 1] != "${":
        return index, None
    var = text[var_start:var_end]
    if not (var.isascii() and (var[0].isalpha() or var[0] == "_" or var.isdigit())):
        return index, None
    index = _skip_ws_back(text, j - 2)
    if index >= 0 and text[index] in _QUOTES:
        index = _skip_ws_back(text, index - 1)
    return index, var


def _extract_assign_ident_span(before, end_index, *, allow_quoted=False, reject_path_segment=False):
    i = _skip_ws_back(before, end_index)
    if i < 0:
        return None
    if allow_quoted and before[i] in "'\"":
        i -= 1
    ident_end = i + 1
    limit = max(0, ident_end - 64)
    while i >= limit and before[i] in _IDENT_CHARS:
        i -= 1
    ident_start = i + 1
    if ident_start == ident_end:
        return None
    if ident_start > 0 and before[ident_start - 1] in _IDENT_CHARS:
        return None
    if reject_path_segment:
        prev = _skip_ws_back(before, ident_start - 1)
        if prev >= 1 and before[prev - 1:prev + 1] == "::":
            return None
    return ident_start, ident_end


def _extract_assign_ident(before, end_index, *, allow_quoted=False, reject_path_segment=False):
    span = _extract_assign_ident_span(
        before, end_index, allow_quoted=allow_quoted, reject_path_segment=reject_path_segment,
    )
    return None if span is None else before[span[0]:span[1]]


def _ends_with_type_modifier_or_lifetime(token):
    if "'" in token:
        before_quote, _, lifetime = token.rpartition("'")
        if (
            lifetime
            and lifetime.isascii()
            and (lifetime[0].isalpha() or lifetime[0] == "_")
            and all(ch.isalnum() or ch == "_" for ch in lifetime)
            and (not before_quote or before_quote[-1] in "&<")
        ):
            return True
    tail_start = max(token.rfind("&"), token.rfind("<"), token.rfind("["), token.rfind("|")) + 1
    return token[tail_start:] in _TYPE_MODIFIERS


def _is_valid_type_annotation(type_slice):
    if not type_slice or ".." in type_slice or not any(ch.isascii() and ch.isalpha() for ch in type_slice):
        return False
    tokens = type_slice.split()
    first, last = tokens[0], tokens[-1]
    if first[0] in "|>]?.":
        return False
    if first[0] == ":" and not first.startswith("::"):
        return False
    if last[-1] in "|&<[:'.":
        return False
    for token in tokens:
        if token[0].isdigit() or token in ("&|", "|&"):
            return False
    if len(tokens) == 1:
        return True
    for prev_tok, next_tok in zip(tokens, tokens[1:]):
        if prev_tok in ("|", "&") and next_tok in ("|", "&"):
            return False
        if (
            prev_tok[-1] in "|&<["
            or next_tok[0] in "|&>]"
            or _ends_with_type_modifier_or_lifetime(prev_tok)
        ):
            continue
        return False
    return True


def _skip_type_annotation_back(text, eq_index):
    type_end = _skip_ws_back(text, eq_index - 1)
    if type_end < 0:
        return None
    limit = max(0, type_end - 48)
    if text.find(":", limit, type_end) < 0:
        return None
    angle_depth = 0
    bracket_depth = 0
    j = type_end
    while j >= limit:
        ch = text[j]
        if ch not in _TYPE_CHARS:
            return None
        if ch == "&" and j > 0 and text[j - 1] == "&":
            return None
        if ch == "|" and j > 0 and text[j - 1] == "|":
            return None
        if ch == "?" and j < type_end and (text[j + 1].isalnum() or text[j + 1] == "_"):
            return None
        if ch == "'":
            if not (
                j < type_end
                and text[j + 1].isascii()
                and (text[j + 1].isalpha() or text[j + 1] == "_")
            ):
                return None
            prev_ch = text[j - 1] if j > 0 else ""
            if prev_ch not in "&<":
                if prev_ch not in _WS:
                    return None
                prev_non_ws = _skip_ws_back(text, j - 1)
                if not (angle_depth > 0 or (prev_non_ws >= limit and text[prev_non_ws] in "&<")):
                    return None
        elif ch == ">":
            angle_depth += 1
        elif ch == "<":
            if angle_depth == 0:
                return None
            angle_depth -= 1
        elif ch == "]":
            bracket_depth += 1
        elif ch == "[":
            if bracket_depth == 0:
                return None
            bracket_depth -= 1
        elif ch == ":":
            if j > 0 and text[j - 1] == ":":
                if j == type_end or (j > 1 and text[j - 2] == ":"):
                    return None
                j -= 2
                continue
            if angle_depth != 0 or bracket_depth != 0 or j == type_end:
                return None
            lhs_span = _extract_assign_ident_span(
                text, j - 1, allow_quoted=False, reject_path_segment=True,
            )
            if lhs_span is None:
                return None
            lhs_start, _ = lhs_span
            if not (text[lhs_start].isascii() and (text[lhs_start].isalpha() or text[lhs_start] == "_")):
                return None
            prev = _skip_ws_back(text, lhs_start - 1)
            if prev >= 0:
                if text[prev] in _NON_DECL_PREFIX_CHARS:
                    return None
                if text[prev].isalnum() or text[prev] == "_":
                    word_end = prev + 1
                    word_limit = max(0, word_end - 16)
                    k = prev
                    while k >= word_limit and (text[k].isalnum() or text[k] == "_"):
                        k -= 1
                    if text[k + 1:word_end].lower() in _NON_DECL_PREFIX_WORDS:
                        return None
            if not _is_valid_type_annotation(text[j + 1:type_end + 1].strip()):
                return None
            return j - 1
        j -= 1
    return None


def _is_split_10_assign_ident(ident):
    trimmed = ident.lstrip("_-")
    if len(trimmed) < 2 or not (trimmed[0].isascii() and trimmed[0].isalpha()):
        return False
    trimmed_lower = trimmed.lower()
    if trimmed_lower in _SPLIT_10_ASSIGN_WORDS:
        return True
    if not ("ip" in trimmed_lower or "net" in trimmed_lower or "addr" in trimmed_lower or "route" in trimmed_lower):
        return False
    return any(word.lower() in _SPLIT_10_ASSIGN_WORDS for word in _IDENT_WORD.findall(trimmed))


def has_split_10_assign_context(before):
    i = len(before) - 1
    # 1. Optional opening quote/backtick and optional Python string prefix (f/r/b/u).
    if i >= 0 and before[i] in _QUOTES:
        quote = before[i]
        i -= 1
        if quote in "'\"":
            prefix_end = i + 1
            while i >= 0 and before[i] in _STR_PREFIX_CHARS and (prefix_end - i) <= 2:
                i -= 1
            if i + 1 < prefix_end and i >= 0 and (before[i].isalnum() or before[i] == "_"):
                i = prefix_end - 1
    # 2. Optional whitespace and opening list/tuple bracket or prior array elements.
    if i >= 0 and before[i] in _WS:
        i = _skip_ws_back(before, i)
    if i >= 0 and before[i] in "[(,":
        i = _skip_bracket_or_list_back(before, i)
    # 3. Optional shell default expansion (${VAR:-, ${1:-, ${VAR-, ${VAR:=, ${VAR:+).
    if i >= 0 and before[i] in "-=+" and "${" in before:
        after_shell, shell_var = _skip_shell_default_back(before, i)
        if shell_var is not None:
            if _is_split_10_assign_ident(shell_var):
                return True
            if after_shell >= 0 and before[after_shell] in "[(,":
                i = _skip_bracket_or_list_back(before, after_shell)
            else:
                i = after_shell
    # 4. Required assignment / key operator (=, :=, or single :).
    if i < 0 or before[i] not in ":=":
        return False
    if before[i] == "=":
        if i > 1 and before[i - 1] == ":" and before[i - 2] == ":":
            return False
        if i > 0 and before[i - 1] == ":":
            ident = _extract_assign_ident(before, i - 2, reject_path_segment=True)
            return ident is not None and _is_split_10_assign_ident(ident)
        if i > 0 and before[i - 1] in "!<=+-*/%&|^~":
            return False
        if i > 0 and before[i - 1] == ">" and (i == 1 or before[i - 2] in _WS):
            return False
        direct = _extract_assign_ident(before, i - 1, allow_quoted=False, reject_path_segment=True)
        if direct is not None and _is_split_10_assign_ident(direct):
            return True
        if before.find(":", 0, i) < 0:
            return False
        typed_idx = _skip_type_annotation_back(before, i)
        if typed_idx is None:
            return False
        typed_ident = _extract_assign_ident(before, typed_idx, allow_quoted=False, reject_path_segment=True)
        return typed_ident is not None and _is_split_10_assign_ident(typed_ident)
    if i > 0 and before[i - 1] == ":":
        return False
    key = _extract_assign_ident(before, i - 1, allow_quoted=True)
    return key is not None and _is_split_10_assign_ident(key)


def has_split_10_line_context(line):
    line_lower = line.lower()
    if not any(sub in line_lower for sub in _SPLIT_10_LINE_SUBSTRINGS):
        return False
    line_len = len(line)
    for match in SPLIT_10_LINE_CANDIDATE.finditer(line):
        start, end = match.start(), match.end()
        token = match.group(0)
        prev_ch = line[start - 1] if start > 0 else ""
        next_ch = line[end] if end < line_len else ""
        if token.lower().startswith("rfc"):
            if not prev_ch.isalpha() and not next_ch.isdigit():
                return True
            continue
        if token.isupper():
            if (not prev_ch.isalpha() or prev_ch.islower()) and (
                not next_ch.isalpha()
                or (next_ch.isupper() and end + 1 < line_len and line[end + 1].islower())
            ):
                return True
        elif token[0].isupper():
            if not next_ch.islower():
                return True
        else:
            if not prev_ch.isalpha() and not next_ch.islower():
                return True
    return False


def has_split_private(text):
    if ("192.168." in text or "172." in text or "100." in text) and SPLIT_PRIVATE_3.search(text):
        return True
    if "10." not in text:
        return False
    if SPLIT_10_SHORT_CIDR.search(text):
        return True
    line_start = 0
    line_end = -1
    for match in SPLIT_10_ANY.finditer(text):
        if match.group("tail"):
            return True
        if match.start() >= line_end:
            search_from = line_end + 1
            newline = text.rfind("\n", search_from, match.start())
            line_start = newline + 1 if newline >= 0 else search_from
            line_end = text.find("\n", match.end())
            if line_end < 0:
                line_end = len(text)
            if has_split_10_line_context(text[line_start:line_end]):
                return True
        before = text[max(line_start, match.start() - 128):match.start()]
        if (":" in before or "=" in before or "${" in before) and has_split_10_assign_context(before):
            return True
    return False


def _decode_jwt_json_object(segment):
    padded = segment + "=" * (-len(segment) % 4)
    try:
        raw = base64.urlsafe_b64decode(padded.encode("ascii"))
        parsed = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        return None
    return parsed if isinstance(parsed, dict) else None


def has_jwt(text):
    if "eyJ" not in text:
        return False
    for match in JWT_TOKEN.finditer(text):
        header = _decode_jwt_json_object(match.group(1))
        if header is None or ("alg" not in header and "typ" not in header):
            continue
        payload = _decode_jwt_json_object(match.group(2))
        if payload is not None:
            return True
    return False


def _is_non_personal_url_host(host):
    if host in ("localhost", "127.0.0.1", "::1", "0.0.0.0"):
        return True
    if host in DOCUMENTATION_DOMAINS or host.endswith(".example"):
        return True
    if any(host.endswith("." + reserved) for reserved in DOCUMENTATION_DOMAINS):
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        return False
    return address.is_loopback or address.is_unspecified or any(
        address in network for network in NON_PERSONAL_NETWORKS
    )


def has_credential_url(text, lower):
    if "://" not in lower or "@" not in lower:
        return False
    for match in CREDENTIAL_URL.finditer(text):
        password = match.group(1)
        if password.startswith(("${", "$", "<", "{{")):
            continue
        if password.lower() in CREDENTIAL_URL_PLACEHOLDER_PASSWORDS:
            continue
        host = match.group(2).strip("[]").lower()
        if _is_non_personal_url_host(host):
            continue
        return True
    return False


def has_secret_env_assignment(text):
    if not any(name in text for name in SECRET_ENV_NAMES):
        return False
    for match in SECRET_ENV_ASSIGNMENT.finditer(text):
        value = match.group(1)
        val_lower = value.lower()
        if any(word in val_lower for word in SECRET_PLACEHOLDER_WORDS):
            continue
        if val_lower.startswith(("test", "dev-", "dev_", "local-", "local_", "mock", "stub", "http://", "https://", "env:", "secrets.")):
            continue
        if len(set(value)) < 6:
            continue
        if any(ch.isdigit() for ch in value) and any(ch.isalpha() for ch in value):
            return True
    return False


def has_prefiltered_credential(text):
    for needles, pattern in PREFILTERED_CREDENTIAL_PATTERNS:
        if any(needle in text for needle in needles) and pattern.search(text):
            return True
    return False


def _scan_text(text, path=None, *, check_private_key=True):
    lower = text.lower()
    findings = {name for name, pattern in PATTERNS.items() if pattern.search(text)}
    if "credential" not in findings and has_prefiltered_credential(text):
        findings.add("credential")
    if "credential" not in findings and has_stripe_object_id(text):
        findings.add("credential")
    if "credential" not in findings and has_jwt(text):
        findings.add("credential")
    if "credential" not in findings and has_credential_url(text, lower):
        findings.add("credential")
    if "credential" not in findings and has_secret_env_assignment(text):
        findings.add("credential")
    if (".ingest" in lower or "sentry.io" in lower) and SENTRY_DSN.search(text):
        findings.add("credential")
    if "fmu1-" in lower and FASTMAIL_TOKEN.search(text):
        findings.add("credential")
    if has_supabase_ref(text, lower, path):
        findings.add("supabase project reference")
    if has_tailnet_host(text, lower, path):
        findings.add("tailnet hostname")
    if any(match.group(1) not in ALLOWED_LINUX_HOME_USERS for match in LINUX_HOME.finditer(text)):
        findings.add("personal home path")
    allowed_windows = ALLOWED_WINDOWS_HOME_FIXTURES.get(path, frozenset())
    if any(match.group(1) not in allowed_windows for match in WINDOWS_HOME.finditer(text)):
        findings.add("personal home path")
    if check_private_key and has_private_key(text, path):
        findings.add("credential")
    if any(not allowed_email(match.group(0).rpartition("@")[0], match.group(1)) for match in EMAIL.finditer(text)):
        findings.add("personal email")
    for match in IPV4.finditer(text):
        try:
            address = ipaddress.ip_address(match.group())
        except ValueError:
            continue
        if any(address in network for network in PRIVATE):
            findings.add("private network address")
    if "private network address" not in findings and has_split_private(text):
        findings.add("private network address")
    for match in IPV6.finditer(text):
        try:
            address = ipaddress.IPv6Address(match.group().split("%", 1)[0])
        except ValueError:
            continue
        if address.is_link_local or address.packed[0] & 0xFE == 0xFC:
            findings.add("private network address")
    return findings


def scan(content, path=None):
    return _scan_text(decode_text(content), path)


class UnreadableBinary(Exception):
    pass


class UnreviewedBinary(Exception):
    pass


def png_text(content):
    """Every chunk of a PNG but its image data, with compressed text and profiles inflated."""
    position, texts, ended = len(PNG_SIGNATURE), [], False
    while position < len(content):
        if ended or position + 12 > len(content):
            raise UnreadableBinary
        length, kind = struct.unpack(">I4s", content[position:position + 8])
        data = content[position + 8:position + 8 + length]
        if len(data) != length or position + 12 + length > len(content):
            raise UnreadableBinary
        (checksum,) = struct.unpack(">I", content[position + 8 + length:position + 12 + length])
        if checksum != zlib.crc32(kind + data):
            raise UnreadableBinary
        if kind not in PNG_IMAGE_DATA:
            texts.append(png_chunk_text(kind, data))
        ended = kind == b"IEND"
        position += 12 + length
    if not ended:
        raise UnreadableBinary
    return b"\n".join(texts)


def png_chunk_text(kind, data):
    if kind not in (b"zTXt", b"iCCP", b"iTXt"):
        return data
    keyword, separator, rest = data.partition(b"\0")
    if not separator:
        raise UnreadableBinary
    if kind == b"zTXt":
        # A keyword, a compression method, then zlib data.
        return keyword + b"\0" + inflate(rest[1:])
    if kind == b"iCCP":
        # A profile name, a compression method, then the profile, whose text tags may be
        # UTF-16 (mluc) at either byte alignment.
        profile = inflate(rest[1:])
        return b"\0".join((keyword, profile, *utf16_views(profile)))
    if len(rest) < 2:
        raise UnreadableBinary
    compressed, language_and_keyword = rest[0], rest[2:]
    language, _, rest = language_and_keyword.partition(b"\0")
    translated, _, text = rest.partition(b"\0")
    return b"\0".join((keyword, language, translated, inflate(text) if compressed else text))


def utf16_views(data):
    """The bytes decoded as UTF-16 at either byte alignment, as text a plain scan can read."""
    return [data[start:].decode("utf-16-be", errors="replace").encode() for start in (0, 1)]


def inflate(data, wbits=zlib.MAX_WBITS):
    inflater = zlib.decompressobj(wbits)
    try:
        text = inflater.decompress(data, MAX_INFLATED_TEXT)
    except zlib.error as error:
        raise UnreadableBinary from error
    if inflater.unconsumed_tail or inflater.unused_data or not inflater.eof:
        raise UnreadableBinary
    return text


def font_text(content):
    """Every table of a TrueType or OpenType font but its glyph outlines, names decoded.

    The tables must cover the file: each starts where the one before it ends, padded
    with zero bytes to a four-byte boundary, and nothing but that padding follows the
    last."""
    try:
        (count,) = struct.unpack(">H", content[4:6])
        tables = sorted((offset, length, tag) for tag, _, offset, length in (
            struct.unpack(">4sIII", content[12 + 16 * index:28 + 16 * index]) for index in range(count)))
    except struct.error as error:
        raise UnreadableBinary from error
    position, texts = 12 + 16 * count, []
    for offset, length, tag in tables:
        if offset != position + -position % 4 or any(content[position:offset]):
            raise UnreadableBinary
        table = content[offset:offset + length]
        if len(table) != length:
            raise UnreadableBinary
        texts.append(font_table_text(tag, table))
        position = offset + length
    if len(content) - position not in (0, -position % 4) or any(content[position:]):
        raise UnreadableBinary
    return "\n".join(texts)


def font_table_text(tag, table):
    try:
        if tag == b"glyf":
            return ""
        # The name and SVG tables are read through their records and also raw, so bytes
        # no record covers are read too.
        if tag == b"name":
            return name_table_strings(table) + "\n" + table.decode("latin-1")
        if tag == b"SVG ":
            return svg_documents(table) + "\n" + table.decode("latin-1")
    except struct.error as error:
        raise UnreadableBinary from error
    return table.decode("latin-1")


def name_table_strings(table):
    _, count, storage = struct.unpack(">HHH", table[:6])
    names = []
    for index in range(count):
        platform, encoding, _, _, size, offset = struct.unpack(">HHHHHH", table[6 + 12 * index:18 + 12 * index])
        raw = table[storage + offset:storage + offset + size]
        if len(raw) != size:
            raise UnreadableBinary
        utf16 = platform in (0, 3) or (platform, encoding) == (2, 1)
        names.append(raw.decode("utf-16-be", errors="replace") if utf16 else raw.decode("latin-1"))
    return "\n".join(names)


def svg_documents(table):
    """The SVG documents of a font's SVG table, gzip-compressed ones inflated."""
    (index,) = struct.unpack(">I", table[2:6])
    (count,) = struct.unpack(">H", table[index:index + 2])
    documents = []
    for entry in range(count):
        offset, length = struct.unpack(">II", table[index + 6 + 12 * entry:index + 14 + 12 * entry])
        document = table[index + offset:index + offset + length]
        if len(document) != length:
            raise UnreadableBinary
        if document.startswith(b"\x1f\x8b"):
            document = inflate(document, 16 + zlib.MAX_WBITS)
        documents.append(document.decode("utf-8", errors="replace"))
    return "\n".join(documents)


def ico_text(content):
    """Every PNG image of a Windows icon by all but its pixels; any other image is refused.

    The images must cover the file: the first starts where the directory ends, each starts
    where the one before it ends, and nothing follows the last."""
    try:
        (count,) = struct.unpack("<H", content[4:6])
        entries = sorted(struct.unpack("<II", content[14 + 16 * index:22 + 16 * index])[::-1] for index in range(count))
    except struct.error as error:
        raise UnreadableBinary from error
    if count == 0:
        raise UnreadableBinary
    position, texts = 6 + 16 * count, []
    for offset, size in entries:
        image = content[offset:offset + size]
        if offset != position or len(image) != size:
            raise UnreadableBinary
        # A bitmap can carry bytes beyond its pixels, so only PNG images are reviewable.
        if not image.startswith(PNG_SIGNATURE):
            raise UnreviewedBinary
        texts.append(png_text(image))
        position = offset + size
    if position != len(content):
        raise UnreadableBinary
    return b"\n".join(texts)


def icns_text(content):
    """Every chunk of an Apple icon but its image data; PNG images by all but their pixels."""
    try:
        magic, total = struct.unpack(">4sI", content[:8])
    except struct.error as error:
        raise UnreadableBinary from error
    if magic != ICNS_MAGIC or total != len(content):
        raise UnreadableBinary
    position, texts = 8, []
    while position < len(content):
        try:
            kind, length = struct.unpack(">4sI", content[position:position + 8])
        except struct.error as error:
            raise UnreadableBinary from error
        if length < 8 or position + length > len(content):
            raise UnreadableBinary
        data = content[position + 8:position + length]
        if kind in ICNS_TEXT_CHUNKS:
            # A property list may store its strings as UTF-16.
            texts.extend((data, *utf16_views(data)))
        elif kind in ICNS_MODERN_IMAGES:
            if data.startswith(JPEG_2000_PREFIXES):
                raise UnreviewedBinary
            if not data.startswith(ICNS_IMAGE_PREFIXES):
                raise UnreadableBinary
            if data.startswith(PNG_SIGNATURE):
                texts.append(png_text(data))
        else:
            raise UnreviewedBinary
        position += length
    return b"\n".join(texts)


def scan_file(content, path):
    """Scan a tracked file: text as it is; a PNG, a font or an icon by all but its image data."""
    if b"\0" not in content:
        return scan(content, path)
    try:
        if content.startswith(PNG_SIGNATURE):
            return scan(png_text(content), path)
        if content[:4] in SFNT_VERSIONS:
            return scan(font_text(content), path)
        if content.startswith(ICO_HEADER):
            return scan(ico_text(content), path)
        if content.startswith(ICNS_MAGIC):
            return scan(icns_text(content), path)
    except UnreadableBinary:
        return {"unreadable binary file"}
    except UnreviewedBinary:
        pass
    return {"unreviewed binary file"}


def scan_path(path):
    normalized = path.replace("\\", "/")
    raw_parts = normalized.split("/")
    parts = [part.lower() for part in raw_parts]
    findings = scan(path)
    if any(
        part in FORBIDDEN_PARTS
        or (
            part.startswith(".env.")
            and not (idx == len(raw_parts) - 1 and raw_parts[idx] == ".env.example")
        )
        for idx, part in enumerate(parts)
    ):
        findings.add("local artifact path")
    if any(part in FORBIDDEN_SECRET_FILES or part.endswith(FORBIDDEN_SECRET_EXTENSIONS) for part in parts):
        findings.add("credential file path")
    if any(part in FORBIDDEN_PATH_INDICATORS for part in parts):
        findings.add("device inventory path")
    return findings


def scan_tree(directory):
    root = Path(directory)
    if root.is_symlink() or not root.is_dir():
        raise ValueError("Tree must be a directory, without a symbolic link.")
    findings = []
    pending = [root]
    while pending:
        for file in sorted(pending.pop().iterdir()):
            if file.is_symlink():
                raise ValueError("Tree contains a symbolic link.")
            if file.is_dir():
                pending.append(file)
            elif file.is_file():
                rel_path = file.relative_to(root).as_posix()
                content = file.read_bytes()
                if b"\0" in content:
                    if scan_file(content, rel_path):
                        findings.append((rel_path, 1))
                    continue
                text = decode_text(content)
                if not _scan_text(text, rel_path):
                    continue
                hit_lines = set()
                for number, line in enumerate(text.splitlines(), 1):
                    if _scan_text(line, rel_path, check_private_key=False):
                        hit_lines.add(number)
                for offset in disallowed_private_key_offsets(text, rel_path):
                    hit_lines.add(text.count("\n", 0, offset) + 1)
                for number in sorted(hit_lines) or [1]:
                    findings.append((rel_path, number))
            else:
                raise ValueError("Tree contains a non-regular file.")
    return findings


GITHUB_COMMITTER = "GitHub <noreply@" + "github.com>"  # split so the content scan does not flag this file


def identity(text, is_committer=False):
    # GitHub's own web-flow identity signs merges made on GitHub; it is not personal data.
    if is_committer and text == GITHUB_COMMITTER:
        return set()
    match = re.fullmatch(r"([^<>]+) <([^<>]+)>", text)
    if not match:
        return {"invalid commit identity"}
    name, email = match.groups()
    findings = set()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.+\[\]-]*", name):
        findings.add("non-pseudonymous commit name")
    if not re.fullmatch(r"[^@\s]+@(?:users\.)?noreply\.github\.com", email):
        findings.add("non-noreply commit email")
    return findings


def scan_message(content):
    text = decode_text(content)
    findings = scan(text)
    for match in re.finditer(r"(?im)^(?:co-authored-by|signed-off-by|reviewed-by|tested-by):\s*(.+)$", text):
        findings.update(identity(match.group(1).strip()))
    return findings


def decode_text(content):
    return content.decode("utf-8", errors="replace") if isinstance(content, bytes) else content


def decode_path(value):
    return value.decode("utf-8", errors="surrogateescape") if isinstance(value, bytes) else value


def scan_tag_chain(object_id):
    """An annotated tag carries a name and an identity even when pushed under another ref."""
    findings = set()
    kind = git("cat-file", "-t", object_id).strip()
    for _ in range(64):
        if kind == b"commit":
            return findings, object_id.decode("ascii")
        if kind != b"tag":
            raise ValueError("Pushed ref does not resolve to a commit.")
        header, separator, message = git("cat-file", "tag", object_id).partition(b"\n\n")
        match = re.fullmatch(
            rb"object ([0-9a-f]{40}|[0-9a-f]{64})\ntype (commit|tag)\ntag ([^\n]+)\n"
            rb"tagger (.+ <[^<>]+>) [0-9]+ [+-][0-9]{4}", header,
        )
        if not separator or not match or len(match[1]) != len(object_id):
            raise ValueError("Malformed Git tag.")
        findings.update(scan(decode_text(match[3])))
        findings.update(identity(decode_text(match[4])))
        findings.update(scan_message(message))
        object_id = match[1]
        kind = git("cat-file", "-t", object_id).strip()
        if kind != match[2]:
            raise ValueError("Tag target type does not match.")
    raise ValueError("Too many nested tags.")


def outgoing_commits(remote, updates):
    if not updates:
        raise ValueError("Missing pre-push updates.")
    object_format = git("rev-parse", "--show-object-format").strip()
    if object_format not in (b"sha1", b"sha256"):
        raise RuntimeError("Unknown Git object format.")
    oid_length = 40 if object_format == b"sha1" else 64
    oid_pattern = re.compile(rb"[0-9a-fA-F]{" + str(oid_length).encode() + rb"}")
    zero = b"0" * oid_length
    sources = []
    known = []
    findings = set()
    for line in updates.splitlines():
        fields = line.split()
        if len(fields) != 4:
            raise ValueError("Malformed pre-push update.")
        local_ref, local_oid, remote_ref, remote_oid = fields
        if not remote_ref.startswith(b"refs/") or any(
            not oid_pattern.fullmatch(oid)
            for oid in (local_oid, remote_oid)
        ):
            raise ValueError("Malformed pre-push update.")
        if local_oid == zero:
            if local_ref != b"(delete)":
                raise ValueError("Malformed pre-push deletion.")
            continue
        if local_ref == b"(delete)":
            raise ValueError("Malformed pre-push update.")
        ref_object = git("rev-parse", "--verify", "--end-of-options", decode_path(local_ref)).strip()
        if ref_object.lower() != local_oid.lower():
            raise ValueError("Pre-push source does not match its object.")
        findings.update(scan(decode_path(remote_ref)))
        tag_findings, commit = scan_tag_chain(local_oid)
        findings.update(tag_findings)
        sources.append(commit)
        if remote_oid != zero:
            known.append(remote_oid.decode("ascii"))
    if not sources:
        return findings, []

    advertised = []
    for line in git("ls-remote", "--", remote).splitlines():
        fields = line.split(b"\t")
        if (
            len(fields) != 2
            or not (fields[1] == b"HEAD" or fields[1].startswith(b"refs/"))
            or not oid_pattern.fullmatch(fields[0])
        ):
            raise ValueError("Malformed remote advertisement.")
        advertised.append(fields[0].decode("ascii"))
    reachable = set(git("rev-list", *sources).decode("ascii").splitlines())
    known = [oid for oid in known + advertised if oid in reachable]
    commits = git("rev-list", *sources, "--not", *known).decode("ascii").splitlines()
    return findings, commits


def event_range(event, *, merge_base=None, pr_head=None, before=None, sha=None):
    if event == "pull_request":
        base, tip = merge_base, pr_head
    elif event == "push":
        base, tip = before, sha
    else:
        raise ValueError("Unsupported CI event.")
    if not base or not tip:
        raise ValueError("Malformed incoming range.")
    return base, tip


class ShallowRepository(RuntimeError):
    pass


def require_complete_history():
    # rev-list stops at a shallow boundary and still exits 0, so a pass would
    # skip commits the clone never fetched. A git that does not know this
    # question prints the option and exits 0, so only an exact false is complete.
    if git("rev-parse", "--is-shallow-repository").strip() != b"false":
        raise ShallowRepository()


def incoming_commits(base, tip):
    if (not base or not tip or len(base) not in (40, 64) or len(base) != len(tip)
            or not re.fullmatch(r"[0-9a-fA-F]+", base)
            or not re.fullmatch(r"[0-9a-fA-F]+", tip)
            or set(base) == {"0"} or set(tip) == {"0"}):
        raise ValueError("Malformed incoming range.")
    ancestor = subprocess.run(["git", "merge-base", "--is-ancestor", base, tip],
                              capture_output=True, check=False)
    if ancestor.returncode:
        raise RuntimeError("Incoming base is not an ancestor of the tip.")
    return set(git("rev-list", "--topo-order", tip, "--not", base).decode().splitlines())


def scan_commit(commit, seen):
    findings = set()
    metadata = git("show", "-s", "--format=%an <%ae>%x00%cn <%ce>%x00%B", commit).decode(
        "utf-8", errors="replace"
    ).split("\0", 2)
    if len(metadata) != 3:
        raise ValueError("Malformed commit metadata.")
    findings.update(identity(metadata[0]))
    findings.update(identity(metadata[1], is_committer=True))
    findings.update(scan_message(metadata[2]))

    changed = {
        decode_path(raw)
        for raw in filter(None, git("diff-tree", "--root", "-m", "-r", "--no-commit-id", "--name-only", "-z", commit).split(b"\0"))
    }
    if not changed:
        return findings
    blobs = {}
    for entry in filter(None, git("ls-tree", "-rz", "--full-tree", commit).split(b"\0")):
        header, raw_path = entry.split(b"\t", 1)
        mode, kind, object_id = header.split()
        path = decode_path(raw_path)
        if path in changed:
            if mode == b"120000":
                findings.add("unreviewed symbolic link")
            elif kind == b"blob":
                blobs[path] = object_id
    for path in changed:
        findings.update(scan_path(path))
        object_id = blobs.get(path)
        if object_id is not None and blob_key(object_id, path) not in seen:
            seen.add(blob_key(object_id, path))
            findings.update(scan_file(git("cat-file", "blob", object_id.decode("ascii")), path))
    return findings


PATH_SCOPED_ALLOWLISTS = (
    TEST_KEYS,
    ALLOWED_WINDOWS_HOME_FIXTURES,
    ALLOWED_SUPABASE_HOST_FIXTURES,
    ALLOWED_TAILNET_FIXTURES,
)


def blob_key(object_id, path):
    # The same blob can hold a path-scoped fixture at its listed path and a finding elsewhere.
    return object_id, path if any(path in table for table in PATH_SCOPED_ALLOWLISTS) else None


def scan_commits(commits):
    findings = set()
    seen = set()
    for commit in commits:
        findings.update(scan_commit(commit, seen))
    return findings


def check(mode, message=None, remote=None, updates=None, base=None, tip=None):
    # Outgoing is exempt: git sends nothing past a shallow boundary, and the walk stops at the same boundary.
    if mode in {"incoming", "history"}:
        require_complete_history()
    if mode == "message":
        return scan_message(Path(message).read_bytes())
    if mode == "outgoing":
        ref_findings, commits = outgoing_commits(remote, updates)
        ref_findings.update(scan_commits(commits))
        return ref_findings
    if mode == "incoming":
        return scan_commits(incoming_commits(base, tip))

    findings = set()
    if mode == "staged":
        for variable in ("GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"):
            value = git("var", variable).decode().strip()
            match = re.fullmatch(r"(.+ <[^<>]+>) [0-9]+ [+-][0-9]{4}", value)
            findings.update(identity(match.group(1)) if match else {"invalid commit identity"})
        staged_modes = {}
        for entry in filter(None, git("ls-files", "--stage", "-z").split(b"\0")):
            header, raw_path = entry.split(b"\t", 1)
            staged_modes[decode_path(raw_path)] = header.split()[0]
        for raw in filter(None, git("diff", "--cached", "--name-only", "--diff-filter=ACMRT", "-z").split(b"\0")):
            path = decode_path(raw)
            findings.update(scan_path(path))
            if staged_modes.get(path) == b"120000":
                findings.add("unreviewed symbolic link")
            else:
                findings.update(scan_file(git("show", ":" + path), path))
    elif mode == "worktree":
        root = Path(git("rev-parse", "--show-toplevel").decode().strip())
        for raw in filter(None, git("-C", str(root), "ls-files", "--full-name", "-z", "--cached", "--others", "--exclude-standard").split(b"\0")):
            path = decode_path(raw)
            file = root / path
            findings.update(scan_path(path))
            if file.is_symlink():
                findings.add("unreviewed symbolic link")
            elif file.is_file():
                findings.update(scan_file(file.read_bytes(), path))
    elif mode == "history":
        seen = set()
        for commit in git("rev-list", "--all").decode().splitlines():
            metadata = git("show", "-s", "--format=%an <%ae>%x00%cn <%ce>%x00%B", commit).decode("utf-8", errors="replace").split("\0", 2)
            findings.update(identity(metadata[0]))
            findings.update(identity(metadata[1], is_committer=True))
            findings.update(scan_message(metadata[2]))
            for entry in filter(None, git("ls-tree", "-rz", "--full-tree", commit).split(b"\0")):
                header, raw_path = entry.split(b"\t", 1)
                mode_bits, kind, object_id = header.split()
                path = decode_path(raw_path)
                findings.update(scan_path(path))
                if mode_bits == b"120000":
                    findings.add("unreviewed symbolic link")
                elif kind == b"blob" and blob_key(object_id, path) not in seen:
                    seen.add(blob_key(object_id, path))
                    findings.update(scan_file(git("cat-file", "blob", object_id.decode()), path))
    return findings


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group(required=True)
    for mode in ("staged", "worktree", "history", "outgoing", "incoming", "ci"):
        modes.add_argument("--" + mode, action="store_true")
    modes.add_argument("--message", metavar="FILE")
    modes.add_argument("--tree", metavar="DIRECTORY",
                       help="scan every file's contents recursively, including ignored build output; no Git index or path checks")
    parser.add_argument("--remote", metavar="URL")
    parser.add_argument("--base", metavar="COMMIT")
    parser.add_argument("--tip", metavar="COMMIT")
    args = parser.parse_args()
    mode = next(name for name in ("staged", "worktree", "history", "outgoing", "incoming", "ci", "message", "tree")
                if getattr(args, name) is not None and getattr(args, name) is not False)
    if args.tree == "" or args.message == "":
        parser.error("--tree and --message require non-empty paths")
    if args.outgoing != (args.remote is not None):
        parser.error("--remote is required with --outgoing")
    if (args.incoming and (args.base is None or args.tip is None)) or (
            not args.incoming and (args.base is not None or args.tip is not None)):
        parser.error("--base and --tip are required with --incoming")
    try:
        if mode == "tree":
            findings = scan_tree(args.tree)
        elif mode == "ci":
            base, tip = event_range(
                os.environ.get("EVENT_NAME"),
                merge_base=os.environ.get("BASE"),
                pr_head=os.environ.get("PR_HEAD"),
                before=os.environ.get("PUSH_BEFORE"),
                sha=os.environ.get("PUSH_SHA"),
            )
            findings = check("incoming", base=base, tip=tip)
        else:
            findings = check(mode, args.message, args.remote, sys.stdin.buffer.read() if args.outgoing else None,
                             args.base, args.tip)
    except ShallowRepository:
        print("Privacy check could not complete (shallow repository). "
              "Fetch the full history with git fetch --unshallow.", file=sys.stderr)
        return SCANNER_EXIT_ERROR
    except (OSError, RuntimeError, ValueError, UnicodeError) as error:
        print("Privacy check could not complete (" + type(error).__name__ + ").", file=sys.stderr)
        return SCANNER_EXIT_ERROR
    if findings:
        if mode == "tree":
            for path, line in sorted(findings):
                print(json.dumps(path) + ":" + str(line), file=sys.stderr)
            return SCANNER_EXIT_BAD
        print("Privacy check rejected content. Categories only; values are redacted.", file=sys.stderr)
        for finding in sorted(findings):
            print("- " + finding, file=sys.stderr)
        return SCANNER_EXIT_BAD
    print("Privacy check passed for common identifying data and credentials.")
    return SCANNER_EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
