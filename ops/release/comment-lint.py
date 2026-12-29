#!/usr/bin/env python3
from __future__ import annotations

import argparse
import io
import json
import pathlib
import sys
import tokenize
from dataclasses import dataclass

RATCHET_FILE = pathlib.Path(".comment-ratchet.json")
SKIP_DIRS = {".git", "target", "node_modules", "patches", "isnad"}
EXTS = {".rs", ".ts", ".mjs", ".js", ".py", ".sh", ".yml", ".yaml", ".j2", ".service", ".path"}


@dataclass(frozen=True)
class CommentSpan:
    start_line: int
    end_line: int
    text: str


def lex_rust_comments(text: str) -> list[CommentSpan]:
    spans: list[CommentSpan] = []
    n = len(text)
    i = 0
    line = 1
    while i < n:
        ch = text[i]
        if ch in ("r", "b", "c"):
            j = i + 1
            if ch == "b" and j < n and text[j] == "r":
                j += 1
            elif ch in ("b", "c") and j < n and text[j] == '"':
                i = j + 1
                while i < n:
                    if text[i] == "\\":
                        if i + 1 < n and text[i + 1] == "\n":
                            line += 1
                        i += 2
                        continue
                    if text[i] == "\n":
                        line += 1
                    if text[i] == '"':
                        i += 1
                        break
                    i += 1
                continue
            if ch == "r" or (ch == "b" and j == i + 2):
                hashes = 0
                while j < n and text[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and text[j] == '"':
                    end_seq = '"' + "#" * hashes
                    end = text.find(end_seq, j + 1)
                    if end == -1:
                        break
                    line += text[i : end + len(end_seq)].count("\n")
                    i = end + len(end_seq)
                    continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    if i + 1 < n and text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "'":
            k = i + 1
            if k < n and text[k] == "\\":
                k += 2
                while k < n and text[k] not in ("'", "\n") and k - i < 16:
                    k += 1
                if k < n and text[k] == "'":
                    i = k + 1
                    continue
            elif k + 1 < n and text[k + 1] == "'" and text[k] != "\n":
                i = k + 2
                continue
            i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            end = text.find("\n", i)
            if end == -1:
                end = n
            spans.append(CommentSpan(line, line, text[i:end]))
            i = end
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            start_line = line
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if text[j] == "/" and j + 1 < n and text[j + 1] == "*":
                    depth += 1
                    j += 2
                elif text[j] == "*" and j + 1 < n and text[j + 1] == "/":
                    depth -= 1
                    j += 2
                else:
                    if text[j] == "\n":
                        line += 1
                    j += 1
            spans.append(CommentSpan(start_line, line, text[i:j]))
            i = j
            continue
        if ch == "\n":
            line += 1
        i += 1
    return spans


def lex_js_comments(text: str) -> list[CommentSpan]:
    spans: list[CommentSpan] = []
    n = len(text)
    i = 0
    line = 1
    prev_sig = ""
    while i < n:
        ch = text[i]
        if ch in ('"', "'", "`"):
            quote = ch
            i += 1
            while i < n:
                if text[i] == "\\":
                    if i + 1 < n and text[i + 1] == "\n":
                        line += 1
                    i += 2
                    continue
                if text[i] == "\n":
                    line += 1
                if text[i] == quote:
                    i += 1
                    break
                i += 1
            prev_sig = quote
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            end = text.find("\n", i)
            if end == -1:
                end = n
            spans.append(CommentSpan(line, line, text[i:end]))
            i = end
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            start_line = line
            end = text.find("*/", i + 2)
            j = n if end == -1 else end + 2
            line += text[i:j].count("\n")
            spans.append(CommentSpan(start_line, line, text[i:j]))
            i = j
            continue
        if ch == "/" and prev_sig in ("", "(", "[", "{", ",", "=", ":", ";", "!", "?", "&", "|", "\n"):
            j = i + 1
            in_class = False
            found = False
            while j < n and text[j] != "\n":
                if text[j] == "\\":
                    j += 2
                    continue
                if text[j] == "[":
                    in_class = True
                elif text[j] == "]":
                    in_class = False
                elif text[j] == "/" and not in_class:
                    j += 1
                    while j < n and text[j].isalpha():
                        j += 1
                    found = True
                    break
                j += 1
            if found:
                i = j
                prev_sig = "/"
                continue
        if ch == "\n":
            line += 1
            prev_sig = "\n"
        elif not ch.isspace():
            prev_sig = ch
        i += 1
    return spans


def lex_python_comments(text: str) -> list[CommentSpan]:
    spans: list[CommentSpan] = []
    for tok in tokenize.generate_tokens(io.StringIO(text).readline):
        if tok.type == tokenize.COMMENT:
            if tok.start[0] == 1 and tok.string.startswith("#!"):
                continue
            spans.append(CommentSpan(tok.start[0], tok.end[0], tok.string))
    return spans


def find_hash_comment_start(line: str) -> int | None:
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and not in_single:
            escaped = True
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
            continue
        if ch == '"' and not in_single:
            in_double = not in_double
            continue
        if ch == "#" and not in_single and not in_double:
            if idx == 0 or line[idx - 1].isspace():
                return idx
    return None


def lex_hash_comments(text: str) -> list[CommentSpan]:
    spans: list[CommentSpan] = []
    for line_no, line in enumerate(text.splitlines(), 1):
        if line_no == 1 and line.startswith("#!"):
            continue
        pos = find_hash_comment_start(line)
        if pos is not None:
            spans.append(CommentSpan(line_no, line_no, line[pos:]))
    return spans


def scan_file(path: pathlib.Path) -> list[CommentSpan]:
    text = path.read_text(encoding="utf-8", errors="replace")
    if not text.endswith("\n"):
        text += "\n"
    suffix = path.suffix
    if suffix == ".rs":
        return lex_rust_comments(text)
    if suffix in {".ts", ".mjs", ".js"}:
        return lex_js_comments(text)
    if suffix == ".py":
        return lex_python_comments(text)
    return lex_hash_comments(text)


def count_comment_lines(spans: list[CommentSpan]) -> int:
    lines: set[int] = set()
    for span in spans:
        lines.update(range(span.start_line, span.end_line + 1))
    return len(lines)


def iter_target_files(root: pathlib.Path, paths: list[str]) -> list[pathlib.Path]:
    if paths:
        out: list[pathlib.Path] = []
        for raw in paths:
            p = (root / raw).resolve()
            if p.is_file() and p.suffix in EXTS:
                out.append(p.relative_to(root.resolve()))
            elif p.is_dir():
                for child in sorted(p.rglob("*")):
                    if child.is_file() and child.suffix in EXTS:
                        rel = child.relative_to(root.resolve())
                        if not any(part in SKIP_DIRS for part in rel.parts):
                            out.append(rel)
        return sorted(set(out))
    result: list[pathlib.Path] = []
    for child in sorted(root.rglob("*")):
        if not child.is_file():
            continue
        rel = child.relative_to(root)
        if any(part in SKIP_DIRS for part in rel.parts):
            continue
        if child.suffix in EXTS:
            result.append(rel)
    return result


def load_ratchet(path: pathlib.Path) -> dict[str, object]:
    if not path.exists():
        return {"max_total_comment_lines": 0, "files": {}}
    return json.loads(path.read_text(encoding="utf-8"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="comment-lint")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--update", action="store_true")
    mode.add_argument("--report", action="store_true")
    parser.add_argument("--strict-ratchet", action="store_true")
    parser.add_argument("--ratchet-file", default=str(RATCHET_FILE))
    parser.add_argument("paths", nargs="*")
    args = parser.parse_args(argv)

    root = pathlib.Path(".").resolve()
    ratchet_path = root / args.ratchet_file
    files = iter_target_files(root, args.paths)

    counts: dict[str, int] = {}
    all_spans: dict[str, list[CommentSpan]] = {}
    for rel in files:
        spans = scan_file(root / rel)
        n_lines = count_comment_lines(spans)
        if n_lines > 0:
            key = rel.as_posix()
            counts[key] = n_lines
            all_spans[key] = spans

    total = sum(counts.values())

    if args.report:
        for key, spans in sorted(all_spans.items()):
            print(f"=== {key} ({counts[key]} lines) ===")
            for span in spans:
                first_line = span.text.splitlines()[0] if span.text else ""
                print(f"  L{span.start_line}-L{span.end_line}: {first_line}")
        print(f"\nTotal comment lines: {total} across {len(counts)} files")
        return 0

    if args.update:
        if ratchet_path.exists():
            prev = load_ratchet(ratchet_path)
            prev_files = prev.get("files", {})
            if isinstance(prev_files, dict):
                increases = [
                    (k, v, int(prev_files.get(k, 0)))
                    for k, v in counts.items()
                    if v > int(prev_files.get(k, 0))
                ]
                if increases:
                    for k, cur, ceil in increases:
                        print(f"refusing to raise ratchet for {k}: {cur} > {ceil}", file=sys.stderr)
                    return 1
        doc = {
            "max_total_comment_lines": total,
            "files": dict(sorted(counts.items())),
        }
        ratchet_path.write_text(json.dumps(doc, indent=2) + "\n", encoding="utf-8")
        print(f"Updated {ratchet_path.name}: max_total_comment_lines={total}, files={len(counts)}")
        return 0

    ratchet = load_ratchet(ratchet_path)
    max_total = int(ratchet.get("max_total_comment_lines", 0))
    file_caps = ratchet.get("files", {})
    if not isinstance(file_caps, dict):
        print(f"Invalid ratchet file: {ratchet_path}", file=sys.stderr)
        return 2

    errors: list[str] = []
    ratchet_downs: list[str] = []

    for key, cur in sorted(counts.items()):
        cap = int(file_caps.get(key, 0))
        if cur > cap:
            errors.append(f"{key}: {cur} comment lines exceeds ratchet limit {cap}")
        elif cur < cap:
            ratchet_downs.append(f"{key}: {cur} < {cap}")

    for key, raw_cap in sorted(file_caps.items()):
        cap = int(raw_cap)
        if key not in counts and cap > 0:
            ratchet_downs.append(f"{key}: 0 < {cap}")

    if total > max_total:
        errors.append(f"total comment lines {total} exceeds ratchet limit {max_total}")

    if errors:
        for msg in errors:
            print(f"comment-lint ERROR: {msg}", file=sys.stderr)
        print("Delete comments or run /delete-comment (move decisions to isnad/entries/, file issues for excuses).", file=sys.stderr)
        return 1

    if ratchet_downs:
        if args.strict_ratchet:
            for msg in ratchet_downs:
                print(f"comment-lint RATCHET: {msg}", file=sys.stderr)
            print("Run `python3 ops/release/comment-lint.py --update` to lower .comment-ratchet.json.", file=sys.stderr)
            return 1
        print(f"comment-lint: {len(ratchet_downs)} file(s) below ratchet; run `python3 ops/release/comment-lint.py --update` to tighten.")

    print(f"comment-lint OK: {total}/{max_total} comment lines across {len(files)} files.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
