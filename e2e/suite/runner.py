#!/usr/bin/env python3
from __future__ import annotations

import argparse
import ast
import importlib
import json
import pathlib
import sys
import time
import traceback
from dataclasses import asdict
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from e2e.suite.client import SuiteContext
from e2e.suite.icd import (
    ICD_VERSION,
    SLICE_FILES,
    SLICE_IDS,
    SLICE_MODULES,
    PlannedGap,
    PreconditionSkip,
    ScenarioOutcome,
    ScenarioResult,
    ScenarioSpec,
    SliceManifest,
    validate_manifest,
)

BANNED_IMPORTS: frozenset[str] = frozenset(
    {"unittest", "pytest", "mock", "responses", "httpretty", "respx", "fakeredis"}
)


def scan_banned_imports(file_path: pathlib.Path) -> list[str]:
    tree = ast.parse(file_path.read_text(encoding="utf-8"), filename=str(file_path))
    found: list[str] = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                root = alias.name.split(".")[0]
                if root in BANNED_IMPORTS:
                    found.append(f"banned import {alias.name!r} at L{node.lineno}")
        elif isinstance(node, ast.ImportFrom) and node.module:
            root = node.module.split(".")[0]
            if root in BANNED_IMPORTS:
                found.append(f"banned import-from {node.module!r} at L{node.lineno}")
    return found


def load_slices(
    selected: list[str],
    *,
    allow_missing: bool = False,
) -> tuple[list[SliceManifest], list[str]]:
    manifests: list[SliceManifest] = []
    errors: list[str] = []
    for sid in selected:
        mod_name = SLICE_MODULES[sid]
        rel_file = SLICE_FILES[sid]
        abs_file = REPO_ROOT / rel_file
        if not abs_file.is_file():
            if allow_missing:
                continue
            errors.append(f"{sid}: missing slice file {rel_file}")
            continue
        errors.extend(f"{sid}: {e}" for e in scan_banned_imports(abs_file))
        try:
            mod = importlib.import_module(mod_name)
        except Exception as err:
            errors.append(f"{sid}: failed importing {mod_name}: {err}")
            continue
        getter = getattr(mod, "get_manifest", None)
        if not callable(getter):
            errors.append(f"{sid}: missing callable get_manifest() in {mod_name}")
            continue
        try:
            manifest = getter()
        except Exception as err:
            errors.append(f"{sid}: get_manifest() raised {type(err).__name__}: {err}")
            continue
        val_errors = validate_manifest(manifest, sid)
        errors.extend(val_errors)
        if not val_errors:
            manifests.append(manifest)
    return manifests, errors


def filter_scenarios(
    manifests: list[SliceManifest],
    *,
    mode: str,
    kind: str,
    include_ids: set[str] | None = None,
) -> list[ScenarioSpec]:
    out: list[ScenarioSpec] = []
    for manifest in manifests:
        for spec in manifest.scenarios:
            if mode == "shipped" and spec.feature_status != "implemented":
                continue
            if mode == "planned" and spec.feature_status != "planned":
                continue
            if kind != "all" and spec.kind != kind:
                continue
            if include_ids and spec.id not in include_ids:
                continue
            out.append(spec)
    return out


def parse_slice_arg(raw: str | None) -> list[str]:
    if not raw:
        return list(SLICE_IDS)
    items = [part.strip().upper() for part in raw.split(",") if part.strip()]
    bad = [x for x in items if x not in SLICE_MODULES]
    if bad:
        raise SystemExit(f"Unknown slice id(s): {', '.join(bad)}. Valid: {', '.join(SLICE_IDS)}")
    return items


def run_suite(
    specs: list[ScenarioSpec],
    ctx: SuiteContext,
    *,
    strict_planned: bool,
    fail_fast: bool,
) -> list[ScenarioResult]:
    results: list[ScenarioResult] = []
    has_server_exec = bool(ctx.server_ct or ctx.core_ssh_target)
    gui_available: bool | None = None

    for idx, spec in enumerate(specs, 1):
        t0 = time.monotonic()
        print(
            f"[{idx}/{len(specs)}] {spec.id} ({spec.kind}/{spec.feature_status}) {spec.title}",
            flush=True,
        )
        outcome: ScenarioOutcome = "PASS"
        detail = "ok"
        try:
            if spec.requires_server_exec and not has_server_exec:
                raise PreconditionSkip("server execution channel unavailable")
            if spec.requires_gui:
                if gui_available is None:
                    gui_available = ctx.has_gui_service()
                if not gui_available:
                    raise PreconditionSkip("cloudroom-gui.service inactive or unreachable")
            spec.fn(ctx)
        except PreconditionSkip as skip_err:
            outcome = "SKIPPED"
            detail = str(skip_err)
        except PlannedGap as gap_err:
            outcome = "FAIL" if strict_planned else "XFAIL_PLANNED"
            detail = str(gap_err)
        except AssertionError as assert_err:
            if spec.feature_status == "planned" and not strict_planned:
                outcome = "XFAIL_PLANNED"
            else:
                outcome = "FAIL"
            detail = str(assert_err)
        except Exception as err:
            if spec.feature_status == "planned" and not strict_planned:
                outcome = "XFAIL_PLANNED"
                detail = f"{type(err).__name__}: {err}"
            else:
                outcome = "FAIL"
                detail = f"{type(err).__name__}: {err}\n{traceback.format_exc()}"
        finally:
            cleanup_errors = ctx.run_cleanups()
            if cleanup_errors and outcome == "PASS":
                outcome = "FAIL"
                detail = "cleanup failed: " + "; ".join(cleanup_errors)
            elif cleanup_errors:
                detail = f"{detail} | cleanup: {'; '.join(cleanup_errors)}"

        dt = round(time.monotonic() - t0, 3)
        print(f"    -> {outcome} ({dt:.2f}s) {detail.splitlines()[0]}", flush=True)
        results.append(
            ScenarioResult(
                id=spec.id,
                slice_id=spec.slice_id,
                title=spec.title,
                kind=spec.kind,
                feature_status=spec.feature_status,
                outcome=outcome,
                duration_s=dt,
                detail=detail,
                inventory_refs=spec.inventory_refs,
            )
        )
        if fail_fast and outcome == "FAIL":
            break
    return results


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="cloudroom-e2e-suite")
    parser.add_argument("--slice", dest="slices", help="Comma-separated slice IDs (S01..S08)")
    parser.add_argument(
        "--mode",
        choices=("shipped", "planned", "all"),
        default="all",
        help="Filter by feature_status",
    )
    parser.add_argument(
        "--kind",
        choices=("normal", "adversarial", "all"),
        default="all",
        help="Filter by normal or adversarial scenarios",
    )
    parser.add_argument("--id", dest="ids", help="Comma-separated scenario IDs")
    parser.add_argument("--verify-icd", action="store_true", help="Validate manifests against ICD")
    parser.add_argument("--allow-missing", action="store_true", help="Skip unbuilt slice files")
    parser.add_argument("--list", action="store_true", help="List matching scenarios")
    parser.add_argument("--strict-planned", action="store_true", help="Fail exit code on planned gaps")
    parser.add_argument("--fail-fast", action="store_true", help="Stop on first failure")
    parser.add_argument("--json-report", help="Write structured JSON report to path")
    args = parser.parse_args(argv)

    selected_slices = parse_slice_arg(args.slices)
    manifests, errors = load_slices(selected_slices, allow_missing=args.allow_missing)

    if args.verify_icd:
        summary: dict[str, Any] = {
            "icdVersion": ICD_VERSION,
            "slicesChecked": selected_slices,
            "slicesValid": len(manifests),
            "errorCount": len(errors),
            "errors": errors,
            "counts": {},
        }
        totals = {"total": 0, "normal": 0, "adversarial": 0, "implemented": 0, "planned": 0}
        for m in manifests:
            sc = {
                "total": len(m.scenarios),
                "normal": sum(1 for s in m.scenarios if s.kind == "normal"),
                "adversarial": sum(1 for s in m.scenarios if s.kind == "adversarial"),
                "implemented": sum(1 for s in m.scenarios if s.feature_status == "implemented"),
                "planned": sum(1 for s in m.scenarios if s.feature_status == "planned"),
            }
            summary["counts"][m.slice_id] = sc
            for k in totals:
                totals[k] += sc[k]
        summary["totals"] = totals
        print(json.dumps(summary, indent=2))
        return 0 if not errors else 1

    if errors:
        for err in errors:
            print(f"ICD ERROR: {err}", file=sys.stderr)
        return 2

    include_ids = (
        {x.strip() for x in args.ids.split(",") if x.strip()} if args.ids else None
    )
    specs = filter_scenarios(manifests, mode=args.mode, kind=args.kind, include_ids=include_ids)

    if args.list:
        for spec in specs:
            refs = ",".join(spec.inventory_refs)
            print(
                f"{spec.id}\t{spec.kind:11s}\t{spec.feature_status:11s}\t{spec.title}\t[{refs}]"
            )
        print(f"Total: {len(specs)} scenarios")
        return 0

    ctx = SuiteContext.from_env()
    results = run_suite(
        specs,
        ctx,
        strict_planned=args.strict_planned,
        fail_fast=args.fail_fast,
    )
    counts = {
        "PASS": sum(1 for r in results if r.outcome == "PASS"),
        "FAIL": sum(1 for r in results if r.outcome == "FAIL"),
        "XFAIL_PLANNED": sum(1 for r in results if r.outcome == "XFAIL_PLANNED"),
        "SKIPPED": sum(1 for r in results if r.outcome == "SKIPPED"),
    }
    by_slice: dict[str, dict[str, int]] = {}
    for m in manifests:
        sr = [r for r in results if r.slice_id == m.slice_id]
        by_slice[m.slice_id] = {
            "total": len(sr),
            "PASS": sum(1 for r in sr if r.outcome == "PASS"),
            "FAIL": sum(1 for r in sr if r.outcome == "FAIL"),
            "XFAIL_PLANNED": sum(1 for r in sr if r.outcome == "XFAIL_PLANNED"),
            "SKIPPED": sum(1 for r in sr if r.outcome == "SKIPPED"),
        }
    report = {
        "icdVersion": ICD_VERSION,
        "mode": args.mode,
        "kind": args.kind,
        "strictPlanned": args.strict_planned,
        "runId": ctx.run_id,
        "counts": counts,
        "bySlice": by_slice,
        "failures": [asdict(r) for r in results if r.outcome == "FAIL"],
        "plannedGaps": [asdict(r) for r in results if r.outcome == "XFAIL_PLANNED"],
        "results": [asdict(r) for r in results],
    }
    if args.json_report:
        pathlib.Path(args.json_report).write_text(
            json.dumps(report, indent=2) + "\n", encoding="utf-8"
        )

    print(
        f"\nSUITE SUMMARY: PASS={counts['PASS']} FAIL={counts['FAIL']} "
        f"XFAIL_PLANNED={counts['XFAIL_PLANNED']} SKIPPED={counts['SKIPPED']}",
        flush=True,
    )
    return 0 if counts["FAIL"] == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
