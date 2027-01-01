"""Strict whitelist YAML 1.2 AST parser and security policy for public GitHub Actions workflows.

Pure Python 3.12 stdlib (zero third-party dependencies, zero subprocesses). Shared directly
by both `scripts/export_public.py` (in the private repository) and
`scripts/test_public_workflows.py` (in the exported public repository) so verification and
public CI enforce the exact same fail-closed AST rules with zero drift.
"""

from collections.abc import Iterable, Iterator
import re
from typing import Any


ALLOWED_HOSTED_RUNNERS = frozenset({
    "ubuntu-latest",
    "macos-15",
    "windows-latest",
})
ALLOWED_RELEASE_RUNNERS = ALLOWED_HOSTED_RUNNERS | frozenset({
    "ubuntu-24.04-arm",
})
FORBIDDEN_RELEASE_TOKENS = (
    "self-hosted",
    "ios-build",
    "rdx-publish",
    "rdx-gate",
    "MERGE_QUEUE_TOKEN",
)
FORBIDDEN_WORKFLOW_TOKENS = (
    *FORBIDDEN_RELEASE_TOKENS,
    "secrets.",
)
SHA_PINNED_USES_RE = re.compile(
    r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)*@[0-9a-f]{40}\Z"
)
GITHUB_LOGIN_RE = re.compile(r"^(?!.*--)[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?\Z")
EXPECTED_PERMISSIONS_CI = {"contents": "read"}
EXPECTED_PERMISSIONS_PR_GATE = {"contents": "read", "pull-requests": "write"}
EXPECTED_PERMISSIONS_RELEASE_ALLOWED = ({"contents": "read"}, {"contents": "write"})
PR_GATE_FILENAME = "pr-contributor-gate.yml"
RELEASE_FILENAME = "release.yml"
RELEASE_ENVIRONMENT = "release"
PR_GATE_UNTRUSTED_SUBSTRINGS = (
    "pull_request.head",
    "head.sha",
    "head.ref",
    "head.label",
    "head.repo",
    "pull_request.title",
    "pull_request.body",
    "github.head_ref",
)
PR_GATE_UNTRUSTED_EXPR_WORD_RE = re.compile(r"\b(?:title|body|head|head_ref|tojson)\b", re.IGNORECASE)
SECRETS_WORD_RE = re.compile(r"\bsecrets\b", re.IGNORECASE)
RELEASE_SECRET_EXPR_RE = re.compile(r"^\s*secrets\.[A-Z][A-Z0-9_]*\s*\Z")
CI_EVENTS = {"pull_request": None, "push": {"branches": ["main"]}, "workflow_dispatch": None}
RELEASE_EVENTS = {"push": {"tags": ["v*"]}, "workflow_dispatch": None}
CI_ACTIONS = frozenset({
    "actions/checkout", "actions/setup-node", "actions/setup-python",
    "actions/upload-artifact", "Swatinem/rust-cache",
})
RELEASE_ACTIONS = CI_ACTIONS | frozenset({
    "actions/download-artifact",
})
PREVIEW_CONDITION = "github.event_name == 'push' && github.ref == 'refs/heads/main' && github.ref_protected"
PREVIEW_UPLOAD = {
    "name": "unsigned-cli-${{ runner.os }}-${{ runner.arch }}-${{ github.sha }}",
    "path": "${{ runner.temp }}/rdx-ci-preview/rdx-preview.zip\n${{ runner.temp }}/rdx-ci-preview/SHA256SUMS\n",
    "retention-days": 1,
    "if-no-files-found": "error",
    "compression-level": 0,
}
DISALLOWED_JOB_KEYS = ("container", "services", "environment")
RELEASE_DISALLOWED_JOB_KEYS = ("container", "services")


class WorkflowYamlError(ValueError):
    """Raised when a workflow YAML document falls outside the strict safe YAML 1.2 subset."""

    def __init__(self, line_no: int, message: str) -> None:
        self.line_no = line_no
        self.message = message
        super().__init__(f"line {line_no}: {message}")


_MAX_NESTING_DEPTH = 32
_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_.-]*\Z")
_DISALLOWED_KEY_LOWER = frozenset({"true", "false", "null"})
_BLOCK_HEADER_RE = re.compile(r"^([|>])(?:([+-])([1-9])|([1-9])([+-])?|([+-]))?(?: +#.*)? *\Z")
_INT_RE = re.compile(r"^[-+]?(?:0|[1-9][0-9]*)\Z")
_FLOAT_RE = re.compile(
    r"^[-+]?(?:[0-9]+\.[0-9]*|\.[0-9]+)(?:[eE][-+]?[0-9]+)?\Z|^[-+]?[0-9]+[eE][-+]?[0-9]+\Z"
)
_PLAIN_FORBIDDEN_FIRST = frozenset("{}[],&*!%@`'\"|>?:")
_FLOW_PLAIN_FORBIDDEN = frozenset("{}[],")
_DOUBLE_ESCAPES = {
    "0": "\0",
    "a": "\a",
    "b": "\b",
    "t": "\t",
    "n": "\n",
    "v": "\v",
    "f": "\f",
    "r": "\r",
    "e": "\x1b",
    " ": " ",
    '"': '"',
    "/": "/",
    "\\": "\\",
    "N": "\x85",
    "_": "\xa0",
    "L": "\u2028",
    "P": "\u2029",
}


def _scan_single_quoted(text: str, start: int, line_no: int) -> tuple[str, int]:
    out: list[str] = []
    idx = start + 1
    length = len(text)
    while idx < length:
        ch = text[idx]
        if ch == "'":
            if idx + 1 < length and text[idx + 1] == "'":
                out.append("'")
                idx += 2
                continue
            return "".join(out), idx + 1
        out.append(ch)
        idx += 1
    raise WorkflowYamlError(line_no, "disallowed multiline or unterminated single-quoted scalar")


def _scan_double_quoted(text: str, start: int, line_no: int) -> tuple[str, int]:
    out: list[str] = []
    idx = start + 1
    length = len(text)
    while idx < length:
        ch = text[idx]
        if ch == '"':
            return "".join(out), idx + 1
        if ch != "\\":
            out.append(ch)
            idx += 1
            continue
        if idx + 1 >= length:
            raise WorkflowYamlError(line_no, "disallowed multiline or unterminated double-quoted scalar")
        esc = text[idx + 1]
        if esc in _DOUBLE_ESCAPES:
            out.append(_DOUBLE_ESCAPES[esc])
            idx += 2
        elif esc in ("x", "u", "U"):
            width = {"x": 2, "u": 4, "U": 8}[esc]
            hex_part = text[idx + 2 : idx + 2 + width]
            if len(hex_part) != width or any(c not in "0123456789abcdefABCDEF" for c in hex_part):
                raise WorkflowYamlError(line_no, f"invalid \\{esc} escape in double-quoted scalar")
            code_point = int(hex_part, 16)
            if code_point > 0x10FFFF or 0xD800 <= code_point <= 0xDFFF:
                raise WorkflowYamlError(line_no, f"out-of-range Unicode escape \\{esc}{hex_part}")
            out.append(chr(code_point))
            idx += 2 + width
        else:
            raise WorkflowYamlError(line_no, f"unknown YAML escape '\\{esc}' in double-quoted scalar")
    raise WorkflowYamlError(line_no, "disallowed multiline or unterminated double-quoted scalar")


def _check_trailing_comment(tail: str, line_no: int, context: str) -> None:
    if not tail:
        return
    if tail[0] != " ":
        raise WorkflowYamlError(line_no, f"unexpected trailing characters after {context}")
    stripped = tail.lstrip(" ")
    if stripped and not stripped.startswith("#"):
        raise WorkflowYamlError(line_no, f"unexpected trailing tokens after {context}")


def _coerce_plain_scalar(raw: str) -> Any:
    if raw in ("null", "Null", "NULL", "~"):
        return None
    if raw in ("true", "True", "TRUE"):
        return True
    if raw in ("false", "False", "FALSE"):
        return False
    if _INT_RE.fullmatch(raw):
        return int(raw)
    if _FLOAT_RE.fullmatch(raw):
        return float(raw)
    return raw


def _parse_plain_scalar(text: str, line_no: int, *, in_flow: bool = False) -> Any:
    if not in_flow:
        comment_idx = text.find(" #")
        if comment_idx != -1:
            text = text[:comment_idx]
    raw = text.strip(" ")
    if not raw:
        raise WorkflowYamlError(line_no, "empty plain scalar")
    first = raw[0]
    if first in _PLAIN_FORBIDDEN_FIRST or first == "#":
        raise WorkflowYamlError(line_no, f"disallowed YAML syntax starting with {first!r}")
    if raw in ("-", "---", "...") or raw.startswith(("- ", "--- ", "... ")):
        raise WorkflowYamlError(line_no, "disallowed YAML indicator or document marker")
    if ": " in raw or raw.endswith(":"):
        raise WorkflowYamlError(line_no, "disallowed ': ' or trailing ':' inside plain scalar")
    if in_flow:
        if " #" in raw:
            raise WorkflowYamlError(line_no, "disallowed comment inside flow sequence")
        if any(ch in _FLOW_PLAIN_FORBIDDEN for ch in raw):
            raise WorkflowYamlError(line_no, "disallowed nested flow indicator inside flow sequence")
    return _coerce_plain_scalar(raw)


def _parse_flow_sequence_line(text: str, line_no: int) -> list[Any]:
    items: list[Any] = []
    pos = 1
    length = len(text)
    while True:
        while pos < length and text[pos] == " ":
            pos += 1
        if pos >= length:
            raise WorkflowYamlError(line_no, "disallowed multiline or unterminated flow sequence")
        if text[pos] == "]":
            pos += 1
            break
        if text[pos] == ",":
            raise WorkflowYamlError(line_no, "unexpected ',' in flow sequence")
        if text[pos] == "'":
            val, pos = _scan_single_quoted(text, pos, line_no)
        elif text[pos] == '"':
            val, pos = _scan_double_quoted(text, pos, line_no)
        else:
            start = pos
            while pos < length and text[pos] not in (",", "]"):
                pos += 1
            if pos >= length:
                raise WorkflowYamlError(line_no, "disallowed multiline or unterminated flow sequence")
            val = _parse_plain_scalar(text[start:pos], line_no, in_flow=True)
        items.append(val)
        while pos < length and text[pos] == " ":
            pos += 1
        if pos >= length:
            raise WorkflowYamlError(line_no, "disallowed multiline or unterminated flow sequence")
        if text[pos] == ",":
            pos += 1
            continue
        if text[pos] == "]":
            pos += 1
            break
        raise WorkflowYamlError(line_no, f"expected ',' or ']' in flow sequence, got {text[pos]!r}")
    _check_trailing_comment(text[pos:], line_no, "flow sequence")
    return items


def _find_mapping_colon(text: str) -> int:
    if not text or text[0] in _PLAIN_FORBIDDEN_FIRST or text[0] == "#":
        return -1
    limit = text.find(" #")
    scan = text if limit == -1 else text[:limit]
    for idx, ch in enumerate(scan):
        if ch == ":" and (idx + 1 == len(scan) or scan[idx + 1] == " "):
            return idx
    return -1


def _split_mapping_entry(text: str, line_no: int) -> tuple[str, str] | None:
    colon = _find_mapping_colon(text)
    if colon == -1:
        return None
    key = text[:colon]
    if key == "<<":
        raise WorkflowYamlError(line_no, "disallowed YAML merge key '<<:'")
    if not _KEY_RE.fullmatch(key) or key.lower() in _DISALLOWED_KEY_LOWER:
        raise WorkflowYamlError(line_no, f"disallowed YAML mapping key {key!r}")
    return key, text[colon + 1 :]


def _fold_block_lines(lines: list[str]) -> str:
    parts: list[str] = []
    idx = 0
    length = len(lines)
    while idx < length and lines[idx] == "":
        parts.append("\n")
        idx += 1
    prev: str | None = None
    while idx < length:
        empty_run = 0
        while idx < length and lines[idx] == "":
            empty_run += 1
            idx += 1
        curr = lines[idx]
        idx += 1
        if prev is not None:
            if prev[0] in (" ", "\t") or curr[0] in (" ", "\t"):
                parts.append("\n" * (empty_run + 1))
            elif empty_run == 0:
                parts.append(" ")
            else:
                parts.append("\n" * empty_run)
        parts.append(curr)
        prev = curr
    return "".join(parts)


class _StrictYamlParser:
    def __init__(self, lines: list[str], ended_with_nl: bool) -> None:
        self.lines = lines
        self.ended_with_nl = ended_with_nl
        self.pos = 0

    def _skip_ignorable(self) -> None:
        while self.pos < len(self.lines):
            line = self.lines[self.pos]
            line_no = self.pos + 1
            if "\t" in line:
                raise WorkflowYamlError(line_no, "disallowed tab character outside block scalar")
            stripped = line.lstrip(" ")
            if not stripped or stripped.startswith("#"):
                self.pos += 1
                continue
            if line in ("---", "...") or line.startswith(("--- ", "... ")):
                raise WorkflowYamlError(line_no, "disallowed YAML document marker")
            if stripped.startswith("%"):
                raise WorkflowYamlError(line_no, "disallowed YAML directive")
            break

    def _peek(self) -> tuple[int, int, str] | None:
        self._skip_ignorable()
        if self.pos >= len(self.lines):
            return None
        line = self.lines[self.pos]
        stripped = line.lstrip(" ")
        return self.pos + 1, len(line) - len(stripped), stripped

    def _parse_block_scalar(self, header: str, parent_indent: int, line_no: int) -> str:
        match = _BLOCK_HEADER_RE.fullmatch(header)
        if not match:
            raise WorkflowYamlError(line_no, f"invalid YAML block scalar header {header!r}")
        style = match.group(1)
        chomp = match.group(2) or match.group(5) or match.group(6) or ""
        explicit = match.group(3) or match.group(4)
        content_indent: int | None = parent_indent + int(explicit) if explicit else None
        leading_blank_lens: list[int] = []
        raw_content: list[str] = []

        while self.pos < len(self.lines):
            line = self.lines[self.pos]
            cur_line_no = self.pos + 1
            if line.strip(" ") == "":
                if content_indent is None:
                    leading_blank_lens.append(len(line))
                elif len(line) > content_indent:
                    raw_content.append(line[content_indent:])
                else:
                    raw_content.append("")
                self.pos += 1
                continue

            sp = len(line) - len(line.lstrip(" "))
            if content_indent is None:
                if sp <= parent_indent:
                    break
                if line[sp] == "\t":
                    raise WorkflowYamlError(cur_line_no, "disallowed tab in block scalar indentation")
                if any(blen > sp for blen in leading_blank_lens):
                    raise WorkflowYamlError(cur_line_no, "leading empty line exceeds block scalar indentation")
                content_indent = sp
                raw_content.extend("" for _ in leading_blank_lens)
                leading_blank_lens.clear()
                raw_content.append(line[content_indent:])
                self.pos += 1
            else:
                if sp < content_indent:
                    if line[sp] == "\t" and sp > parent_indent:
                        raise WorkflowYamlError(cur_line_no, "disallowed tab in block scalar indentation")
                    break
                raw_content.append(line[content_indent:])
                self.pos += 1

        has_trailing_nl = self.pos < len(self.lines) or self.ended_with_nl
        if content_indent is None:
            empty_count = len(leading_blank_lens)
            if chomp == "+" and empty_count > 0:
                return "\n" * (empty_count - (0 if has_trailing_nl else 1))
            return ""

        trailing_empty = 0
        while raw_content and raw_content[-1] == "":
            raw_content.pop()
            trailing_empty += 1

        if not raw_content:
            if chomp == "+" and trailing_empty > 0:
                return "\n" * (trailing_empty - (0 if has_trailing_nl else 1))
            return ""

        body = "\n".join(raw_content) if style == "|" else _fold_block_lines(raw_content)
        if chomp == "-":
            return body
        if chomp == "+":
            return body + ("\n" * (trailing_empty + (1 if has_trailing_nl else 0)))
        return body + ("\n" if (has_trailing_nl or trailing_empty > 0) else "")

    def _parse_inline_value(self, raw_val: str, parent_indent: int, line_no: int) -> Any:
        val = raw_val.lstrip(" ")
        if not val:
            raise WorkflowYamlError(line_no, "empty scalar value")
        if val[0] == "'":
            decoded, end_pos = _scan_single_quoted(val, 0, line_no)
            _check_trailing_comment(val[end_pos:], line_no, "single-quoted scalar")
            return decoded
        if val[0] == '"':
            decoded, end_pos = _scan_double_quoted(val, 0, line_no)
            _check_trailing_comment(val[end_pos:], line_no, "double-quoted scalar")
            return decoded
        if val[0] == "[":
            return _parse_flow_sequence_line(val, line_no)
        if val[0] in ("|", ">"):
            return self._parse_block_scalar(val, parent_indent, line_no)
        return _parse_plain_scalar(val, line_no)

    def _parse_block_value(self, parent_indent: int, allow_same_indent_seq: bool, depth: int) -> Any:
        nxt = self._peek()
        if nxt is None:
            return None
        line_no, indent, stripped = nxt
        is_seq = stripped == "-" or stripped.startswith("- ")
        if is_seq and (indent > parent_indent or (allow_same_indent_seq and indent == parent_indent)):
            return self._parse_sequence(indent, depth + 1)
        if indent <= parent_indent:
            return None
        if _split_mapping_entry(stripped, line_no) is not None:
            return self._parse_mapping(indent, depth + 1)
        if stripped[0] in ("|", ">"):
            raise WorkflowYamlError(line_no, "disallowed block scalar header on separate line")
        self.pos += 1
        return self._parse_inline_value(stripped, parent_indent, line_no)

    def _parse_mapping_rest(
        self,
        expected_indent: int,
        depth: int,
        result: dict[str, Any],
        seen_lower: dict[str, str],
    ) -> dict[str, Any]:
        if depth > _MAX_NESTING_DEPTH:
            raise WorkflowYamlError(self.pos + 1, "maximum YAML nesting depth exceeded")
        while True:
            nxt = self._peek()
            if nxt is None:
                break
            line_no, indent, stripped = nxt
            if indent < expected_indent:
                break
            if indent > expected_indent:
                raise WorkflowYamlError(
                    line_no,
                    f"unexpected indentation (expected {expected_indent}, got {indent})",
                )
            entry = _split_mapping_entry(stripped, line_no)
            if entry is None:
                if stripped.startswith(("'", '"')):
                    raise WorkflowYamlError(line_no, "disallowed quoted YAML mapping key")
                if stripped == "?" or stripped.startswith("? "):
                    raise WorkflowYamlError(line_no, "disallowed YAML explicit mapping key '?'")
                raise WorkflowYamlError(line_no, "expected YAML mapping key")
            key, val_raw = entry
            lower = key.lower()
            if lower in seen_lower:
                raise WorkflowYamlError(
                    line_no,
                    f"duplicate YAML mapping key {key!r} (conflicts with {seen_lower[lower]!r})",
                )
            seen_lower[lower] = key
            self.pos += 1
            val_trimmed = val_raw.lstrip(" ")
            if not val_trimmed or val_trimmed.startswith("#"):
                result[key] = self._parse_block_value(expected_indent, True, depth)
            else:
                result[key] = self._parse_inline_value(val_trimmed, expected_indent, line_no)
        return result

    def _parse_mapping(self, expected_indent: int, depth: int) -> dict[str, Any]:
        return self._parse_mapping_rest(expected_indent, depth, {}, {})

    def _parse_sequence(self, seq_indent: int, depth: int) -> list[Any]:
        if depth > _MAX_NESTING_DEPTH:
            raise WorkflowYamlError(self.pos + 1, "maximum YAML nesting depth exceeded")
        items: list[Any] = []
        while True:
            nxt = self._peek()
            if nxt is None:
                break
            line_no, indent, stripped = nxt
            if indent < seq_indent:
                break
            if indent > seq_indent:
                raise WorkflowYamlError(
                    line_no,
                    f"unexpected indentation in sequence (expected {seq_indent}, got {indent})",
                )
            if not (stripped == "-" or stripped.startswith("- ")):
                break
            raw_line = self.lines[self.pos]
            after_dash = raw_line[seq_indent + 1 :]
            self.pos += 1
            rest = after_dash.lstrip(" ")
            if not rest or rest.startswith("#"):
                items.append(self._parse_block_value(seq_indent, False, depth))
                continue
            if rest == "-" or rest.startswith("- "):
                raise WorkflowYamlError(line_no, "disallowed compact nested YAML sequence '- -'")
            content_col = seq_indent + 1 + (len(after_dash) - len(rest))
            entry = _split_mapping_entry(rest, line_no)
            if entry is not None:
                key, val_raw = entry
                val_trimmed = val_raw.lstrip(" ")
                if not val_trimmed or val_trimmed.startswith("#"):
                    first_val = self._parse_block_value(content_col, True, depth + 1)
                else:
                    first_val = self._parse_inline_value(val_trimmed, content_col, line_no)
                items.append(
                    self._parse_mapping_rest(content_col, depth + 1, {key: first_val}, {key.lower(): key})
                )
            else:
                items.append(self._parse_inline_value(rest, seq_indent, line_no))
        return items


def parse_strict_workflow_yaml(text: str) -> dict[str, Any]:
    """Parse a workflow YAML document under a strict, unambiguous subset of YAML 1.2."""
    if "\ufeff" in text:
        raise WorkflowYamlError(1, "disallowed UTF-8 BOM")
    if "\x00" in text:
        raise WorkflowYamlError(1, "disallowed NUL byte")
    normalized = text.replace("\r\n", "\n")
    line_no = 1
    for ch in normalized:
        if ch == "\n":
            line_no += 1
            continue
        code = ord(ch)
        if (code < 0x20 and ch != "\t") or 0x7F <= code <= 0x9F or ch in ("\u2028", "\u2029"):
            raise WorkflowYamlError(line_no, f"disallowed control or line-separator character U+{code:04X}")
    ended_with_nl = normalized.endswith("\n")
    lines = normalized[:-1].split("\n") if ended_with_nl else (normalized.split("\n") if normalized else [])
    parser = _StrictYamlParser(lines, ended_with_nl)
    first = parser._peek()
    if first is None:
        raise WorkflowYamlError(1, "empty workflow document")
    start_line, indent, _ = first
    if indent != 0:
        raise WorkflowYamlError(start_line, f"top-level mapping must start at column 0 (got indent {indent})")
    doc = parser._parse_mapping(0, 0)
    trailing = parser._peek()
    if trailing is not None:
        raise WorkflowYamlError(trailing[0], "unexpected trailing YAML content")
    return doc


def _iter_gha_expressions(text: str) -> Iterator[str]:
    """Yield every `${{ ... }}` expression body using single-quote-aware linear scanning."""
    idx = 0
    length = len(text)
    while True:
        start = text.find("${{", idx)
        if start == -1:
            return
        pos = start + 3
        in_single = False
        found_end = False
        while pos < length:
            ch = text[pos]
            if in_single:
                if ch == "'":
                    if pos + 1 < length and text[pos + 1] == "'":
                        pos += 2
                        continue
                    in_single = False
                pos += 1
                continue
            if ch == "'":
                in_single = True
                pos += 1
                continue
            if ch == "}" and pos + 1 < length and text[pos + 1] == "}":
                yield text[start + 3 : pos]
                idx = pos + 2
                found_end = True
                break
            pos += 1
        if not found_end:
            yield text[start + 3 :]
            return


def _ci_lookup(mapping: dict[Any, Any], target_lower: str) -> tuple[bool, str | None, Any]:
    for key, val in mapping.items():
        if isinstance(key, str) and key.lower() == target_lower:
            return True, key, val
    return False, None, None


def _is_strict_false(value: Any) -> bool:
    return (value is False) or (isinstance(value, str) and value == "false")


def _format_path(path: tuple[str, ...]) -> str:
    return ".".join(path) if path else "<root>"


def _audit_string(
    filename: str,
    value: str,
    path: tuple[str, ...],
    *,
    is_pr_gate: bool,
    allow_secrets: bool,
    is_key: bool,
    forbidden_tokens: tuple[str, ...],
    errors: list[str],
) -> None:
    lower = value.lower()
    loc = _format_path(path)
    is_env_value = (not is_key) and len(path) >= 2 and path[-2].lower() == "env"
    for token in forbidden_tokens:
        if token.lower() in lower:
            errors.append(f"{filename} contains forbidden token {token!r}")
    for expr in _iter_gha_expressions(value):
        if SECRETS_WORD_RE.search(expr):
            if not (allow_secrets and is_env_value and RELEASE_SECRET_EXPR_RE.fullmatch(expr)):
                errors.append(f"{filename} references secrets in GitHub expression at {loc}")
        if is_pr_gate and PR_GATE_UNTRUSTED_EXPR_WORD_RE.search(expr):
            errors.append(f"{filename} references untrusted pull_request field in GitHub expression at {loc}")
    if is_pr_gate:
        if "actions/checkout" in lower:
            errors.append("pr-contributor-gate.yml must not use actions/checkout or external actions")
        for untrusted in PR_GATE_UNTRUSTED_SUBSTRINGS:
            if untrusted in lower:
                errors.append(f"{filename} references untrusted pull_request context {untrusted!r}")


def _audit_ast_tree(
    filename: str,
    node: Any,
    path: tuple[str, ...],
    *,
    is_pr_gate: bool,
    allow_secrets: bool,
    forbidden_tokens: tuple[str, ...],
    errors: list[str],
) -> None:
    if isinstance(node, dict):
        seen_keys: dict[str, str] = {}
        for key, val in node.items():
            if not isinstance(key, str):
                errors.append(f"{filename} contains non-string YAML mapping key {key!r} at {_format_path(path)}")
                continue
            key_lower = key.lower()
            child_path = (*path, key)
            if key_lower in seen_keys:
                errors.append(
                    f"{filename} defines duplicate YAML mapping key {key!r} at {_format_path(path)} "
                    f"(conflicts with {seen_keys[key_lower]!r})"
                )
            else:
                seen_keys[key_lower] = key
            if path and key_lower == "permissions":
                errors.append(
                    f"{filename} defines nested job-level permissions at {_format_path(child_path)} "
                    "(only top-level permissions are allowed)"
                )
            if key_lower == "secrets":
                errors.append(f"{filename} defines forbidden 'secrets' mapping key at {_format_path(child_path)}")
            _audit_string(
                filename,
                key,
                child_path,
                is_pr_gate=is_pr_gate,
                allow_secrets=allow_secrets,
                is_key=True,
                forbidden_tokens=forbidden_tokens,
                errors=errors,
            )
            if key_lower == "if" and isinstance(val, str):
                if SECRETS_WORD_RE.search(val):
                    errors.append(f"{filename} references secrets in 'if' expression at {_format_path(child_path)}")
                if is_pr_gate and PR_GATE_UNTRUSTED_EXPR_WORD_RE.search(val):
                    errors.append(
                        f"{filename} references untrusted pull_request field in 'if' expression "
                        f"at {_format_path(child_path)}"
                    )
            _audit_ast_tree(
                filename,
                val,
                child_path,
                is_pr_gate=is_pr_gate,
                allow_secrets=allow_secrets,
                forbidden_tokens=forbidden_tokens,
                errors=errors,
            )
        return
    if isinstance(node, list):
        for idx, item in enumerate(node):
            _audit_ast_tree(
                filename,
                item,
                (*path, f"[{idx}]"),
                is_pr_gate=is_pr_gate,
                allow_secrets=allow_secrets,
                forbidden_tokens=forbidden_tokens,
                errors=errors,
            )
        return
    if isinstance(node, str):
        _audit_string(
            filename,
            node,
            path,
            is_pr_gate=is_pr_gate,
            allow_secrets=allow_secrets,
            is_key=False,
            forbidden_tokens=forbidden_tokens,
            errors=errors,
        )
        return
    if node is None or isinstance(node, (bool, int, float)):
        return
    errors.append(f"{filename} contains unexpected AST node type {type(node).__name__} at {_format_path(path)}")


def _check_defaults_run(filename: str, scope: str, defaults_obj: Any, errors: list[str]) -> None:
    if not isinstance(defaults_obj, dict):
        errors.append(f"{filename} {scope} defaults must be a mapping")
        return
    has_run, _, run_defaults = _ci_lookup(defaults_obj, "run")
    if not has_run:
        return
    if not isinstance(run_defaults, dict):
        errors.append(f"{filename} {scope} defaults.run must be a mapping")
        return
    for opt_key in ("shell", "working-directory"):
        has_opt, orig_key, opt_val = _ci_lookup(run_defaults, opt_key)
        if not has_opt:
            continue
        if not isinstance(opt_val, str) or not opt_val.strip():
            errors.append(f"{filename} {scope} defaults.run.{orig_key} must be a non-empty string")
        elif "${{" in opt_val:
            errors.append(
                f"{filename} {scope} interpolates GitHub expression inside defaults.run.{orig_key}"
            )


def validate_workflow_document(
    filename: str,
    doc: Any,
    *,
    allowed_runners: Iterable[str] = ALLOWED_HOSTED_RUNNERS,
    forbidden_tokens: Iterable[str] = FORBIDDEN_WORKFLOW_TOKENS,
) -> list[str]:
    if not isinstance(doc, dict) or not doc:
        return [f"{filename} root YAML document must be a non-empty mapping"]

    errors: list[str] = []
    is_pr_gate = filename == PR_GATE_FILENAME
    is_release = filename == RELEASE_FILENAME
    allowed_runner_set = (
        ALLOWED_RELEASE_RUNNERS
        if is_release and allowed_runners is ALLOWED_HOSTED_RUNNERS
        else frozenset(allowed_runners)
    )
    forbidden_tuple = (
        FORBIDDEN_RELEASE_TOKENS
        if is_release and forbidden_tokens is FORBIDDEN_WORKFLOW_TOKENS
        else tuple(forbidden_tokens)
    )

    _audit_ast_tree(
        filename,
        doc,
        (),
        is_pr_gate=is_pr_gate,
        allow_secrets=is_release,
        forbidden_tokens=forbidden_tuple,
        errors=errors,
    )

    has_perms, perms_key, perms_val = _ci_lookup(doc, "permissions")
    if not has_perms or not isinstance(perms_val, dict) or not perms_val:
        errors.append(f"{filename} missing explicit top-level permissions map")
    elif is_release:
        if perms_key != "permissions" or perms_val not in EXPECTED_PERMISSIONS_RELEASE_ALLOWED:
            errors.append(f"{filename} has unexpected permissions ({perms_key!r}: {perms_val!r})")
    else:
        expected_perms = EXPECTED_PERMISSIONS_PR_GATE if is_pr_gate else EXPECTED_PERMISSIONS_CI
        if perms_key != "permissions" or perms_val != expected_perms:
            errors.append(f"{filename} has unexpected permissions ({perms_key!r}: {perms_val!r})")

    has_on, _, on_val = _ci_lookup(doc, "on")
    if not has_on or on_val is None:
        errors.append(f"{filename} missing top-level 'on' trigger configuration")
    elif is_pr_gate:
        valid_gate_trigger = False
        if isinstance(on_val, dict) and len(on_val) == 1:
            only_key, only_val = next(iter(on_val.items()))
            if isinstance(only_key, str) and only_key.lower() == "pull_request_target" and isinstance(only_val, dict):
                has_types, _, types_val = _ci_lookup(only_val, "types")
                if (
                    has_types and len(only_val) == 1
                    and isinstance(types_val, list) and len(types_val) == 3
                    and all(isinstance(t, str) for t in types_val)
                    and {t.lower() for t in types_val} == {"opened", "reopened", "synchronize"}
                ):
                    valid_gate_trigger = True
        if not valid_gate_trigger:
            errors.append(
                "pr-contributor-gate.yml must trigger exclusively on pull_request_target "
                "with types [opened, reopened, synchronize]"
            )
    elif is_release:
        if on_val != RELEASE_EVENTS:
            errors.append(f"{filename} must trigger exclusively on v* tag pushes and manual dispatch")
            if isinstance(on_val, dict):
                for trig in on_val.keys() - RELEASE_EVENTS.keys():
                    errors.append(f"{filename} uses disallowed release trigger {trig!r}")
    else:
        if on_val != CI_EVENTS:
            errors.append(f"{filename} must run on pull requests, main pushes and manual dispatch")
            if isinstance(on_val, dict):
                for trig in on_val.keys() - CI_EVENTS.keys():
                    errors.append(f"{filename} uses disallowed CI trigger {trig!r}")

    has_defaults, _, defaults_val = _ci_lookup(doc, "defaults")
    if has_defaults:
        _check_defaults_run(filename, "top-level", defaults_val, errors)

    has_jobs, _, jobs_val = _ci_lookup(doc, "jobs")
    if not has_jobs or not isinstance(jobs_val, dict) or not jobs_val:
        errors.append(f"{filename} defines no jobs")
        return list(dict.fromkeys(errors))

    disallowed_job_keys = RELEASE_DISALLOWED_JOB_KEYS if is_release else DISALLOWED_JOB_KEYS
    allowed_actions = RELEASE_ACTIONS if is_release else CI_ACTIONS

    for job_id, job_obj in jobs_val.items():
        if not isinstance(job_obj, dict):
            errors.append(f"{filename} job {job_id!r} must be a mapping")
            continue

        has_job_uses, _, job_uses_val = _ci_lookup(job_obj, "uses")
        if has_job_uses:
            errors.append(f"{filename} job {job_id!r} uses disallowed reusable workflow ({job_uses_val!r})")

        for bad_key in disallowed_job_keys:
            has_bad, orig_key, _ = _ci_lookup(job_obj, bad_key)
            if has_bad:
                errors.append(f"{filename} job {job_id!r} defines disallowed key {orig_key!r}")

        if is_release:
            has_env, orig_env, env_val = _ci_lookup(job_obj, "environment")
            if not has_env or orig_env != "environment" or env_val != RELEASE_ENVIRONMENT:
                errors.append(
                    f"{filename} job {job_id!r} must specify environment: {RELEASE_ENVIRONMENT!r}"
                )

        has_job_defaults, _, job_defaults_val = _ci_lookup(job_obj, "defaults")
        if has_job_defaults:
            _check_defaults_run(filename, f"job {job_id!r}", job_defaults_val, errors)

        has_runs_on, _, runs_on_val = _ci_lookup(job_obj, "runs-on")
        if not has_runs_on:
            errors.append(f"{filename} job {job_id!r} missing required runs-on target")
        elif isinstance(runs_on_val, str):
            if runs_on_val not in allowed_runner_set:
                errors.append(f"{filename} job {job_id!r} uses disallowed runner {runs_on_val!r}")
        elif isinstance(runs_on_val, list) and runs_on_val:
            for runner in runs_on_val:
                if not isinstance(runner, str) or runner not in allowed_runner_set:
                    errors.append(f"{filename} job {job_id!r} uses disallowed runner {runner!r}")
        else:
            errors.append(
                f"{filename} job {job_id!r} runs-on must be an allowlisted hosted runner label "
                f"or list of labels (got {runs_on_val!r})"
            )

        has_steps, _, steps_val = _ci_lookup(job_obj, "steps")
        if not has_steps or not isinstance(steps_val, list) or not steps_val:
            errors.append(f"{filename} job {job_id!r} must define a non-empty steps list")
            continue

        for step_idx, step in enumerate(steps_val, 1):
            if not isinstance(step, dict):
                errors.append(f"{filename} job {job_id!r} step {step_idx} must be a mapping")
                continue

            has_uses, _, uses_val = _ci_lookup(step, "uses")
            has_run, _, run_val = _ci_lookup(step, "run")
            if has_uses and has_run:
                errors.append(f"{filename} job {job_id!r} step {step_idx} must not define both 'uses' and 'run'")
            elif not has_uses and not has_run:
                errors.append(f"{filename} job {job_id!r} step {step_idx} must define either 'uses' or 'run'")

            if has_uses:
                if is_pr_gate:
                    errors.append("pr-contributor-gate.yml must not use actions/checkout or external actions")
                if not isinstance(uses_val, str) or not SHA_PINNED_USES_RE.fullmatch(uses_val):
                    errors.append(f"{filename} job {job_id!r} step {step_idx} action not 40-hex SHA pinned: {uses_val}")
                else:
                    action_ref = uses_val.split("@", 1)[0]
                    if action_ref not in allowed_actions:
                        errors.append(f"{filename} action is outside the public action list")
                    if action_ref == "actions/upload-artifact":
                        if is_release:
                            with_val = step.get("with")
                            retention = with_val.get("retention-days") if isinstance(with_val, dict) else None
                            if (
                                not isinstance(with_val, dict)
                                or with_val.get("if-no-files-found") != "error"
                                or not isinstance(retention, int)
                                or isinstance(retention, bool)
                                or not (1 <= retention <= 7)
                            ):
                                errors.append(f"{filename} unexpected release artifact upload")
                        elif (
                            job_id != "preview" or step.get("if") != PREVIEW_CONDITION
                            or step.get("with") != PREVIEW_UPLOAD
                        ):
                            errors.append(f"{filename} unexpected preview upload")
                    if "/.github/workflows/" in uses_val.lower() or any(
                        seg in ("", ".", "..") for seg in action_ref.split("/")
                    ):
                        errors.append(
                            f"{filename} job {job_id!r} step {step_idx} action path is disallowed: {uses_val}"
                        )
                if isinstance(uses_val, str) and uses_val.lower().startswith(("actions/checkout@", "actions/checkout/")):
                    has_with, _, with_val = _ci_lookup(step, "with")
                    pc_ok = False
                    if has_with and isinstance(with_val, dict):
                        has_pc, _, pc_val = _ci_lookup(with_val, "persist-credentials")
                        pc_ok = has_pc and _is_strict_false(pc_val)
                    if not pc_ok:
                        errors.append(
                            f"{filename} job {job_id!r} step {step_idx} "
                            "actions/checkout must set persist-credentials: false"
                        )

            if has_run:
                if not isinstance(run_val, str) or not run_val.strip():
                    errors.append(f"{filename} job {job_id!r} step {step_idx} 'run' must be a non-empty string")
                elif "${{" in run_val:
                    errors.append(
                        f"{filename} job {job_id!r} step {step_idx} interpolates GitHub expression inside run:"
                    )

            for opt_key in ("shell", "working-directory"):
                has_opt, orig_opt, opt_val = _ci_lookup(step, opt_key)
                if not has_opt:
                    continue
                if not isinstance(opt_val, str) or not opt_val.strip():
                    errors.append(
                        f"{filename} job {job_id!r} step {step_idx} {orig_opt!r} must be a non-empty string"
                    )
                elif "${{" in opt_val:
                    errors.append(
                        f"{filename} job {job_id!r} step {step_idx} interpolates GitHub expression inside {orig_opt!r}"
                    )

    return list(dict.fromkeys(errors))


def validate_workflow_text(
    filename: str,
    text: str,
    *,
    allowed_runners: Iterable[str] = ALLOWED_HOSTED_RUNNERS,
    forbidden_tokens: Iterable[str] = FORBIDDEN_WORKFLOW_TOKENS,
) -> list[str]:
    errors: list[str] = []
    is_release = filename == RELEASE_FILENAME
    forbidden_tuple = (
        FORBIDDEN_RELEASE_TOKENS
        if is_release and forbidden_tokens is FORBIDDEN_WORKFLOW_TOKENS
        else tuple(forbidden_tokens)
    )
    lower_text = text.lower()

    for token in forbidden_tuple:
        if token.lower() in lower_text:
            errors.append(f"{filename} contains forbidden token {token!r}")
    if filename == PR_GATE_FILENAME:
        if "actions/checkout" in lower_text:
            errors.append("pr-contributor-gate.yml must not use actions/checkout or external actions")
        for untrusted in PR_GATE_UNTRUSTED_SUBSTRINGS:
            if untrusted in lower_text:
                errors.append(f"{filename} references untrusted pull_request context {untrusted!r}")

    try:
        doc = parse_strict_workflow_yaml(text)
    except WorkflowYamlError as exc:
        errors.append(f"{filename}:{exc.line_no} invalid or unsupported workflow YAML: {exc.message}")
        return list(dict.fromkeys(errors))

    errors.extend(
        validate_workflow_document(
            filename,
            doc,
            allowed_runners=allowed_runners,
            forbidden_tokens=forbidden_tokens,
        )
    )
    return list(dict.fromkeys(errors))
