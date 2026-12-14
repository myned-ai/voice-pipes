"""Measures of Rust source text: code lines, functions, nesting, parameters.

There is no parser here. Comments and string contents are blanked first, so
that braces, `fn` and attributes found afterwards are real code; function
extents are then found by matching braces. The numbers are meant for a
report, and each is checked against the workspace's own `syn`-based
function-length rule in the tests.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

# One pass over the text: whichever of these starts first wins, so a `//`
# inside a string is a string and a quote inside a comment is a comment.
_TRIVIA = re.compile(
    r"""
    (?P<line>//[^\n]*)
  | (?P<block>/\*.*?\*/)
  | (?P<raw>\bb?r(?P<hashes>\#*)".*?"(?P=hashes))
  | (?P<str>"(?:\\.|[^"\\])*")
  | (?P<chr>'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])')
    """,
    re.VERBOSE | re.DOTALL,
)

_FN = re.compile(
    r"^(?P<indent>[ \t]*)"
    r"(?:pub(?:\([^)]*\))?\s+)?"
    r"(?:(?:const|async|unsafe|default)\s+)*"
    r'(?:extern\s+(?:"[^"]*"\s+)?)?'
    r"fn\s+(?P<name>\w+)"
)
_ATTR = re.compile(r"^\s*#!?\[")
_TEST_ATTR = re.compile(r"#\[(?:\w+::)*(?:test|rstest|proptest)\b|::test\b")
_CFG_TEST = re.compile(r"#\[cfg\((?:all\()?test\b")
_MOD_OPEN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")
_PANICKY = re.compile(r"\.(?:unwrap|expect)\s*\(")


def _blank(text: str) -> str:
    """`text` with everything but its newlines turned into spaces."""
    return "".join(c if c == "\n" else " " for c in text)


def mask(text: str) -> str:
    """`text` with comments and string contents blanked, line for line.

    The result has the same length and the same line breaks, so a position
    in it is a position in the source.
    """

    def replace(m: re.Match[str]) -> str:
        s = m.group(0)
        if m.lastgroup in ("line", "block"):
            return _blank(s)
        if m.lastgroup == "raw":
            open_len = s.index('"') + 1  # prefix, hashes, quote
            close_len = 1 + len(m.group("hashes"))
            return s[:open_len] + _blank(s[open_len:-close_len]) + s[-close_len:]
        return s[0] + _blank(s[1:-1]) + s[-1]

    return _TRIVIA.sub(replace, text)


@dataclass
class Function:
    """One `fn` with a body."""

    name: str
    line: int  # 1-based line of the `fn` keyword
    body_start: int  # line of the opening brace
    end_line: int  # line of the closing brace
    code_lines: int  # code lines from the opening to the closing brace
    nesting: int  # deepest block inside the body; 0 is a flat body
    params: int  # parameters, not counting `self`
    is_test: bool  # test code: a test, or a helper inside test-only code
    test_attr: bool = False  # carries `#[test]` or a test macro of its own
    body: str = ""  # the masked body, braces included


@dataclass
class FileMeasure:
    """What one source file measures."""

    lines: int
    code_lines: int
    functions: list[Function] = field(default_factory=list)
    panicky: list[int] = field(default_factory=list)  # lines of unwrap/expect outside tests


def _matching_brace(masked: str, open_at: int) -> int | None:
    depth = 0
    for i in range(open_at, len(masked)):
        c = masked[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
    return None


def _signature_end(masked: str, start: int) -> tuple[int, str] | None:
    """Where the signature starting at `start` ends: the offset, and `{` or `;`."""
    depth = 0
    for i in range(start, len(masked)):
        c = masked[i]
        if c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif depth == 0 and c in "{;":
            return i, c
    return None


def _split_top_level(text: str) -> list[str]:
    parts, depth, current = [], 0, []
    i = 0
    while i < len(text):
        c = text[i]
        if text.startswith("->", i):  # not a closing angle bracket
            current.append("->")
            i += 2
            continue
        if c in "([{<":
            depth += 1
        elif c in ")]}>":
            depth -= 1
        if c == "," and depth == 0:
            parts.append("".join(current))
            current = []
        else:
            current.append(c)
        i += 1
    parts.append("".join(current))
    return [p.strip() for p in parts if p.strip()]


_SELF = re.compile(r"^(?:&\s*(?:'\w+\s+)?)?(?:mut\s+)?self\b")


def count_params(signature: str) -> int:
    """Parameters in a masked signature (`fn name<...>(...)`), without `self`."""
    angle = 0
    i = 0
    while i < len(signature):
        if signature.startswith("->", i):
            i += 2
            continue
        c = signature[i]
        if c == "<":
            angle += 1
        elif c == ">":
            angle -= 1
        elif c == "(" and angle == 0:
            break
        i += 1
    else:
        return 0
    depth = 0
    for j in range(i, len(signature)):
        if signature[j] == "(":
            depth += 1
        elif signature[j] == ")":
            depth -= 1
            if depth == 0:
                params = _split_top_level(signature[i + 1 : j])
                return sum(1 for p in params if not _SELF.match(p))
    return 0


def _max_nesting(body: str) -> int:
    depth = deepest = 0
    for c in body:
        if c == "{":
            depth += 1
            deepest = max(deepest, depth)
        elif c == "}":
            depth -= 1
    return max(deepest - 1, 0)  # the body's own braces are level 0


def _test_ranges(masked: str, line_starts: list[int], lines: list[str]) -> list[tuple[int, int]]:
    """Offsets of inline `#[cfg(test)] mod x { ... }` bodies."""
    ranges = []
    for n, line in enumerate(lines):
        if not _CFG_TEST.search(line):
            continue
        k = n + 1
        while k < len(lines) and (_ATTR.match(lines[k]) or not lines[k].strip()):
            k += 1
        if k < len(lines) and _MOD_OPEN.match(lines[k]):
            open_at = masked.index("{", line_starts[k])
            close_at = _matching_brace(masked, open_at)
            if close_at is not None:
                ranges.append((open_at, close_at))
    return ranges


def measure(text: str, whole_file_is_test: bool = False) -> FileMeasure:
    """Measure one Rust source file."""
    masked = mask(text)
    lines = masked.split("\n")
    line_starts = [0]
    for line in lines[:-1]:
        line_starts.append(line_starts[-1] + len(line) + 1)

    def line_of(offset: int) -> int:
        lo, hi = 0, len(line_starts) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if line_starts[mid] <= offset:
                lo = mid
            else:
                hi = mid - 1
        return lo + 1

    is_code = [bool(line.strip()) for line in lines]
    tests = _test_ranges(masked, line_starts, lines)

    def in_tests(offset: int) -> bool:
        return whole_file_is_test or any(a <= offset <= b for a, b in tests)

    result = FileMeasure(
        lines=text.count("\n") + (0 if text.endswith("\n") or not text else 1),
        code_lines=sum(is_code),
    )

    for n, line in enumerate(lines):
        m = _FN.match(line)
        if not m:
            continue
        start = line_starts[n] + m.start("name")
        end = _signature_end(masked, start)
        if end is None or end[1] == ";":
            continue  # a declaration without a body
        open_at = end[0]
        close_at = _matching_brace(masked, open_at)
        if close_at is None:
            continue
        first, last = line_of(open_at), line_of(close_at)
        k = n - 1
        has_test_attr = False
        while k >= 0 and (_ATTR.match(lines[k]) or not lines[k].strip()):
            has_test_attr = has_test_attr or bool(_TEST_ATTR.search(lines[k]))
            k -= 1
        result.functions.append(
            Function(
                name=m.group("name"),
                line=n + 1,
                body_start=first,
                end_line=last,
                code_lines=sum(is_code[first - 1 : last]),
                nesting=_max_nesting(masked[open_at : close_at + 1]),
                params=count_params(masked[start:open_at]),
                is_test=has_test_attr or in_tests(start),
                test_attr=has_test_attr,
                body=masked[open_at : close_at + 1],
            )
        )

    if not whole_file_is_test:
        for n, line in enumerate(lines):
            if _PANICKY.search(line) and not in_tests(line_starts[n]):
                result.panicky.append(n + 1)
        test_fns = [(f.line, f.end_line) for f in result.functions if f.is_test]
        result.panicky = [
            n for n in result.panicky if not any(a <= n <= b for a, b in test_fns)
        ]
    return result
