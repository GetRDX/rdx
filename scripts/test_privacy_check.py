#!/usr/bin/env python3
"""Run isolated privacy-check regression tests with standard-library unittest."""

import base64
import gzip
import hashlib
import io
import os
import plistlib
import re
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock
import zlib

# `python3 -m unittest scripts/test_privacy_check.py` loads this file from the repository
# root, where the script under test is not on the import path.
sys.path.insert(0, str(Path(__file__).resolve().parent))
import privacy_check  # noqa: E402


WEB_FLOW_EMAIL = "noreply@" + "github.com"
PERSONAL_EMAIL = ("person@" + "privacy.invalid").encode()
# Bytes the mail pattern matches, as compressed pixels and glyph outlines happen to hold.
LOOKS_LIKE_MAIL = b"\x00\x9cX@" + b"lBl2u.T\xfe"  # split so the content scan does not flag this file
BEGIN_KEY = "-----BEGIN OPENSSH " + "PRIVATE KEY-----"  # split so the content scan does not flag this file
END_KEY = "-----END OPENSSH " + "PRIVATE KEY-----"
# Long enough to hold key material; the bytes open nothing.
KEY_BLOCK = BEGIN_KEY + "\nb3BlbnNzaC1rZXktdjEAAAAA" + "A" * 48 + "\n" + END_KEY + "\n"
# The phone app's throwaway test key, which TEST_KEYS lists at this path.
LISTED_KEY_PATH = "apps/ios/StdioTests/Fixtures/plain_ed25519.pem"
REPOSITORY = Path(__file__).resolve().parent.parent


def generated_key_block():
    """A key-sized block of fresh random bytes, which open nothing."""
    return BEGIN_KEY + "\n" + base64.b64encode(os.urandom(48)).decode() + "\n" + END_KEY + "\n"


def listing(path, block):
    """TEST_KEYS with block listed for path, by the documented digest: SHA-256, whitespace removed."""
    return mock.patch.dict(privacy_check.TEST_KEYS,
                           {path: frozenset({hashlib.sha256("".join(block.split()).encode()).hexdigest()})})


def png(*chunks):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    header = chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 0, 0, 0, 0))
    body = b"".join(chunk(kind, data) for kind, data in chunks)
    return b"\x89PNG\r\n\x1a\n" + header + body + chunk(b"IEND", b"")


UTF16_NAME_ENCODINGS = {(0, 3), (2, 1), (3, 1)}


def name_table(names, unreferenced=b""):
    """A name table of (platform, text) or (platform, encoding, text) records, then storage no record names."""
    records = strings = b""
    for name in names:
        platform, encoding, text = name if len(name) == 3 else (name[0], 1 if name[0] == 3 else 0, name[1])
        data = text.encode("utf-16-be" if (platform, encoding) in UTF16_NAME_ENCODINGS else "latin-1")
        records += struct.pack(">HHHHHH", platform, encoding, 0, 1, len(data), len(strings))
        strings += data
    return struct.pack(">HHH", 0, len(names), 6 + len(records)) + records + strings + unreferenced


def svg_table(document, unreferenced=b""):
    """An SVG table holding one document for glyph 1, then bytes no document covers."""
    index = struct.pack(">HHHII", 1, 1, 1, 14, len(document))
    return struct.pack(">HII", 0, 10, 0) + index + document + unreferenced


def font(*names, tables=(), version=b"\x00\x01\x00\x00", padding=b"\0", trailing=b"", name_storage=b""):
    """A font file: a glyph table, a name table of `names` and `name_storage`, then `tables`.

    Each table starts on a four-byte boundary, as the format requires, padded with `padding`."""
    tables = ((b"glyf", LOOKS_LIKE_MAIL), (b"name", name_table(names, name_storage)), *tables)
    offset = 12 + 16 * len(tables)
    directory = body = b""
    for tag, data in tables:
        body += padding * (-len(body) % 4)
        directory += tag + struct.pack(">III", 0, offset + len(body), len(data))
        body += data
    return version + struct.pack(">HHHH", len(tables), 0, 0, 0) + directory + body + trailing


def dib(width=1, height=1):
    """A BMP image as an ICO holds it: a 40-byte header with the height doubled, then pixels and a mask."""
    header = struct.pack("<IiiHHIIiiII", 40, width, height * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    return header + LOOKS_LIKE_MAIL * 2


def ico(*images, count=None, gap=b""):
    """An ICO file of images, each a PNG or a DIB, laid out back to back after the directory."""
    offset = 6 + 16 * len(images) + len(gap)
    directory = body = b""
    for image in images:
        directory += struct.pack("<BBBBHHII", 1, 1, 0, 0, 1, 32, len(image), offset + len(body))
        body += image
    header = struct.pack("<HHH", 0, 1, len(images) if count is None else count)
    return header + directory + gap + body


def icns(*chunks, length=None):
    """An ICNS file of (type, data) chunks, with the length its header states."""
    body = b"".join(kind + struct.pack(">I", 8 + len(data)) + data for kind, data in chunks)
    return b"icns" + struct.pack(">I", 8 + len(body) if length is None else length) + body


class ContentTests(unittest.TestCase):
    def test_synthetic_and_noreply_addresses(self):
        self.assertFalse(privacy_check.scan("person@example.invalid bot@users.noreply.github.com"))

    def test_sensitive_categories(self):
        rejected_email = "person@" + "privacy.invalid"
        cases = {
            rejected_email: "personal email",
            "/" + "Users/fictional": "personal home path",
            "C:" + "\\Users\\fictional": "personal home path",
            '{"path": "C:' + '\\\\Users\\\\fictional\\\\rdx.exe"}': "personal home path",
            "192." + "168.4.8": "private network address",
            "100." + "64.4.8": "private network address",
            "ghp" + "_" + "a" * 36: "credential",
            "-----BEGIN " + "PRIVATE KEY-----": "credential",
        }
        for value, category in cases.items():
            with self.subTest(category=category):
                self.assertIn(category, privacy_check.scan(value))

    def test_documentation_networks(self):
        self.assertFalse(privacy_check.scan("127.0.0.1 0.0.0.0 192.0.2.1 198.51.100.2 203.0.113.3"))

    def test_versions_logins_ssh_names_and_documentation_names_are_not_mail(self):
        values = ("stdio-helper@" + "0.3.5", "pnpm@" + "11.1.1", "pkg@" + "1.2.3", "postject@" + "1.0.0-alpha.6",
                  "pkg@" + "2.0.0-rc.1", "dev@" + "127.0.0.1",
                  "root@" + "0.0.0.0", "dev@" + "127.000.000.001", "dev@" + "192.0.2.7", "dev@" + "198.51.100.7", "dev@" + "203.0.113.7",
                  "ops@" + "edge.example.com", "dev@" + "host.example",
                  "ssh-ed25519-cert-v01@" + "openssh.com", "chacha20-poly1305@" + "openssh.com",
                  "auth-agent@" + "openssh.com", "`sk-ssh-ed25519@" + "openssh.com`",
                  "`*-cert-v01@" + "openssh.com`")
        for value in values:
            with self.subTest(value=value):
                self.assertFalse(privacy_check.scan(value))

    def test_the_projects_public_support_address_is_not_personal(self):
        self.assertFalse(privacy_check.scan("Email " + "support@" + "getrdx.io" + " for help"))
        for value in ("dan@" + "getrdx.io", "support@" + "getrdx.io.example.net", "xsupport@" + "getrdx.io"):
            with self.subTest(value=value):
                self.assertIn("personal email", privacy_check.scan(value))

    def test_mail_at_an_address_or_a_numbered_domain_is_mail(self):
        values = ("person@" + "example.com.privacy.invalid", "jsmith@" + "255.255.255.255",
                  "jane@" + "gmail.com.2", "jane@" + "mail.3.4", "jane@" + "1.2.3-mail.com",
                  "jane@" + "mail-1.2.3.4", "jsmith@" + "255.255.255.0255",
                  "jsmith@" + "1.2.3.999", "keepalive@" + "openssh.com",
                  "Damien@" + "openssh.com", "first.last@" + "openssh.com", "`jdoe@" + "openssh.com`")
        for value in values:
            with self.subTest(value=value):
                self.assertIn("personal email", privacy_check.scan(value))

    def test_key_markers_and_placeholders_too_short_for_a_key_are_not_keys(self):
        values = (
            # A key parser's own markers.
            'let begin = "' + BEGIN_KEY + '"\nlet end = "' + END_KEY + '"',
            # A block a test fills in at run time.
            BEGIN_KEY + "\n\\(blob.base64EncodedString())\n" + END_KEY,
            BEGIN_KEY + "\\ntest\\n" + END_KEY,
        )
        for value in values:
            with self.subTest(value=value):
                self.assertFalse(privacy_check.scan(value, "apps/ios/Stdio/Other.swift"))

    def test_a_listed_key_passes_only_at_its_path_and_only_itself(self):
        path, listed = "apps/ios/Fixtures/test.pem", generated_key_block()
        self.assertIn("credential", privacy_check.scan(listed, path))
        with listing(path, listed):
            self.assertFalse(privacy_check.scan(listed, path))
            indented = "".join("    " + line + "\n" for line in listed.splitlines())
            self.assertFalse(privacy_check.scan(indented, path))
            self.assertIn("credential", privacy_check.scan(listed, "apps/ios/Stdio/Other.swift"))
            self.assertIn("credential", privacy_check.scan(listed))
            self.assertIn("credential", privacy_check.scan(listed + KEY_BLOCK, path))
            self.assertIn("credential", privacy_check.scan(listed + "ghp" + "_" + "a" * 36, path))
            self.assertIn("credential", privacy_check.scan(BEGIN_KEY + "\n" + "A" * 64, path))

    def test_an_early_end_marker_does_not_hide_the_key_after_it(self):
        decoy = BEGIN_KEY + "\n" + END_KEY + "\n" + KEY_BLOCK.split("\n", 1)[1]
        self.assertIn("credential", privacy_check.scan(decoy, "apps/ios/Stdio/Other.swift"))
        path, listed = "apps/ios/Fixtures/test.pem", generated_key_block()
        with listing(path, listed):
            self.assertIn("credential", privacy_check.scan(listed.replace("\n", "\n" + END_KEY + "\n", 1)
                                                          + KEY_BLOCK.split("\n", 1)[1], path))

    @unittest.skipUnless(
        (REPOSITORY / LISTED_KEY_PATH).is_file(),
        "private iOS fixture excluded from public export",
    )
    def test_the_phone_app_test_key_passes_only_at_its_path(self):
        listed = (REPOSITORY / LISTED_KEY_PATH).read_text()
        self.assertFalse(privacy_check.scan(listed, LISTED_KEY_PATH))
        self.assertIn("credential", privacy_check.scan(listed, "apps/ios/Stdio/Other.swift"))
        self.assertIn("credential", privacy_check.scan(listed + KEY_BLOCK, LISTED_KEY_PATH))

    def test_other_private_key_formats_are_credentials(self):
        multiword = (
            "-----BEGIN ENCRYPTED RSA " + "PRIVATE KEY-----\n"
            + "A" * 64 + "\n"
            + "-----END ENCRYPTED RSA " + "PRIVATE KEY-----\n"
        )
        for value in (
            "-----BEGIN PGP " + "PRIVATE KEY BLOCK-----",
            "PuTTY-User-" + "Key-File-3: ssh-ed25519",
            multiword,
        ):
            with self.subTest(value=value[:32]):
                self.assertIn("credential", privacy_check.scan(value))

    def test_linux_home_paths_tokens_and_sensitive_paths(self):
        # Personal /home paths are rejected; synthetic allowlisted names and non-root imports pass.
        self.assertIn("personal home path", privacy_check.scan("/" + "home/alice/.ssh/config"))
        for allowed in ("/home/dev/rdx", "/home/example/rdx", "/home/ubuntu/work", "@/components/home/AppPreview"):
            with self.subTest(allowed=allowed):
                self.assertFalse(privacy_check.scan(allowed))

        # Provider tokens and Sentry DSN.
        token_cases = (
            ("stripe sk_live", "sk_live" + "_" + "A" * 24),
            ("stripe sk_test", "sk_test" + "_" + "B" * 24),
            ("stripe rk_live", "rk_live" + "_" + "C" * 24),
            ("stripe rk_test", "rk_test" + "_" + "D" * 24),
            ("stripe whsec", "whsec" + "_" + "E" * 24),
            ("supabase secret", "sb_secret" + "_" + "a1b2c3d4e5f6g7h8i9j0"),
            ("supabase pat", "sbp" + "_" + "a1b2c3d4e5f60718293a"),
            ("tailscale auth", "tskey-" + "auth-k1234567890abcdef"),
            ("tailscale api", "tskey-" + "api-k1234567890abcdef"),
            ("tailscale client", "tskey-" + "client-k1234567890abcdef"),
            ("sentry dsn", "https://" + "0123456789abcdef" * 2 + "@o123456" + ".ingest.us.sentry.io/1"),
        )
        for label, value in token_cases:
            with self.subTest(token=label):
                self.assertIn("credential", privacy_check.scan(value))

        # Real Tailscale MagicDNS hostnames (5+ hex chars) are rejected; 4-digit synthetic fixture passes.
        self.assertIn("tailnet hostname", privacy_check.scan("host.tail" + "a1b2c" + ".ts.net"))
        self.assertFalse(privacy_check.scan("box.tail1234.ts.net"))

        # Sensitive credential filenames and extensions.
        for path in (
            "AuthKey_ABC.p8",
            "certs/release.p12",
            "certs/win.pfx",
            "profiles/app.mobileprovision",
            "profiles/mac.provisionprofile",
            "config/signing.env",
            "config/asc.env",
            "config/r2-release.env",
            "config/nas-dev.env",
        ):
            with self.subTest(path=path):
                self.assertIn("credential file path", privacy_check.scan_path(path))

    def test_attribution_identity(self):
        self.assertTrue(privacy_check.scan_message("Co-authored-by: First Last <bot@users.noreply.github.com>"))
        self.assertFalse(privacy_check.scan_message("Co-authored-by: rdx-bot <bot@users.noreply.github.com>"))
        self.assertFalse(privacy_check.scan_message("Co-authored-by: rdx-bot <bot@users.noreply.github.com>\r\n"))
        # Trailing text after '>' must not bypass identity() via prefix matching.
        self.assertIn("invalid commit identity",
                      privacy_check.identity("rdx-bot <bot@users.noreply.github.com> Real Name"))
        self.assertIn("invalid commit identity",
                      privacy_check.scan_message("Co-authored-by: rdx-bot <bot@users.noreply.github.com> Real Name"))

    def test_escaped_windows_home_paths_and_scoped_fixtures(self):
        escaped = "C:" + "\\\\Users\\\\fictional\\\\app.exe"
        self.assertIn("personal home path", privacy_check.scan(escaped))
        self.assertIn("personal home path", privacy_check.scan(escaped, "scripts/test_latency_windows.py"))
        fixture = "C:" + "\\\\Users\\\\someone\\\\.cargo\\\\x.rs"
        self.assertFalse(privacy_check.scan(fixture, "scripts/test_latency_windows.py"))
        self.assertIn("personal home path", privacy_check.scan(fixture, "scripts/other.py"))
        self.assertIn("personal home path", privacy_check.scan(fixture))

    def test_supabase_project_refs(self):
        rejected = (
            "https://" + "abcdefghijklmnopqrst" + ".supabase.co",
            "db." + "abcdefghijklmnopqrst" + ".supabase.co",
            "abcdefghijklmnopqrst" + ".storage." + "supabase.co",
            "example." + "abcdefghijklmnopqrst" + ".supabase.co",
            "myproj" + ".supabase.co",
            "myproj" + ".supabase.co.",
            "MYVAR_" + "abcdefghijklmnopqrst" + ".supabase.co",
            "foo_db." + "abcdefghijklmnopqrst" + ".supabase.co",
            "_https://" + "abcdefghijklmnopqrst" + ".supabase.co_",
        )
        for value in rejected:
            with self.subTest(rejected=value[:12]):
                self.assertIn("supabase project reference", privacy_check.scan(value))

        abc_host = "abc" + ".supabase.co"
        self.assertFalse(privacy_check.scan(abc_host, "apps/ios/Configs/App.xcconfig"))
        self.assertIn("supabase project reference", privacy_check.scan(abc_host, "other.xcconfig"))
        self.assertIn("supabase project reference", privacy_check.scan(abc_host))

        for allowed in (
            "https://example.supabase.co",
            "db.example.supabase.co",
            "https://<project-ref>.supabase.co",
            "https://supabase.com/docs",
            "foo..supabase.co",
            ".supabase.co",
        ):
            with self.subTest(allowed=allowed):
                self.assertFalse(privacy_check.scan(allowed))

    def test_stripe_sentry_and_fastmail_credentials(self):
        rejected = (
            ("stripe pk_live", "pk_live" + "_" + "A" * 24),
            ("stripe pk_test", "pk_test" + "_" + "B" * 24),
            ("stripe bpc", "bpc" + "_" + "1AbCdEfGhIjKlMn"),
            ("stripe price", "price" + "_" + "1AbCdEfGhIjKlMn"),
            ("stripe prod", "prod" + "_" + "AbCdEfGhIjKlMn"),
            ("stripe bpc underscore suffix", "bpc" + "_" + "1AbCdEfGhIjKlMn_test"),
            ("stripe price underscore suffix", "price" + "_" + "1AbCdEfGhIjKlMn_test"),
            ("stripe prod underscore suffix", "prod" + "_" + "1AbCdEfGhIjKlMn_test"),
            ("sentry org slug", "https://" + "0123456789ABCDEF" * 2 + "@acme" + ".ingest.sentry.io/42"),
            ("sentry org region", "https://" + "0123456789abcdef" * 2 + "@acme" + ".ingest.de.sentry.io/42"),
            ("sentry org port", "https://" + "0123456789abcdef" * 2 + "@acme" + ".ingest.us.sentry.io:443/42"),
            ("sentry org trailing dot", "https://" + "0123456789abcdef" * 2 + "@acme" + ".ingest.us.sentry.io./42"),
            ("sentry legacy", "https://" + "0123456789abcdef" * 2 + "@sentry" + ".io/42"),
            ("sentry legacy secret", "https://" + "0123456789abcdef" * 2 + ":" + "fedcba9876543210" * 2 + "@sentry" + ".io/42"),
            ("sentry bare ingest", "o123456" + ".ingest.sentry.io"),
            ("sentry bare region ingest", "o123456" + ".ingest.us.sentry.io"),
            ("sentry bare ingest italic", "_o123456" + ".ingest.us.sentry.io_"),
            ("sentry bare ingest var prefix", "MYVAR_o123456" + ".ingest.us.sentry.io"),
            ("sentry bare ingest underscore suffix", "o123456" + ".ingest.us.sentry.io_prod"),
            ("fastmail jmap", "fmu1" + "-a1b2c3d4-0123456789abcdef"),
        )
        for label, value in rejected:
            with self.subTest(rejected=label):
                self.assertIn("credential", privacy_check.scan(value))

        allowed = (
            "price_cents",
            "prod_env",
            "price_fixture",
            "prod_authentication",
            "prod_infrastructure",
            "price_initialization",
            "sk_live" + "_" + "51HxYzAbCdEf0123456789",
            "https://sentry.io/privacy/",
            "https://publickey@o0.ingest.example/42",
            "fo123456" + ".ingest.us.sentry.io",
            "o123456" + ".ingest.us.sentry.io.example.com",
            "FASTMAIL_API_TOKEN=",
        )
        for value in allowed:
            with self.subTest(allowed=value):
                self.assertFalse(privacy_check.scan(value))

    def test_custom_magicdns_tailnet_hostnames(self):
        rejected = (
            "mac.orca-walrus" + ".ts.net",
            "orca-walrus" + ".ts.net",
            "example.orca-walrus" + ".ts.net",
            "tail1234.orca-walrus" + ".ts.net",
            "MYVAR_custom" + ".ts.net",
            "taila1b2c" + ".ts.net",
            "box.real" + ".ts.net.",
            "mac.orca-walrus" + ".ts.net:49379",
            "_mac.orca-walrus" + ".ts.net_",
            "_https://mac.orca-walrus" + ".ts.net_",
            "___mac.orca-walrus" + ".ts.net___",
            "orca-walrus" + ".ts.net_backup",
            "HOST_orca-walrus" + ".ts.net_URL",
        )
        for value in rejected:
            with self.subTest(rejected=value[:12]):
                self.assertIn("tailnet hostname", privacy_check.scan(value))

        other_host = "studio.other" + ".ts.net"
        self.assertFalse(privacy_check.scan(other_host, "crates/rdx-session/src/target.rs"))
        self.assertIn("tailnet hostname", privacy_check.scan(other_host, "crates/rdx-session/src/other.rs"))
        self.assertIn("tailnet hostname", privacy_check.scan(other_host))

        foo_host = "foo" + ".ts.net"
        self.assertFalse(privacy_check.scan(foo_host, "apps/ios/StdioTests/SSHConnectionFailureTests.swift"))
        self.assertFalse(privacy_check.scan(foo_host.upper(), "apps/ios/StdioTests/SSHConnectionFailureTests.swift"))
        self.assertIn("tailnet hostname", privacy_check.scan(foo_host, "apps/ios/Other.swift"))
        self.assertIn("tailnet hostname", privacy_check.scan(foo_host))

        for allowed in (
            "example.ts.net",
            "studio.example.ts.net",
            "_studio.example.ts.net_",
            "studio.example-tailnet.ts.net",
            "box.tail1234.ts.net",
            "studio..ts.net",
            ".ts.net",
            "*.ts.net",
            "ts.net.example.com",
            "mac.orca-walrus" + ".ts.net.example.com",
        ):
            with self.subTest(allowed=allowed):
                self.assertFalse(privacy_check.scan(allowed))

    def test_split_private_network_prefixes(self):
        rejected = (
            "192." + "168.42.",
            "192." + "168.42",
            "192." + "168.42.x",
            "172." + "16.4.",
            "172." + "31.255",
            "100." + "64.12.",
            "10." + "42.99.",
            "10." + "42.99.x",
            "10." + "42.99/24",
            "en1 1500 10." + "42/24",
            'SUBNET_PREFIX="10.' + '42.99"',
            'const LAN_PREFIX: &str = "10.' + '42.99";',
            'ip_addr = "10.' + '42.99"',
            'HOST_IP="10.' + '42.99"',
            'LOCAL_IP="10.' + '42.99"',
            'PRIVATE_IP="10.' + '42.99"',
            'JAIL_NET="10.' + '42.99"',
            'SERVER_ADDR="10.' + '42.99"',
            'HOST_IP="${X:-10.' + '42.99}"',
            'const subnetPrefix = "10.' + '42.99";',
            'const reviewSubnet = "10.' + '42.99";',
            'const lanPrefix = "10.' + '42.99";',
            'const gatewayIp = "10.' + '42.99";',
            'const hostIp = "10.' + '42.99";',
            'const jailNet = "10.' + '42.99";',
            'const serverAddr = "10.' + '42.99";',
            'SUBNETS = ["10.' + '42.99"]',
            'NETWORKS = ["10.' + '42.99"]',
            'PREFIXES = ["10.' + '42.99"]',
            'GATEWAYS = ["10.' + '42.99"]',
            'VLANS = ["10.' + '42.99"]',
            'BRIDGES = ["10.' + '42.99"]',
            'VPCS = ["10.' + '42.99"]',
            'CIDRS = ["10.' + '42.99"]',
            'const ip: &str = "10.' + '42.99";',
            'const ip: string = "10.' + '42.99";',
            "let host_ip: &'static str = \"10." + "42.99\";",
            'const ip: std::string::String = "10.' + '42.99";',
            'func(customNetPrefix, "10.' + '42.99")',
            'func(customIpPrefix, "10.' + '42.99")',
            'const RDXSubnet = "10.' + '42.99";',
            'const NATGateway = "10.' + '42.99";',
            'const AWSVpc = "10.' + '42.99";',
            'const podCIDR = "10.' + '42.99";',
            'const guestVLAN = "10.' + '42.99";',
            'const homeLAN = "10.' + '42.99";',
            'const mainVPC = "10.' + '42.99";',
            'hostIp := "10.' + '42.99"',
            'ip := "10.' + '42.99"',
            'HOST_IP="${1:-10.' + '42.99}"',
            'echo "${HOST_IP:-10.' + '42.99}"',
            'host_ip = f"10.' + '42.99"',
            'HOST_IPS = ["192.0.2", "10.' + '42.99"]',
            'hostIPV4 = "10.' + '42.99"',
            'IPV4Host = "10.' + '42.99"',
            'hostIP4 = "10.' + '42.99"',
            'IP4Host = "10.' + '42.99"',
            'localIP1 = "10.' + '42.99"',
            'IP1 = "10.' + '42.99"',
            'NET1 = "10.' + '42.99"',
            "10." + "42.99/0",
            "10." + "42.99/32",
            'run: HOST_IP="10.' + '42.99" ./deploy.sh',
            'command: JAIL_NET="10.' + '42.99"',
            'deploy: HOST_IP=10.' + '42.99',
            'args: --host-ip=10.' + '42.99',
            'rdx --url https://example.com --host-ip="10.' + '42.99"',
            'run: HOST_IP="${1:-10.' + '42.99}"',
            '# TODO: host_ip = "10.' + '42.99"',
            '// note: ip = "10.' + '42.99"',
            '- Default: host_ip="10.' + '42.99"',
            '2026-01-01 12:34:56 host_ip="10.' + '42.99"',
            'cmd 127.0.0.1:8080 host_ip="10.' + '42.99"',
            'C:\\app\\run.exe HOST_IP="10.' + '42.99"',
            "echo 'hello: world' host_ip=\"10." + '42.99"',
            'if enabled: host_ip = "10.' + '42.99"',
            'else: ip = "10.' + '42.99"',
            'case 1: addr = "10.' + '42.99"',
            'ok ? foo : host_ip = "10.' + '42.99"',
            'scripts/foo.sh:42: HOST_IP="10.' + '42.99"',
            'logger.info("prod: host_ip = 10.' + '42.99")',
            '"host_ip": "10.' + '42.99"',
            "'host_ip': '10." + "42.99'",
            'const ip: &mut str = "10.' + '42.99";',
            "const ip: Option<&'static str> = \"10." + '42.99";',
            'const ip: string | null = "10.' + '42.99";',
            'const ip: readonly string = "10.' + '42.99";',
            'let local_addr: String = "10.' + '42.99";',
            'let host_ip: String? = "10.' + '42.99";',
            'let host_ip: std::net::IpAddr = "10.' + '42.99";',
            'ip: list[str] = ["10.' + '42.99"]',
            'const ip: Vec<String>="10.' + '42.99";',
            'host_ip: str = "10.' + '42.99"',
        )
        for value in rejected:
            with self.subTest(rejected=value[:20]):
                self.assertIn("private network address", privacy_check.scan(value))

        allowed = (
            "192.0.2.",
            "198.51.100.",
            "203.0.113.",
            "10/8",
            "172.16/12",
            "192.168/16",
            "100.64/10",
            "172.15.4.",
            "172.32.4.",
            "100.63.1.",
            "100.128.1.",
            "192.168.256.",
            "10.0.22621.0",
            "macOS 10.15.7",
            'version = "10.0.0"',
            'plan = "10.0.0"',
            'PLAN = "10.0.0"',
            'myPLAN = "10.0.0"',
            'golang = "10.0.0"',
            'GoLang = "10.0.0"',
            'island = "10.0.0"',
            'blank = "10.0.0"',
            'land = "10.0.0"',
            'clang = "10.0.0"',
            'LANGUAGES = "10.0.0"',
            'zip = "10.0.0"',
            'ip: foo, version = "10.0.0"',
            'const version: my_ip::Version = "10.0.0"',
            'const version: my_ns::Ip = "10.0.0"',
            'my_ip::version = "10.0.0"',
            'ip: a ::= "10.0.0"',
            'if has_ip: version >= "10.0.0"',
            'if has_ip: version>="10.0.0"',
            'if has_ip: version <= "10.0.0"',
            'if has_ip: version != "10.0.0"',
            'if has_ip: version += "10.0.0"',
            'if has_ip: version -= "10.0.0"',
            'if host_ip: version != "10.0.0"',
            'if host_ip: version = "10.0.0"',
            'see ip://example.com version = "10.0.0"',
            'http://ip:8080/?v=10.0.0',
            'https://my-net:443/download?version=10.15.7',
            'route: /releases?version=10.0.0',
            'addr: 192.0.2.1 (version = "10.0.0")',
            '// ip: macOS version = "10.0.0"',
            'ip: 192.0.2.1 version = "10.0.0"',
            "ip: '192.0.2.1' version = \"10.0.0\"",
            "echo 'ip: world' version = \"10.0.0\"",
            '"ip": 192.0.2.1 version = "10.0.0"',
            '--ip:192.0.2.1 --version=10.0.0',
            'ip: 192.0.2.1 && version = "10.0.0"',
            'x = cond ? host_ip : version = "10.0.0"',
            'https://example.com/releases/10.0.0/1/app.tar.gz',
            'ratio 10.0.0/99',
            'ratio 10.6/12.0/15.2',
            'https://example.com/releases/10.5/12/app.tar.gz',
            "1.2.840.113635.100.6.1.13",
        )
        for value in allowed:
            with self.subTest(allowed=value):
                self.assertFalse(privacy_check.scan(value))

    def test_host_and_split_private_detectors_resist_redos(self):
        cases = (
            ("supabase dots", lambda: privacy_check.has_supabase_ref(
                "a." * 25000 + " example.supabase.co", ("a." * 25000 + " example.supabase.co").lower(), None)),
            ("supabase trailing label", lambda: privacy_check.has_supabase_ref(
                "a." * 25000 + "supabase.co.x", ("a." * 25000 + "supabase.co.x").lower(), None)),
            ("tailnet hyphens", lambda: privacy_check.has_tailnet_host(
                "a-" * 25000 + " example.ts.net", ("a-" * 25000 + " example.ts.net").lower(), None)),
            ("tailnet dots", lambda: privacy_check.has_tailnet_host(
                "a." * 25000 + " example.ts.net", ("a." * 25000 + " example.ts.net").lower(), None)),
            ("tailnet trailing label", lambda: privacy_check.has_tailnet_host(
                "a-" * 25000 + ".ts.net.x", ("a-" * 25000 + ".ts.net.x").lower(), None)),
            ("split10 hyphens", lambda: privacy_check.has_split_private("ip-" * 8000 + " 10." + "42.99")),
            ("split10 dots", lambda: privacy_check.has_split_private("ip." * 8000 + " 10." + "42.99")),
            ("split10 multi match", lambda: privacy_check.has_split_private("ip-" * 1000 + " " + ("10." + "1.1 ") * 50)),
            ("split10 colon-eq spaces", lambda: privacy_check.has_split_private(
                ("a:" + " " * 40 + "=" + " " * 70 + "x 10." + "1.1 ") * 100)),
            ("split10 colon spaces", lambda: privacy_check.has_split_private(
                ("a:" + " " * 110 + "! 10." + "1.1 ") * 400)),
            ("split10 repeated assign", lambda: privacy_check.has_split_private(("a=10." + "1.1 ") * 2000)),
            ("split10 type-annotation flood", lambda: privacy_check.has_split_private(
                ("a:" + " T" * 23 + ' = "10.' + '1.1" ') * 1200)),
            ("split10 lifetime flood", lambda: privacy_check.has_split_private(
                ("a:" + " &'a" * 11 + ' = "10.' + '1.1" ') * 1200)),
        )
        for label, probe in cases:
            with self.subTest(case=label):
                start = time.perf_counter()
                self.assertFalse(probe())
                elapsed = time.perf_counter() - start
                self.assertLess(elapsed, 0.5, f"{label} took {elapsed:.3f}s")


class BinaryFileTests(unittest.TestCase):
    def test_png_pixels_are_not_read_as_text_and_every_other_chunk_is(self):
        pixels = (b"IDAT", LOOKS_LIKE_MAIL)
        frame = (b"fdAT", struct.pack(">I", 1) + LOOKS_LIKE_MAIL)
        self.assertFalse(privacy_check.scan_file(png(pixels, frame), "icon.png"))
        token = ("ghp" + "_" + "a" * 36).encode()
        for label, kind, data, category in (
                ("tEXt", b"tEXt", b"Author\0" + PERSONAL_EMAIL, "personal email"),
                ("zTXt", b"zTXt", b"Author\0\0" + zlib.compress(PERSONAL_EMAIL), "personal email"),
                ("compressed iTXt", b"iTXt", b"Author\0\1\0\0\0" + zlib.compress(PERSONAL_EMAIL), "personal email"),
                ("iTXt", b"iTXt", b"Author\0\0\0en\0\0" + PERSONAL_EMAIL, "personal email"),
                ("eXIf", b"eXIf", PERSONAL_EMAIL, "personal email"),
                ("private chunk mail", b"prVt", PERSONAL_EMAIL, "personal email"),
                ("private chunk token", b"prVt", token, "credential"),
                ("iCCP profile name", b"iCCP", PERSONAL_EMAIL + b"\0\0" + zlib.compress(b"profile"), "personal email"),
                ("iCCP profile", b"iCCP", b"Display\0\0" + zlib.compress(b"desc " + PERSONAL_EMAIL), "personal email"),
                ("iCCP UTF-16 text", b"iCCP", b"Display\0\0" + zlib.compress(b"mluc" + PERSONAL_EMAIL.decode().encode("utf-16-be")), "personal email"),
                ("iCCP UTF-16 text at an odd offset", b"iCCP",
                 b"Display\0\0" + zlib.compress(b"mluc\0" + PERSONAL_EMAIL.decode().encode("utf-16-be")), "personal email")):
            with self.subTest(chunk=label):
                self.assertIn(category, privacy_check.scan_file(png(pixels, (kind, data)), "icon.png"))

    def test_png_that_cannot_be_read_fails_closed(self):
        good = png((b"IDAT", LOOKS_LIKE_MAIL))
        damaged_crc = bytearray(good)
        damaged_crc[-5] ^= 0xFF
        cases = {
            "truncated": good[:-12],
            "length past the end": good[:8] + struct.pack(">I", 1 << 20) + good[12:],
            "bad checksum": bytes(damaged_crc),
            "bad compression": png((b"zTXt", b"Author\0\0not zlib")),
            "bad profile compression": png((b"iCCP", b"Display\0\0not zlib")),
            "data after the end": good + b"\0",
        }
        for label, content in cases.items():
            with self.subTest(case=label):
                self.assertIn("unreadable binary file", privacy_check.scan_file(content, "icon.png"))

    def test_font_glyphs_are_not_read_and_every_other_table_is(self):
        self.assertFalse(privacy_check.scan_file(font((3, "Mono"), (1, "Mono")), "Mono.ttf"))
        for platform, encoding in ((0, 3), (1, 0), (2, 1), (3, 1)):
            with self.subTest(platform=platform, encoding=encoding):
                found = privacy_check.scan_file(font((3, "Mono"), (platform, encoding, PERSONAL_EMAIL.decode())), "Mono.ttf")
                self.assertIn("personal email", found)
        svg = b"<svg><desc>" + PERSONAL_EMAIL + b"</desc></svg>"
        for label, version, table in (
                ("SVG", b"\x00\x01\x00\x00", (b"SVG ", svg_table(svg))),
                ("compressed SVG", b"\x00\x01\x00\x00", (b"SVG ", svg_table(gzip.compress(svg)))),
                ("CFF", b"OTTO", (b"CFF ", b"\1\0\4\1" + PERSONAL_EMAIL)),
                ("other table", b"\x00\x01\x00\x00", (b"meta", PERSONAL_EMAIL)),
                ("SVG bytes outside its documents", b"\x00\x01\x00\x00",
                 (b"SVG ", svg_table(b"<svg/>", unreferenced=PERSONAL_EMAIL)))):
            with self.subTest(table=label):
                found = privacy_check.scan_file(font((3, "Mono"), tables=(table,), version=version), "Mono.ttf")
                self.assertIn("personal email", found)
        with self.subTest(table="name bytes outside its records"):
            found = privacy_check.scan_file(font((3, "Mono"), name_storage=PERSONAL_EMAIL), "Mono.ttf")
            self.assertIn("personal email", found)

    def test_font_whose_tables_do_not_cover_the_file_fails_closed(self):
        extra = ((b"post", b"\1\2\3"), (b"meta", b"\4\5\6\7"))
        self.assertFalse(privacy_check.scan_file(font((3, "Mono"), tables=extra), "Mono.ttf"))
        cases = {
            "truncated": font((3, "Mono"))[:40],
            "bytes after the tables": font((3, "Mono"), trailing=b"\0" * 8 + PERSONAL_EMAIL),
            "a gap between tables": font((3, "Mono"), tables=extra, padding=b"\0\0"),
            "padding that is not zero": font((3, "Mono"), tables=extra, padding=b"@"),
            "unreadable SVG document": font((3, "Mono"), tables=((b"SVG ", svg_table(b"\x1f\x8b" + svg_table(b"x"))),)),
        }
        for label, content in cases.items():
            with self.subTest(case=label):
                self.assertIn("unreadable binary file", privacy_check.scan_file(content, "Mono.ttf"))

    def test_icon_pixels_are_not_read_as_text_and_embedded_pngs_are(self):
        pixels = png((b"IDAT", LOOKS_LIKE_MAIL))
        tagged = png((b"IDAT", LOOKS_LIKE_MAIL), (b"tEXt", b"Author\0" + PERSONAL_EMAIL))
        argb = b"ARGB" + LOOKS_LIKE_MAIL
        self.assertFalse(privacy_check.scan_file(ico(pixels, pixels), "rdx.ico"))
        self.assertIn("personal email", privacy_check.scan_file(ico(pixels, tagged), "rdx.ico"))
        self.assertFalse(privacy_check.scan_file(icns((b"ic07", pixels), (b"ic04", argb)), "rdx.icns"))
        self.assertIn("personal email", privacy_check.scan_file(icns((b"ic07", tagged)), "rdx.icns"))

    def test_icns_metadata_chunks_are_read_as_text(self):
        for kind in (b"TOC ", b"icnV", b"name", b"info"):
            with self.subTest(chunk=kind):
                found = privacy_check.scan_file(icns((b"ic07", png((b"IDAT", b""))), (kind, PERSONAL_EMAIL)), "rdx.icns")
                self.assertIn("personal email", found)

    def test_icns_text_chunk_is_read_as_utf16_too(self):
        plist = plistlib.dumps({"a": "José jane.doe@" + "gmail.com"}, fmt=plistlib.FMT_BINARY)
        found = privacy_check.scan_file(icns((b"ic07", png((b"IDAT", b""))), (b"info", plist)), "rdx.icns")
        self.assertIn("personal email", found)

    def test_repository_icons_pass(self):
        root = Path(__file__).resolve().parent.parent / "assets" / "icon"
        for name in ("rdx.ico", "rdx.icns"):
            with self.subTest(icon=name):
                self.assertFalse(privacy_check.scan_file((root / name).read_bytes(), "assets/icon/" + name))

    def test_icon_that_cannot_be_read_fails_closed(self):
        good = png((b"IDAT", LOOKS_LIKE_MAIL))
        bad_png = good[:-4]
        cases = {
            "ico truncated": ico(good, good)[:40],
            "ico count too large": ico(good, count=3),
            "ico bytes after the images": ico(good) + PERSONAL_EMAIL,
            "ico bytes between directory and images": ico(good, gap=PERSONAL_EMAIL),
            "ico image out of bounds": ico(good)[:-8],
            "ico broken png": ico(bad_png),
            "icns truncated": icns((b"ic07", good))[:20],
            "icns length mismatch": icns((b"ic07", good), length=100),
            "icns chunk out of bounds": b"icns" + struct.pack(">I", 18) + b"ic07" + struct.pack(">I", 1000) + b"ab",
            "icns chunk shorter than its header": b"icns" + struct.pack(">I", 16) + b"ic07" + struct.pack(">I", 4),
            "icns broken png": icns((b"ic07", bad_png)),
            "icns modern chunk of no image type": icns((b"ic07", LOOKS_LIKE_MAIL)),
            "icns no chunk header": b"icns" + struct.pack(">I", 12) + b"ic07",
        }
        for label, content in cases.items():
            with self.subTest(case=label):
                self.assertIn("unreadable binary file", privacy_check.scan_file(content, "rdx.icon"))

    def test_bitmap_icon_images_are_refused(self):
        pixels = png((b"IDAT", b""))
        for label, image in {"bitmap": dib(), "short header": dib()[:20], "not an image": LOOKS_LIKE_MAIL}.items():
            with self.subTest(image=label):
                self.assertEqual({"unreviewed binary file"}, privacy_check.scan_file(ico(pixels, image), "rdx.ico"))

    def test_icns_image_formats_that_can_carry_metadata_are_refused(self):
        pixels = png((b"IDAT", b""))
        jp2_box = b"\0\0\0\x0cjP  \r\n\x87\n" + struct.pack(">I", 8 + len(PERSONAL_EMAIL)) + b"xml " + PERSONAL_EMAIL
        j2k_comment = b"\xff\x4f\xff\x51" + b"\xff\x64" + PERSONAL_EMAIL
        legacy = (b"is32", b"il32", b"ih32", b"it32", b"s8mk", b"l8mk", b"h8mk", b"t8mk", b"ICN#", b"icl4", b"icl8",
                  b"ics#", b"ics4", b"ics8", b"ich#", b"ich4", b"ich8")
        cases = {"jp2": (b"ic08", jp2_box), "j2k": (b"ic08", j2k_comment),
                 **{kind.decode("latin-1"): (kind, LOOKS_LIKE_MAIL) for kind in legacy}}
        for label, chunk in cases.items():
            with self.subTest(chunk=label):
                found = privacy_check.scan_file(icns((b"ic07", pixels), chunk), "rdx.icns")
                self.assertEqual({"unreviewed binary file"}, found)

    def test_icns_chunk_of_unknown_type_is_refused(self):
        found = privacy_check.scan_file(icns((b"ic07", png((b"IDAT", b""))), (b"zzzz", PERSONAL_EMAIL)), "rdx.icns")
        self.assertEqual({"unreviewed binary file"}, found)

    def test_other_binary_files_are_refused(self):
        self.assertIn("unreviewed binary file", privacy_check.scan_file(b"\0\1\2\3", "blob.bin"))
        self.assertIn("unreviewed binary file", privacy_check.scan_file(b"a" * 9000 + b"\0tail", "late.bin"))


class RepositoryTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="rdx-privacy-")
        self.root = Path(self.temporary.name)
        self.environment = dict(os.environ)
        for name in list(self.environment):
            if name.startswith("GIT_"):
                self.environment.pop(name)
        self.environment.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull})
        self.git("init", "-q")
        self.git("config", "user.name", "rdx-test")
        self.git("config", "user.email", "rdx-test@users.noreply.github.com")
        self.git("config", "commit.gpgsign", "false")
        self.remote_path = self.root / ".git" / "remote.git"
        self.git("init", "--bare", "-q", str(self.remote_path))
        self.git("remote", "add", "origin", str(self.remote_path))

    def tearDown(self):
        self.temporary.cleanup()

    def git(self, *args, extra_environment=None):
        environment = dict(self.environment)
        environment.update(extra_environment or {})
        return subprocess.run(["git", *args], cwd=self.root, env=environment, check=True, capture_output=True)

    def scanner(self, mode, cwd=None, remote=None, updates="", base=None, tip=None, tree=None,
                extra_environment=None):
        command = [sys.executable, str(Path(privacy_check.__file__).resolve()), mode]
        if tree is not None:
            command.append(str(tree))
        if remote is not None:
            command.extend(("--remote", str(remote)))
        if base is not None:
            command.extend(("--base", base))
        if tip is not None:
            command.extend(("--tip", tip))
        environment = dict(self.environment)
        environment.update(extra_environment or {})
        return subprocess.run(command, cwd=cwd or self.root, env=environment,
                              input=updates, capture_output=True, text=True)

    def commit(self, path="sample.txt", content="clean", message="Synthetic fixture", extra_environment=None):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)
        self.git("add", "--", path)
        self.git("commit", "-qm", message, extra_environment=extra_environment)
        return self.git("rev-parse", "HEAD").stdout.decode().strip()

    def update(self, local_ref, local_oid, remote_ref, remote_oid=None):
        return f"{local_ref} {local_oid} {remote_ref} {remote_oid or '0' * len(local_oid)}\n"

    def base(self):
        commit = self.commit()
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        return commit

    def outgoing_update(self, local_oid, remote_oid=None, remote_ref="refs/heads/topic", local_ref="refs/heads/topic"):
        return self.update(local_ref, local_oid, remote_ref, remote_oid)

    def outgoing(self, updates, remote=None):
        return self.scanner("--outgoing", remote=remote or self.remote_path, updates=updates)

    def test_nested_worktree_scan_checks_files_outside_current_directory(self):
        nested = self.root / ".codex"
        nested.mkdir()
        secret = "person@" + "privacy.invalid"
        (self.root / "sample.txt").write_text(secret)
        for tracked in (False, True):
            with self.subTest(tracked=tracked):
                if tracked:
                    self.git("add", "sample.txt")
                result = self.scanner("--worktree", cwd=nested)
                self.assertEqual(result.returncode, 1)
                self.assertNotIn(secret, result.stdout + result.stderr)

    def test_staged_and_historical_leak(self):
        secret = "person@" + "privacy.invalid"
        (self.root / "sample.txt").write_text(secret)
        self.git("add", "sample.txt")
        result = self.scanner("--staged")
        self.assertEqual(result.returncode, 1)
        self.assertNotIn(secret, result.stdout + result.stderr)
        self.git("commit", "-qm", "Synthetic privacy fixture")
        (self.root / "sample.txt").write_text("clean")
        self.git("add", "sample.txt")
        self.git("commit", "-qm", "Replace fixture")
        self.assertEqual(self.scanner("--worktree").returncode, 0)
        self.assertEqual(self.scanner("--history").returncode, 1)

    def test_tracked_images_are_judged_by_the_text_they_carry(self):
        icon = self.root / "icon.png"
        icon.write_bytes(png((b"IDAT", LOOKS_LIKE_MAIL)))
        self.git("add", "icon.png")
        self.assertEqual(self.scanner("--staged").returncode, 0)
        self.assertEqual(self.scanner("--worktree").returncode, 0)
        icon.write_bytes(png((b"IDAT", LOOKS_LIKE_MAIL), (b"tEXt", b"Author\0" + PERSONAL_EMAIL)))
        self.git("add", "icon.png")
        self.assertEqual(self.scanner("--staged").returncode, 1)
        self.assertEqual(self.scanner("--worktree").returncode, 1)

    @unittest.skipUnless(
        (REPOSITORY / LISTED_KEY_PATH).is_file(),
        "private iOS fixture excluded from public export",
    )
    def test_a_test_key_is_judged_at_every_path_that_holds_it(self):
        base = self.base()
        self.git("checkout", "-qb", "topic", base)
        listed = (REPOSITORY / LISTED_KEY_PATH).read_text()
        self.commit(LISTED_KEY_PATH, listed)
        self.assertEqual(self.scanner("--history").returncode, 0)
        tip = self.commit("copy.pem", listed)
        self.assertEqual(self.scanner("--worktree").returncode, 1)
        self.assertEqual(self.scanner("--history").returncode, 1)
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 1)

    def test_worktree_respects_ignores(self):
        (self.root / ".gitignore").write_text("scratch.txt\n")
        (self.root / "scratch.txt").write_text("person@" + "privacy.invalid")
        self.assertEqual(self.scanner("--worktree").returncode, 0)

    def test_tree_refuses_empty_argument(self):
        result = self.scanner("--tree", tree="")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("Traceback", result.stderr)

    def test_tree_scans_ignored_generated_contents_and_redacts_hits(self):
        (self.root / ".gitignore").write_text("target/\n")
        generated = self.root / "target" / "bindings" / "swift"
        nested = generated / "nested"
        nested.mkdir(parents=True)
        secret = "ghp" + "_" + "a" * 36
        (nested / "Rdx.swift").write_text("clean\n" + secret + "\n")
        (generated / "safe.h").write_text("clean\n")
        with tempfile.TemporaryDirectory(prefix="rdx-tree-cwd-") as outside:
            result = self.scanner("--tree", tree=generated, cwd=outside)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, '"nested/Rdx.swift":2\n')
        self.assertNotIn(secret, result.stdout + result.stderr)

    def test_tree_checks_contents_without_path_or_index_policy(self):
        generated = self.root / "target" / "bindings" / "swift"
        generated.mkdir(parents=True)
        fixture = generated / ".env.local"
        fixture.write_text("clean\n")
        self.git("add", "-f", "--", str(fixture.relative_to(self.root)))
        self.assertEqual(self.scanner("--tree", tree=generated).returncode, 0)
        secret = "person@" + "privacy.invalid"
        fixture.write_text(secret)
        result = self.scanner("--tree", tree=generated)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stderr, '".env.local":1\n')
        self.assertNotIn(secret, result.stdout + result.stderr)

    def test_tree_refuses_invalid_roots_and_linked_or_special_entries(self):
        clean = self.root / "safe.txt"
        clean.write_text("clean")
        linked = self.root / "linked"
        linked.symlink_to(self.root, target_is_directory=True)
        for path in (self.root / "missing", clean, linked):
            with self.subTest(root=path.name):
                self.assertEqual(self.scanner("--tree", tree=path).returncode, 2)

        kinds = ("file", "directory", "broken")
        if hasattr(os, "mkfifo"):
            kinds += ("fifo",)
        for kind in kinds:
            with self.subTest(entry=kind):
                tree = self.root / kind
                tree.mkdir()
                entry = tree / "entry"
                if kind == "fifo":
                    os.mkfifo(entry)
                else:
                    target = self.root if kind == "directory" else clean
                    if kind == "broken":
                        target = self.root / "missing"
                    entry.symlink_to(target, target_is_directory=kind == "directory")
                result = self.scanner("--tree", tree=tree)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stdout, "")
                self.assertNotIn(str(self.root), result.stderr)

    @unittest.skipUnless(os.name == "posix" and os.geteuid() != 0,
                         "Filesystem permission refusal requires an unprivileged account")
    def test_tree_refuses_unreadable_files_and_directories(self):
        for kind in ("file", "directory"):
            with self.subTest(entry=kind):
                tree = self.root / kind
                tree.mkdir()
                entry = tree / "entry"
                if kind == "directory":
                    entry.mkdir()
                    (entry / "Rdx.swift").write_text("clean")
                    restored_mode = 0o700
                else:
                    entry.write_text("clean")
                    restored_mode = 0o600
                entry.chmod(0)
                try:
                    result = self.scanner("--tree", tree=tree)
                    self.assertEqual(result.returncode, 2)
                    self.assertEqual(result.stdout, "")
                    self.assertNotIn(str(self.root), result.stderr)
                finally:
                    entry.chmod(restored_mode)

    def test_rejects_commit_identity(self):
        self.git("config", "user.email", "person@" + "privacy.invalid")
        self.assertEqual(self.scanner("--staged").returncode, 1)

    def test_new_ref_and_real_push_skip_published_history(self):
        remote = self.remote_path
        secret = "person@" + "privacy.invalid"
        self.commit("old.txt", secret)
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        self.git("checkout", "-qb", "clean")
        head = self.commit("new.txt", "clean")
        updates = self.update("refs/heads/clean", head, "refs/heads/clean")
        self.assertEqual(self.scanner("--history").returncode, 1)
        self.assertEqual(self.scanner("--outgoing", remote=remote, updates=updates).returncode, 0)

        hooks = self.root / ".githooks"
        hooks.mkdir()
        scripts = self.root / "scripts"
        scripts.mkdir()
        shutil.copy2(privacy_check.__file__, scripts / "privacy_check.py")
        shutil.copy2(Path(privacy_check.__file__).resolve().parent.parent / ".githooks/pre-push", hooks / "pre-push")
        self.git("config", "core.hooksPath", str(hooks))
        self.git("push", "-q", "origin", "HEAD:refs/heads/clean")
        self.commit("new.txt", secret)
        rejected = subprocess.run(["git", "push", "-q", "origin", "HEAD:refs/heads/clean"],
                                  cwd=self.root, env=self.environment, capture_output=True, text=True)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("personal email", rejected.stderr)
        self.assertNotIn(secret, rejected.stdout + rejected.stderr)
        remote_head = self.git("ls-remote", "origin", "refs/heads/clean").stdout.decode().split()[0]
        self.assertEqual(remote_head, head)

    def test_first_push_scans_root_commit(self):
        remote = self.remote_path
        secret = "person@" + "privacy.invalid"
        head = self.commit("root.txt", secret)
        local_ref = self.git("symbolic-ref", "HEAD").stdout.decode().strip()
        result = self.scanner("--outgoing", remote=remote,
                              updates=self.update(local_ref, head, "refs/heads/main"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("personal email", result.stderr)

    def test_existing_ref_scans_every_incoming_commit_and_deleted_path(self):
        remote = self.remote_path
        base = self.commit("sample.txt", "clean")
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        secret = "person@" + "privacy.invalid"
        self.commit("sample.txt", secret)
        head = self.commit("sample.txt", "clean again")
        local_ref = self.git("symbolic-ref", "HEAD").stdout.decode().strip()
        updates = self.update(local_ref, head, "refs/heads/main", base)
        result = self.scanner("--outgoing", remote=remote, updates=updates)
        self.assertEqual(result.returncode, 1)
        self.assertIn("personal email", result.stderr)
        self.assertNotIn(secret, result.stdout + result.stderr)

        self.git("reset", "--hard", base)
        self.commit(".env.local", "clean")
        self.git("rm", "-q", ".env.local")
        self.git("commit", "-qm", "Remove local fixture")
        head = self.git("rev-parse", "HEAD").stdout.decode().strip()
        result = self.scanner("--outgoing", remote=remote,
                              updates=self.update(local_ref, head, "refs/heads/main", base))
        self.assertEqual(result.returncode, 1)
        self.assertIn("local artifact path", result.stderr)

    def test_multiple_refs_and_commit_metadata(self):
        remote = self.remote_path
        base = self.commit("base.txt", "clean")
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        self.git("checkout", "-qb", "clean")
        clean = self.commit("clean.txt", "clean")
        self.git("checkout", "-qb", "bad", base)
        self.git("config", "user.name", "First Last")
        bad = self.commit("bad.txt", "clean", "Fixture\n\nCo-authored-by: First Last <bot@users.noreply.github.com>")
        self.git("config", "user.name", "rdx-test")
        self.git("checkout", "-qb", "committer", base)
        self.environment["GIT_COMMITTER_NAME"] = "rdx-test"
        self.environment["GIT_COMMITTER_EMAIL"] = "person@" + "privacy.invalid"
        committer = self.commit("committer.txt", "clean")
        updates = (self.update("refs/heads/clean", clean, "refs/heads/clean")
                   + self.update("refs/heads/bad", bad, "refs/heads/bad")
                   + self.update("refs/heads/committer", committer, "refs/heads/committer"))
        result = self.scanner("--outgoing", remote=remote, updates=updates)
        self.assertEqual(result.returncode, 1)
        self.assertIn("non-pseudonymous commit name", result.stderr)
        self.assertIn("non-noreply commit email", result.stderr)

    def test_outgoing_valid_tags_and_ref_names_are_checked_without_rejecting_flows(self):
        base = self.base()
        self.git("tag", "v0.1.0-lightweight", base)
        lightweight = self.git("rev-parse", "refs/tags/v0.1.0-lightweight").stdout.decode().strip()
        self.assertEqual(self.outgoing(self.update(
            "refs/tags/v0.1.0-lightweight", lightweight, "refs/tags/v0.1.0-lightweight",
        )).returncode, 0)

        self.git("tag", "-a", "v0.1.0-annotated", "-m", "synthetic release")
        annotated = self.git("rev-parse", "refs/tags/v0.1.0-annotated").stdout.decode().strip()
        self.assertEqual(self.outgoing(self.update(
            "refs/tags/v0.1.0-annotated", annotated, "refs/tags/v0.1.0-annotated",
        )).returncode, 0)

        for value in ("person@" + "privacy.invalid", "ghp_" + "Q" * 24, "/Users/" + "fictional/home"):
            with self.subTest(value=value):
                result = self.outgoing(self.update(
                    "HEAD", base, "refs/heads/review-" + value,
                ))
                self.assertEqual(result.returncode, 1)
                self.assertNotIn(value, result.stdout + result.stderr)

    def test_outgoing_scans_annotated_tag_metadata_and_rejects_noncommits(self):
        base = self.base()
        self.git("tag", "-a", "v0.2.0-token", "-m", "ghp_" + "Q" * 24)
        tag = self.git("rev-parse", "refs/tags/v0.2.0-token").stdout.decode().strip()
        result = self.outgoing(self.update("refs/tags/v0.2.0-token", tag, "refs/tags/v0.2.0-token"))
        self.assertEqual(result.returncode, 1)
        self.assertNotIn("ghp_", result.stdout + result.stderr)

        self.git("tag", "-a", "v0.2.0-identity", "-m", "synthetic", extra_environment={
            "GIT_COMMITTER_NAME": "Fictional Person",
            "GIT_COMMITTER_EMAIL": "person@" + "privacy.invalid",
        })
        tag = self.git("rev-parse", "refs/tags/v0.2.0-identity").stdout.decode().strip()
        result = self.outgoing(self.update("refs/tags/v0.2.0-identity", tag, "refs/tags/v0.2.0-identity"))
        self.assertEqual(result.returncode, 1)
        self.assertNotIn("privacy.invalid", result.stdout + result.stderr)

        blob = subprocess.run(
            ["git", "hash-object", "-w", "--stdin"], cwd=self.root, env=self.environment,
            input=b"synthetic blob", check=True, capture_output=True,
        ).stdout.decode().strip()
        self.git("update-ref", "refs/blob-object", blob)
        result = self.outgoing(self.update("refs/blob-object", blob, "refs/heads/blob-object"))
        self.assertEqual(result.returncode, 2)
        self.assertNotIn(blob, result.stdout + result.stderr)

    def test_nested_tag_name_is_scanned_even_when_the_destination_is_clean(self):
        self.base()
        original = "review-candidate@" + "privacy.invalid"
        self.git("tag", "-a", original, "-m", "candidate")
        self.git("tag", "-a", "v0.2.0", "-m", "release", original)
        ref = "refs/tags/v0.2.0"
        tag = self.git("rev-parse", ref).stdout.decode().strip()
        result = self.outgoing(self.update(ref, tag, ref))
        self.assertEqual(result.returncode, 1)
        self.assertNotIn(original, result.stdout + result.stderr)

    def test_outgoing_fails_closed_on_malformed_or_missing_refs(self):
        remote = self.remote_path
        head = self.commit("sample.txt", "clean")
        cases = ("", "refs/heads/main invalid refs/heads/main " + "0" * len(head) + "\n",
                 "refs/heads/main " + head + " refs/heads/main\n",
                 self.update("refs/heads/main", "f" * len(head), "refs/heads/main"))
        for updates in cases:
            with self.subTest(updates=updates):
                self.assertEqual(self.scanner("--outgoing", remote=remote, updates=updates).returncode, 2)
        self.assertEqual(self.scanner("--outgoing", updates=self.update("refs/heads/main", head, "refs/heads/main")).returncode, 2)

    def test_incoming_range_excludes_published_base_and_scans_hidden_leak(self):
        secret = "person@" + "privacy.invalid"
        self.commit("old.txt", secret)
        base = self.git("rev-parse", "HEAD").stdout.decode().strip()
        self.git("branch", "main")
        self.git("checkout", "-qb", "candidate")
        clean = self.commit("new.txt", "clean")
        fork = self.git("merge-base", clean, "main").stdout.decode().strip()
        self.assertEqual(fork, base)
        self.assertEqual(self.scanner("--history").returncode, 1)
        self.assertEqual(self.scanner("--incoming", base=fork, tip=clean).returncode, 0)

        self.commit("new.txt", secret)
        tip = self.commit("new.txt", "clean again")
        result = self.scanner("--incoming", base=base, tip=tip)
        self.assertEqual(result.returncode, 1)
        self.assertIn("personal email", result.stderr)
        self.assertNotIn(secret, result.stdout + result.stderr)

    def test_incoming_range_fails_closed_on_missing_or_invalid_commits(self):
        head = self.commit("sample.txt", "clean")
        for base, tip in (("0" * len(head), head), (head, "f" * len(head)), ("bad", head)):
            with self.subTest(base=base, tip=tip):
                self.assertEqual(self.scanner("--incoming", base=base, tip=tip).returncode, 2)
        self.assertEqual(self.scanner("--incoming", base=head).returncode, 2)
        self.assertEqual(self.scanner("--history", base=head).returncode, 2)

        self.git("checkout", "-qb", "other", head)
        other = self.commit("other.txt", "clean")
        self.git("checkout", "-qb", "candidate", head)
        candidate = self.commit("candidate.txt", "clean")
        self.assertEqual(self.scanner("--incoming", base=other, tip=candidate).returncode, 2)

    def test_staged_accepts_configured_pseudonymous_identity(self):
        (self.root / "sample.txt").write_text("clean")
        self.git("add", "sample.txt")
        self.assertEqual(self.scanner("--staged").returncode, 0)

    def test_git_mode_120000_symlinks_are_rejected_in_staged_incoming_and_history(self):
        base = self.base()
        blob = subprocess.run(
            ["git", "hash-object", "-w", "--stdin"],
            cwd=self.root, env=self.environment, input=b"sample.txt", check=True, capture_output=True,
        ).stdout.decode().strip()
        self.git("update-index", "--add", "--cacheinfo", f"120000,{blob},link.txt")
        staged = self.scanner("--staged")
        self.assertEqual(staged.returncode, 1)
        self.assertIn("unreviewed symbolic link", staged.stderr)

        self.git("commit", "-qm", "Add symlink entry")
        tip = self.git("rev-parse", "HEAD").stdout.decode().strip()
        incoming = self.scanner("--incoming", base=base, tip=tip)
        self.assertEqual(incoming.returncode, 1)
        self.assertIn("unreviewed symbolic link", incoming.stderr)

        history = self.scanner("--history")
        self.assertEqual(history.returncode, 1)
        self.assertIn("unreviewed symbolic link", history.stderr)

    def test_new_branch_ignores_unrelated_bad_local_branch(self):
        base = self.base()
        self.git("checkout", "-qb", "unrelated")
        self.git("config", "user.email", "person@" + "privacy.invalid")
        self.commit("unrelated.txt", "clean")
        self.git("config", "user.email", "rdx-test@users.noreply.github.com")
        self.git("checkout", "-qb", "topic", base)
        tip = self.commit("topic.txt", "clean")
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 0)
        self.assertEqual(self.scanner("--history").returncode, 1)

    def test_existing_branch_and_multiple_refs(self):
        base = self.base()
        self.git("checkout", "-qb", "topic")
        clean = self.commit("topic.txt", "clean")
        self.assertEqual(self.outgoing(self.outgoing_update(clean, base, "refs/heads/main")).returncode, 0)
        self.git("checkout", "-qb", "other", base)
        bad = self.commit("other.txt", "person@" + "privacy.invalid")
        updates = self.outgoing_update(clean, base, "refs/heads/main") + self.outgoing_update(bad, local_ref="refs/heads/other")
        self.assertEqual(self.outgoing(updates).returncode, 1)

    def test_rejects_each_outgoing_surface(self):
        base = self.base()
        cases = (
            ("author", "safe.txt", "clean", "Synthetic change", {"GIT_AUTHOR_NAME": "First Last"}),
            ("committer", "safe.txt", "clean", "Synthetic change", {"GIT_COMMITTER_EMAIL": "person@" + "privacy.invalid"}),
            ("trailer", "safe.txt", "clean", "Synthetic change\n\nCo-authored-by: First Last <bot@users.noreply.github.com>", None),
            ("content", "safe.txt", "person@" + "privacy.invalid", "Synthetic change", None),
            ("path", ".env.local", "clean", "Synthetic change", None),
        )
        for label, path, content, message, environment in cases:
            with self.subTest(surface=label):
                self.git("checkout", "-qB", "topic", base)
                tip = self.commit(path, content, message, environment)
                result = self.outgoing(self.outgoing_update(tip))
                self.assertEqual(result.returncode, 1)
                self.assertNotIn("privacy.invalid", result.stdout + result.stderr)

    def test_github_web_flow_committer_is_accepted_only_as_committer(self):
        base = self.base()
        github = {"GIT_COMMITTER_NAME": "GitHub", "GIT_COMMITTER_EMAIL": WEB_FLOW_EMAIL}
        cases = (
            ("committer", 0, github, "Synthetic change"),
            ("author", 1, {"GIT_AUTHOR_NAME": "GitHub", "GIT_AUTHOR_EMAIL": WEB_FLOW_EMAIL}, "Synthetic change"),
            ("other name", 1, {"GIT_COMMITTER_NAME": "Other", "GIT_COMMITTER_EMAIL": WEB_FLOW_EMAIL}, "Synthetic change"),
            ("trailer", 1, github, "Synthetic change\n\nCo-authored-by: GitHub <" + WEB_FLOW_EMAIL + ">"),
        )
        for label, expected, environment, message in cases:
            with self.subTest(surface=label):
                self.git("checkout", "-qB", "topic", base)
                tip = self.commit("safe.txt", "clean", message, environment)
                self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, expected)
                self.assertEqual(self.scanner("--history").returncode, expected)

    def test_outgoing_history_includes_removed_content(self):
        self.base()
        self.git("checkout", "-qb", "topic")
        self.commit("topic.txt", "person@" + "privacy.invalid")
        tip = self.commit("topic.txt", "clean")
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 1)

    def test_merge_resolution_content_is_scanned(self):
        base = self.base()
        self.git("checkout", "-qb", "side", base)
        self.commit("sample.txt", "side")
        self.git("checkout", "-qb", "topic", base)
        self.commit("sample.txt", "topic")
        merge = subprocess.run(["git", "merge", "--no-ff", "--no-commit", "side"], cwd=self.root, env=self.environment, capture_output=True)
        self.assertNotEqual(merge.returncode, 0)
        (self.root / "sample.txt").write_text("person@" + "privacy.invalid")
        self.git("add", "sample.txt")
        self.git("commit", "-qm", "Resolve synthetic conflict")
        tip = self.git("rev-parse", "HEAD").stdout.decode().strip()
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 1)

    def test_stale_tracking_ref_does_not_hide_outgoing_commit(self):
        self.base()
        self.git("checkout", "-qb", "topic")
        bad = self.commit("topic.txt", "person@" + "privacy.invalid")
        self.git("update-ref", "refs/remotes/origin/topic", bad)
        self.assertEqual(self.outgoing(self.outgoing_update(bad)).returncode, 1)

    def test_remote_ref_not_fetched_locally_does_not_block_clean_push(self):
        base = self.base()
        other = self.root / ".git" / "other"
        self.git("clone", "-q", str(self.remote_path), str(other))
        self.git("-C", str(other), "config", "user.name", "rdx-test")
        self.git("-C", str(other), "config", "user.email", "rdx-test@users.noreply.github.com")
        self.git("-C", str(other), "checkout", "-qb", "side", "origin/main")
        (other / "side.txt").write_text("clean")
        self.git("-C", str(other), "add", "side.txt")
        self.git("-C", str(other), "commit", "-qm", "Other clean branch")
        unseen = self.git("-C", str(other), "rev-parse", "HEAD").stdout.decode().strip()
        self.git("-C", str(other), "push", "-q", "origin", "HEAD:refs/heads/side")
        self.assertNotEqual(subprocess.run(["git", "cat-file", "-e", unseen], cwd=self.root, env=self.environment, capture_output=True).returncode, 0)
        self.git("checkout", "-qb", "topic", base)
        tip = self.commit("topic.txt", "clean")
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 0)

    def test_deletion_has_no_outgoing_commits(self):
        base = self.base()
        zero = "0" * len(base)
        self.assertEqual(self.outgoing(self.outgoing_update(zero, base, "refs/heads/main", "(delete)")).returncode, 0)

    def test_malformed_push_data_and_remote_failure_fail_closed(self):
        tip = self.commit()
        for updates in ("", "broken\n", self.outgoing_update("x" * len(tip)), self.outgoing_update(tip).replace("refs/heads/topic", "bad", 1)):
            with self.subTest(updates=updates):
                self.assertEqual(self.outgoing(updates).returncode, 2)
        missing = self.root / ".git" / "missing-remote.git"
        self.assertEqual(self.outgoing(self.outgoing_update(tip), remote=missing).returncode, 2)

    def test_ci_scan_ignores_unrelated_refs_and_still_rejects_identity_in_range(self):
        base = self.base()
        self.git("checkout", "-qb", "unrelated", base)
        self.git("config", "user.name", "First Last")
        self.git("config", "user.email", "person@" + "privacy.invalid")
        bad = self.commit("unrelated.txt", "clean")
        self.git("config", "user.name", "rdx-test")
        self.git("config", "user.email", "rdx-test@users.noreply.github.com")
        self.git("checkout", "-qb", "topic", base)
        tip = self.commit("topic.txt", "clean")
        self.assertEqual(self.scanner("--history").returncode, 1)
        pr_env = {
            "EVENT_NAME": "pull_request",
            "PR_BASE": base,
            "PR_HEAD": tip,
            "PUSH_BEFORE": "0" * len(base),
            "PUSH_SHA": "f" * len(base),
            "BASE": base,
        }
        self.assertEqual(self.scanner("--ci", extra_environment=pr_env).returncode, 0)
        result = self.scanner("--ci", extra_environment=dict(pr_env, PR_HEAD=bad))
        self.assertEqual(result.returncode, 1)
        self.assertIn("non-noreply commit email", result.stderr)
        self.assertIn("non-pseudonymous commit name", result.stderr)
        self.assertNotIn("privacy.invalid", result.stdout + result.stderr)
        push_env = {
            "EVENT_NAME": "push",
            "PR_BASE": "",
            "PR_HEAD": "",
            "PUSH_BEFORE": base,
            "PUSH_SHA": tip,
            "BASE": bad,
        }
        self.assertEqual(self.scanner("--ci", extra_environment=push_env).returncode, 0)
        self.assertEqual(self.scanner("--ci", extra_environment=dict(push_env, PUSH_SHA=bad)).returncode, 1)

    def test_ci_scan_fails_closed_on_missing_range_or_unknown_event(self):
        base = self.base()
        cases = (
            {"EVENT_NAME": "pull_request", "PR_HEAD": base},
            {"EVENT_NAME": "pull_request", "PR_BASE": base, "PR_HEAD": base},
            {"EVENT_NAME": "push", "PUSH_SHA": base},
            {"EVENT_NAME": "schedule", "PR_BASE": base, "PR_HEAD": base,
             "PUSH_BEFORE": base, "PUSH_SHA": base, "BASE": base},
        )
        for env in cases:
            with self.subTest(event=env["EVENT_NAME"], fields=tuple(sorted(env))):
                result = self.scanner("--ci", extra_environment=env)
                self.assertEqual(result.returncode, 2)
                self.assertIn("Privacy check could not complete", result.stderr)
                self.assertNotIn("unrecognized arguments", result.stderr)

    def test_git_push_runs_hook_with_target_url(self):
        base = self.base()
        scripts = self.root / "scripts"
        hooks = self.root / ".githooks"
        scripts.mkdir()
        hooks.mkdir()
        shutil.copy2(privacy_check.__file__, scripts / "privacy_check.py")
        shutil.copy2(Path(privacy_check.__file__).resolve().parent.parent / ".githooks" / "pre-push", hooks / "pre-push")
        self.git("config", "core.hooksPath", str(hooks))
        self.git("checkout", "-qb", "topic", base)
        self.commit("topic.txt", "clean")
        self.git("push", "-q", "origin", "HEAD:refs/heads/topic")
        self.commit("topic.txt", "person@" + "privacy.invalid")
        result = subprocess.run(["git", "push", "-q", "origin", "HEAD:refs/heads/topic"], cwd=self.root, env=self.environment, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Privacy check rejected content", result.stderr)

    def test_ci_scan_passes_when_the_base_branch_moved_on(self):
        root = self.commit()
        self.git("branch", "main")
        self.git("checkout", "-qb", "topic", root)
        tip = self.commit("topic.txt", "clean")
        self.git("checkout", "main")
        main_tip = self.commit("main.txt", "clean")
        self.assertNotEqual(subprocess.run(
            ["git", "merge-base", "--is-ancestor", main_tip, tip],
            cwd=self.root, env=self.environment,
        ).returncode, 0)
        env = {
            "EVENT_NAME": "pull_request",
            "PR_BASE": main_tip,
            "PR_HEAD": tip,
            "BASE": root,
            "PUSH_BEFORE": "0" * len(root),
            "PUSH_SHA": "f" * len(root),
        }
        clean = self.scanner("--ci", extra_environment=env)
        self.assertEqual(clean.returncode, 0, clean.stderr)
        self.git("checkout", "topic")
        leaked_tip = self.commit("topic.txt", "clean again", extra_environment={
            "GIT_AUTHOR_NAME": "rdx-test",
            "GIT_AUTHOR_EMAIL": "person@" + "privacy.invalid",
        })
        leaked = self.scanner("--ci", extra_environment=dict(env, PR_HEAD=leaked_tip))
        self.assertEqual(leaked.returncode, 1)
        self.assertIn("non-noreply commit email", leaked.stderr)
        self.assertNotIn("privacy.invalid", leaked.stdout + leaked.stderr)

    def test_ci_scan_reads_a_parent_commit_that_main_does_not_have(self):
        root = self.commit()
        self.git("branch", "main")
        self.git("checkout", "-qb", "feature-a", root)
        parent = self.commit("parent.txt", "clean", extra_environment={
            "GIT_AUTHOR_NAME": "rdx-test",
            "GIT_AUTHOR_EMAIL": "person@" + "privacy.invalid",
        })
        self.git("checkout", "-qb", "feature-b", parent)
        child = self.commit("child.txt", "clean")
        result = self.scanner("--ci", extra_environment={
            "EVENT_NAME": "pull_request",
            "PR_BASE": parent,
            "PR_HEAD": child,
            "BASE": root,
            "PUSH_BEFORE": "0" * len(root),
            "PUSH_SHA": "f" * len(root),
        })
        self.assertEqual(result.returncode, 1)
        self.assertIn("non-noreply commit email", result.stderr)
        self.assertNotIn("privacy.invalid", result.stdout + result.stderr)

    def shallow_fixture(self):
        root = self.commit("a.txt", "clean")
        self.git("checkout", "-qb", "main")
        self.commit("m1.txt", "clean")
        main_tip = self.commit("m2.txt", "clean")
        self.git("checkout", "-qb", "topic", root)
        early = self.commit("early.txt", "clean", extra_environment={
            "GIT_AUTHOR_NAME": "rdx-test",
            "GIT_AUTHOR_EMAIL": "person@" + "privacy.invalid",
        })
        self.commit("t1.txt", "clean")
        self.commit("t2.txt", "clean")
        self.git("merge", "--no-ff", "-q", "-m", "Merge main", "main")
        tip = self.git("rev-parse", "HEAD").stdout.decode().strip()
        shallow = Path(tempfile.mkdtemp(prefix="rdx-privacy-shallow-"))
        self.addCleanup(shutil.rmtree, shallow, True)
        self.git("clone", "--depth", "3", "--no-local", "-q", str(self.root), str(shallow))
        marker = subprocess.run(
            ["git", "rev-parse", "--is-shallow-repository"],
            cwd=shallow, env=self.environment, check=True, capture_output=True, text=True,
        )
        self.assertEqual(marker.stdout.strip(), "true")
        self.assertNotEqual(subprocess.run(
            ["git", "cat-file", "-e", early], cwd=shallow, env=self.environment,
        ).returncode, 0)
        return shallow, main_tip, tip

    def test_a_shallow_repository_is_refused(self):
        shallow, main_tip, tip = self.shallow_fixture()
        full = self.scanner("--incoming", base=main_tip, tip=tip)
        self.assertEqual(full.returncode, 1, full.stderr)
        self.assertNotIn("privacy.invalid", full.stdout + full.stderr)
        self.assertEqual(subprocess.run(
            ["git", "merge-base", "--is-ancestor", main_tip, tip],
            cwd=shallow, env=self.environment,
        ).returncode, 0)
        scans = {
            "ci": self.scanner("--ci", cwd=shallow, extra_environment={
                "EVENT_NAME": "pull_request",
                "PR_BASE": main_tip,
                "PR_HEAD": tip,
                "BASE": main_tip,
            }),
            "incoming": self.scanner("--incoming", cwd=shallow, base=main_tip, tip=tip),
            "history": self.scanner("--history", cwd=shallow),
        }
        for mode, result in scans.items():
            with self.subTest(mode=mode):
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("git fetch --unshallow", result.stderr)
                self.assertNotIn("privacy.invalid", result.stdout + result.stderr)

    def test_a_push_from_a_shallow_repository_is_scanned_not_refused(self):
        shallow, _, tip = self.shallow_fixture()
        noreply = "rdx-test@users.noreply.github.com"
        identity = {
            "GIT_AUTHOR_NAME": "rdx-test", "GIT_AUTHOR_EMAIL": noreply,
            "GIT_COMMITTER_NAME": "rdx-test", "GIT_COMMITTER_EMAIL": noreply,
        }

        def add(name, author_email=None):
            (shallow / name).write_text("clean")
            environment = dict(self.environment, **identity)
            if author_email:
                environment["GIT_AUTHOR_EMAIL"] = author_email
            for command in (["add", "--", name], ["commit", "-qm", "Synthetic fixture"]):
                subprocess.run(["git", *command], cwd=shallow, env=environment,
                               check=True, capture_output=True)
            return subprocess.run(["git", "rev-parse", "HEAD"], cwd=shallow, env=environment,
                                  check=True, capture_output=True, text=True).stdout.strip()

        def push_scan(new):
            return self.scanner(
                "--outgoing", cwd=shallow, remote=self.root / ".git",
                updates=self.update("refs/heads/topic", new, "refs/heads/topic", tip),
            )

        clean = push_scan(add("clean.txt"))
        self.assertEqual(clean.returncode, 0, clean.stderr)
        leaky = push_scan(add("leaky.txt", "person@" + "privacy.invalid"))
        self.assertEqual(leaky.returncode, 1, leaky.stderr)
        self.assertIn("non-noreply commit email", leaky.stderr)
        self.assertNotIn("privacy.invalid", leaky.stdout + leaky.stderr)

    def test_a_git_that_echoes_the_option_is_treated_as_shallow(self):
        def fake_git(*args):
            if args[:2] == ("rev-parse", "--is-shallow-repository"):
                return b"--is-shallow-repository\n"
            raise RuntimeError("later git output")
        stderr = io.StringIO()
        with mock.patch.object(privacy_check, "git", side_effect=fake_git), \
                mock.patch.object(sys, "argv", ["privacy_check.py", "--history"]), \
                mock.patch.object(sys, "stderr", stderr):
            privacy_check.main()
        self.assertIn("git fetch --unshallow", stderr.getvalue())

    def test_tree_respects_relative_path_allowlists_multiline_keys_and_binaries(self):
        tree = self.root / "export-tree"
        fw = tree / "crates" / "rdx-win-desktop" / "src" / "firewall.rs"
        fw.parent.mkdir(parents=True)
        fw_content = 'let p = "C:' + '\\\\Users\\\\O\\\\rdx.exe";\n'
        fw.write_text(fw_content)

        listed_source = REPOSITORY / LISTED_KEY_PATH
        if listed_source.is_file():
            listed_key = listed_source.read_text()
            listed_target = tree / LISTED_KEY_PATH
            listed_target.parent.mkdir(parents=True)
            listed_target.write_text(listed_key)
        else:
            listed_key = KEY_BLOCK

        (tree / "clean.png").write_bytes(png((b"IDAT", LOOKS_LIKE_MAIL)))
        self.assertEqual(self.scanner("--tree", tree=tree).returncode, 0)

        bad_fw = tree / "other" / "firewall.rs"
        bad_fw.parent.mkdir(parents=True)
        bad_fw.write_text(fw_content)
        (tree / "copy.pem").write_text(listed_key)
        (tree / "bad.png").write_bytes(png((b"IDAT", LOOKS_LIKE_MAIL), (b"zTXt", b"Author\0\0" + zlib.compress(PERSONAL_EMAIL))))

        result = self.scanner("--tree", tree=tree)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertEqual(
            result.stderr.splitlines(),
            ['"bad.png":1', '"copy.pem":1', '"other/firewall.rs":1'],
        )
        self.assertNotIn(PERSONAL_EMAIL.decode(), result.stdout + result.stderr)
        self.assertNotIn("Users", result.stdout + result.stderr)

    def test_path_scoped_allowlists_are_not_cached_across_paths_in_history(self):
        base = self.base()
        self.git("checkout", "-qb", "topic", base)
        other_tailnet = "studio.other" + ".ts.net\n"
        self.commit("crates/rdx-session/src/target.rs", other_tailnet)
        self.assertEqual(self.scanner("--history").returncode, 0)
        tip = self.commit("copy.rs", other_tailnet)
        self.assertEqual(self.scanner("--worktree").returncode, 1)
        self.assertEqual(self.scanner("--history").returncode, 1)
        self.assertEqual(self.outgoing(self.outgoing_update(tip)).returncode, 1)

    def test_new_blind_spots_redacted_end_to_end(self):
        cases = (
            ("supabase project reference", "https://" + "abcdefghijklmnopqrst" + ".supabase.co"),
            ("credential", "pk_live" + "_" + "A" * 24),
            ("credential", "prod" + "_" + "AbCdEfGhIjKlMn"),
            ("credential", "fmu1" + "-a1b2c3d4-0123456789abcdef"),
            ("tailnet hostname", "mac.orca-walrus" + ".ts.net"),
            ("private network address", 'SUBNET_PREFIX="10.' + '42.99"'),
        )
        for category, payload in cases:
            with self.subTest(category=category, payload=payload[:12]):
                repo = Path(tempfile.mkdtemp(prefix="rdx-privacy-e2e-"))
                self.addCleanup(shutil.rmtree, repo, True)
                subprocess.run(["git", "init", "-q"], cwd=repo, env=self.environment, check=True)
                subprocess.run(["git", "config", "user.name", "rdx-test"], cwd=repo, env=self.environment, check=True)
                subprocess.run(["git", "config", "user.email", "rdx-test@users.noreply.github.com"],
                               cwd=repo, env=self.environment, check=True)
                subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=repo, env=self.environment, check=True)
                target = repo / "leak.txt"
                target.write_text(payload + "\n")
                worktree = self.scanner("--worktree", cwd=repo)
                self.assertEqual(worktree.returncode, 1)
                self.assertIn(category, worktree.stderr)
                self.assertNotIn(payload, worktree.stdout + worktree.stderr)

                subprocess.run(["git", "add", "leak.txt"], cwd=repo, env=self.environment, check=True)
                staged = self.scanner("--staged", cwd=repo)
                self.assertEqual(staged.returncode, 1)
                self.assertIn(category, staged.stderr)
                self.assertNotIn(payload, staged.stdout + staged.stderr)

                subprocess.run(["git", "commit", "-qm", "Add synthetic fixture"], cwd=repo, env=self.environment, check=True)
                subprocess.run(["git", "rm", "-q", "leak.txt"], cwd=repo, env=self.environment, check=True)
                subprocess.run(["git", "commit", "-qm", "Remove synthetic fixture"], cwd=repo, env=self.environment, check=True)
                self.assertEqual(self.scanner("--worktree", cwd=repo).returncode, 0)
                history = self.scanner("--history", cwd=repo)
                self.assertEqual(history.returncode, 1)
                self.assertIn(category, history.stderr)
                self.assertNotIn(payload, history.stdout + history.stderr)

    def test_env_example_path_allowed_while_real_env_files_and_dirty_contents_fail(self):
        # Protects the contract matching .gitignore (`!.env.example`): tracked lowercase
        # `.env.example` file templates pass path checks when clean, while `.env`, `.env.local`,
        # `.env.example.local`, case variants (`.ENV.EXAMPLE`), directories named `.env.example/`,
        # and dirty `.env.example` contents still fail closed across scan_path, --worktree,
        # --staged, and --tree.
        for allowed in (".env.example", "sub/.env.example"):
            with self.subTest(allowed=allowed):
                self.assertEqual(privacy_check.scan_path(allowed), set())

        for blocked in (
            ".env",
            ".env.local",
            ".env.production",
            ".env.example.local",
            "nested/.env.local",
            ".ENV.EXAMPLE",
            ".Env.Example",
            "dir/.ENV.EXAMPLE",
            ".env.example/nested.txt",
            ".env.example/",
        ):
            with self.subTest(blocked=blocked):
                self.assertIn("local artifact path", privacy_check.scan_path(blocked))

        template = self.root / ".env.example"
        template.write_text("RDX_ACCOUNT_URL=https://example.supabase.co\n")
        sub_template = self.root / "sub" / ".env.example"
        sub_template.parent.mkdir()
        sub_template.write_text("RDX_ACCOUNT_URL=https://example.supabase.co\n")
        self.assertEqual(self.scanner("--worktree").returncode, 0)
        self.git("add", ".env.example", "sub/.env.example")
        self.assertEqual(self.scanner("--staged").returncode, 0)

        tree = self.root / "env-tree"
        tree.mkdir()
        tree_template = tree / ".env.example"
        tree_template.write_text("RDX_ACCOUNT_URL=https://example.supabase.co\n")
        self.assertEqual(self.scanner("--tree", tree=tree).returncode, 0)

        dirty_payload = "https://" + "abcdefghijklmnopqrst" + ".supabase.co"
        template.write_text(f"RDX_ACCOUNT_URL={dirty_payload}\n")
        tree_template.write_text(f"RDX_ACCOUNT_URL={dirty_payload}\n")
        for mode in ("--worktree", "--tree"):
            result = self.scanner(mode, tree=tree if mode == "--tree" else None)
            self.assertEqual(result.returncode, 1, mode)
            self.assertNotIn(dirty_payload, result.stdout + result.stderr)
        self.git("add", ".env.example")
        staged_dirty = self.scanner("--staged")
        self.assertEqual(staged_dirty.returncode, 1)
        self.assertNotIn(dirty_payload, staged_dirty.stdout + staged_dirty.stderr)

        shutil.rmtree(tree)
        template.write_text("RDX_ACCOUNT_URL=https://example.supabase.co\n")
        self.git("add", ".env.example")
        for forbidden_rel in (
            ".env",
            ".env.local",
            ".env.example.local",
            "dir/.ENV.EXAMPLE",
            "nested_dir/.env.example/nested.txt",
        ):
            bad_file = self.root / forbidden_rel
            bad_file.parent.mkdir(parents=True, exist_ok=True)
            bad_file.write_text("RDX_ACCOUNT_URL=https://example.supabase.co\n")
            wt = self.scanner("--worktree")
            self.assertEqual(wt.returncode, 1, forbidden_rel)
            self.assertIn("local artifact path", wt.stderr)
            self.git("add", "-f", forbidden_rel)
            st = self.scanner("--staged")
            self.assertEqual(st.returncode, 1, forbidden_rel)
            self.assertIn("local artifact path", st.stderr)
            self.git("rm", "-qf", forbidden_rel)


class CiRangeTests(unittest.TestCase):
    def test_pull_request_and_push_select_their_range(self):
        base, tip, before, sha = ("a" * 40, "b" * 40, "c" * 40, "d" * 40)
        self.assertEqual(
            privacy_check.event_range("pull_request", merge_base=base, pr_head=tip, before=before, sha=sha),
            (base, tip),
        )
        self.assertEqual(
            privacy_check.event_range("push", merge_base=base, pr_head=tip, before=before, sha=sha),
            (before, sha),
        )

    def test_missing_or_unknown_event_fails_closed(self):
        tip = "b" * 40
        with self.assertRaises(ValueError):
            privacy_check.event_range("pull_request", pr_head=tip)
        with self.assertRaises(ValueError):
            privacy_check.event_range("push", sha=tip)
        with self.assertRaises(ValueError):
            privacy_check.event_range("schedule", merge_base=tip, pr_head=tip, before=tip, sha=tip)


class WorkflowTests(unittest.TestCase):
    def test_privacy_scan_job_runs_ci_range_mode(self):
        text = (REPOSITORY / ".github/workflows/check.yml").read_text()
        match = re.search(r"^  privacy:\n(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", text, re.M | re.S)
        self.assertIsNotNone(match)
        job = match.group(1)
        if (REPOSITORY / "scripts/public_workflow_policy.py").is_file():
            self.assertIn('git show "$trusted:scripts/privacy_check.py" > "$scanner"', job)
            self.assertIn('python3 -I "$scanner" --ci', job)
            self.assertIn('python3 -I "$scanner" --worktree', job)
        else:
            self.assertIn("scripts/privacy_check.py --ci", job)
            self.assertNotIn("privacy_check.py --history", job)
        self.assertIn("PR_HEAD: ${{ github.event.pull_request.head.sha }}", job)
        self.assertIn("PUSH_BEFORE: ${{ github.event.before }}", job)
        self.assertIn("PUSH_SHA: ${{ github.sha }}", job)
        self.assertIn("BASE: ${{ needs.changes.outputs.base }}", job)
        self.assertIn('python3 -I "$scanner" --message "$pr_meta"', job)
        changes = re.search(r"^  changes:\n(.*?)(?=^  [A-Za-z0-9_-]+:|\Z)", text, re.M | re.S)
        self.assertIsNotNone(changes)
        change = changes.group(1)
        self.assertIn("ref: ${{ github.event.pull_request.head.sha || github.sha }}", change)
        self.assertIn("git merge-base origin/main HEAD", change)


class HardenedCredentialAndPathTests(unittest.TestCase):
    def test_expanded_provider_tokens_and_webhooks_are_rejected(self):
        payloads = (
            "ABIA" + "IOSFODNN7EXAMPLE",
            "ACCA" + "IOSFODNN7EXAMPLE",
            "ek_live" + "_" + "A" * 24,
            "mk_test" + "_" + "B" * 24,
            "sb_publishable" + "_" + "A" * 24,
            "sk-proj" + "-" + "A" * 24,
            "sk-svcacct" + "-" + "A" * 24,
            "sk-admin" + "-" + "A" * 24,
            "sk-" + "a" * 20 + "T3BlbkFJ" + "b" * 20,
            "sk-ant-api03" + "-" + "A" * 24,
            "sk-ant-oat01" + "-" + "B" * 24,
            "AIza" + "SyA1234567890" + "abcdefghijklmnopqrstuv",
            "GOCSPX" + "-" + "A" * 28,
            '"private_key_' + 'id": "' + "a" * 40 + '"',
            "cfut" + "_" + "A" * 24,
            "cfat" + "_" + "B" * 24,
            "npm" + "_" + "A" * 36,
            ":_auth" + "Token=abc123def456ghi789",
            "pypi-" + "AgEIcHlwaS5vcmc" + "A" * 32,
            "cio" + "A" * 32,
            "glpat" + "-" + "A" * 20,
            "dop_v1" + "_" + "a" * 64,
            "SG." + "A" * 22 + "." + "B" * 43,
            "lin_api" + "_" + "A" * 40,
            "pscale_tkn" + "_" + "A" * 32,
            "shpat" + "_" + "a" * 32,
            "hf" + "_" + "A" * 34,
            "xai" + "-" + "A" * 40,
            "gsk" + "_" + "A" * 40,
            "r8" + "_" + "A" * 37,
            "dp.st" + "." + "A" * 30,
            "AGE-SECRET-KEY-1" + "Q" * 58,
            "https://hooks.slack.com/services/" + "T12345678/B12345678/" + "A" * 24,
            "https://discord.com/api/webhooks/" + "123456789012345678/" + "A" * 64,
        )
        for payload in payloads:
            with self.subTest(prefix=payload[:12]):
                self.assertIn("credential", privacy_check.scan(payload))
        self.assertFalse(privacy_check.scan(":_auth" + "Token=${NPM_TOKEN}"))

    def test_verified_jwt_is_rejected_while_non_jwt_base64_passes(self):
        header = base64.urlsafe_b64encode(b'{"alg":"HS256","typ":"JWT"}').rstrip(b"=").decode("ascii")
        payload = base64.urlsafe_b64encode(b'{"sub":"user-1","role":"service_role"}').rstrip(b"=").decode("ascii")
        token = f"{header}.{payload}." + "A" * 32
        self.assertIn("credential", privacy_check.scan(token))

        bad_header = base64.urlsafe_b64encode(b'{"note":"not-a-jwt"}').rstrip(b"=").decode("ascii")
        self.assertFalse(privacy_check.scan(f"{bad_header}.{payload}." + "A" * 32))
        self.assertFalse(privacy_check.scan("eyJnotvalidjson.eyJnotvalidjson." + "A" * 32))

    def test_database_credential_urls_reject_real_hosts_and_allow_placeholders(self):
        rejected = (
            "postgres://dbuser:Sup3rS3cretP4ss" + "@" + "db.prod.invalid:5432/app",
            "postgresql://admin:P4ssw0rd99" + "@" + "db.internal.invalid/rdx",
            "rediss://default:Tok3nV4lue99" + "@" + "cache.prod.invalid:6379",
            "mongodb+srv://app:S3cr3t9876" + "@" + "cluster0.prod.invalid/db",
            "mysql://root:M9xK2pL7qW" + "@" + "mysql.prod.invalid:3306/db",
        )
        for value in rejected:
            with self.subTest(rejected=value[:16]):
                self.assertIn("credential", privacy_check.scan(value))

        allowed_full = (
            "postgres://dbuser:Sup3rS3cretP4ss" + "@" + "db.example.com:5432/app",
            "postgres://dbuser:Sup3rS3cretP4ss" + "@" + "localhost:5432/app",
            "postgres://dbuser:Sup3rS3cretP4ss" + "@" + "192.0.2.10:5432/app",
        )
        for value in allowed_full:
            with self.subTest(allowed=value):
                self.assertFalse(privacy_check.scan(value))

        allowed_no_credential = (
            "postgres://dbuser:${DB_PASSWORD}" + "@" + "db.prod.invalid:5432/app",
            "postgres://dbuser:password" + "@" + "db.prod.invalid:5432/app",
        )
        for value in allowed_no_credential:
            with self.subTest(allowed=value):
                self.assertNotIn("credential", privacy_check.scan(value))

    def test_secret_env_assignments_reject_concrete_secrets_and_allow_placeholders(self):
        rejected = (
            "RDX_UPDATE_SIGNING_KEY" + "=MIGHAgEAMBMGByqGSM49AgEG9876",
            "GUEST_SPLICE_SECRET" + "=k9Xp2Lm8Qv4Zr7Wn1Yc5",
            "AWS_SECRET_ACCESS_KEY" + "=wJalrXUtnFEMI/K7MDENG/bPxRfiCY",
            "SUPABASE_SERVICE_ROLE_KEY" + ': "s3cr3tValu3AbCdEf123456"',
        )
        for value in rejected:
            with self.subTest(rejected=value[:24]):
                self.assertIn("credential", privacy_check.scan(value))

        allowed = (
            "RDX_UPDATE_SIGNING_KEY" + ": ${{ secrets.RDX_UPDATE_SIGNING_KEY }}",
            "GUEST_SPLICE_SECRET" + "=synthetic-splice-secret-value-1234",
            "RDX_ACCOUNT_ANON_KEY" + "=example-anon-key-1234567890",
            "RDX_GUEST_TOKEN" + "=AAAAAAAAAAAAAAAAAAAA",
            "RDX_GUEST_TOKEN" + "=test-token-1234567890",
        )
        for value in allowed:
            with self.subTest(allowed=value):
                self.assertFalse(privacy_check.scan(value))

    def test_wsl_home_paths_and_expanded_secret_files_are_rejected(self):
        self.assertIn("personal home path", privacy_check.scan("/mnt/c/" + "Users/fictional/rdx"))

        for path in ("id_ecdsa", "id_dsa", "id_ed25519_sk", "id_ecdsa_sk", ".envrc", "sub/.envrc"):
            with self.subTest(part=path):
                self.assertIn("local artifact path", privacy_check.scan_path(path))

        for path in (
            ".netrc",
            ".pypirc",
            ".pgpass",
            ".htpasswd",
            "credentials.json",
            "service-account.json",
            "secrets.json",
            "secrets.yaml",
            "secrets.yml",
            "google-services.json",
            "ios/GoogleService-Info.plist",
            "release.jks",
            "signing.keystore",
            "vault.kdbx",
            "login.keychain",
            "login.keychain-db",
            "backup.age",
            "cert.pkcs12",
            "server.key",
        ):
            with self.subTest(secret_file=path):
                self.assertIn("credential file path", privacy_check.scan_path(path))


if __name__ == "__main__":
    unittest.main()
