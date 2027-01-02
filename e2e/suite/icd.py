from __future__ import annotations

import re
from dataclasses import dataclass
from typing import TYPE_CHECKING, Callable, Literal

if TYPE_CHECKING:
    from .client import SuiteContext

ICD_VERSION = "2.0.0"

SLICE_IDS: tuple[str, ...] = (
    "S01",
    "S02",
    "S03",
    "S04",
    "S05",
    "S06",
    "S07",
    "S08",
)

SLICE_MODULES: dict[str, str] = {
    "S01": "e2e.suite.slices.s01_auth_identity_policies",
    "S02": "e2e.suite.slices.s02_logins_credentials_env",
    "S03": "e2e.suite.slices.s03_sandbox_lifecycle_isolation",
    "S04": "e2e.suite.slices.s04_core_api_relay_previews",
    "S05": "e2e.suite.slices.s05_automations_loops_outbox",
    "S06": "e2e.suite.slices.s06_stdb_sync_state_machines",
    "S07": "e2e.suite.slices.s07_acp_machines_gate_teleport",
    "S08": "e2e.suite.slices.s08_self_update_templates_infra",
}

SLICE_FILES: dict[str, str] = {
    "S01": "e2e/suite/slices/s01_auth_identity_policies.py",
    "S02": "e2e/suite/slices/s02_logins_credentials_env.py",
    "S03": "e2e/suite/slices/s03_sandbox_lifecycle_isolation.py",
    "S04": "e2e/suite/slices/s04_core_api_relay_previews.py",
    "S05": "e2e/suite/slices/s05_automations_loops_outbox.py",
    "S06": "e2e/suite/slices/s06_stdb_sync_state_machines.py",
    "S07": "e2e/suite/slices/s07_acp_machines_gate_teleport.py",
    "S08": "e2e/suite/slices/s08_self_update_templates_infra.py",
}

ScenarioKind = Literal["normal", "adversarial"]
FeatureStatus = Literal["implemented", "planned"]
ExecTarget = Literal[
    "bridge_http",
    "lxd_server",
    "core_loopback",
    "gui_plugin",
    "appliance",
]
ScenarioOutcome = Literal["PASS", "FAIL", "XFAIL_PLANNED", "SKIPPED"]

VALID_KINDS: frozenset[str] = frozenset({"normal", "adversarial"})
VALID_FEATURE_STATUSES: frozenset[str] = frozenset({"implemented", "planned"})
VALID_TARGETS: frozenset[str] = frozenset(
    {"bridge_http", "lxd_server", "core_loopback", "gui_plugin", "appliance"}
)
SCENARIO_ID_RE = re.compile(r"^(S0[1-8])-(N|A)-([0-9]{2,3})$")


class OracleFailure(AssertionError):
    pass


class PlannedGap(AssertionError):
    pass


class PreconditionSkip(Exception):
    pass


def expect(cond: bool, msg: str) -> None:
    if not cond:
        raise OracleFailure(msg)


@dataclass(frozen=True)
class ScenarioSpec:
    id: str
    slice_id: str
    title: str
    kind: ScenarioKind
    feature_status: FeatureStatus
    targets: tuple[ExecTarget, ...]
    inventory_refs: tuple[str, ...]
    oracle: str
    fn: Callable[[SuiteContext], None]
    destructive: bool = False
    requires_server_exec: bool = False
    requires_gui: bool = False
    timeout_s: float = 120.0


@dataclass(frozen=True)
class SliceManifest:
    slice_id: str
    name: str
    owner_file: str
    domain: str
    scenarios: tuple[ScenarioSpec, ...]


@dataclass(frozen=True)
class ScenarioResult:
    id: str
    slice_id: str
    title: str
    kind: ScenarioKind
    feature_status: FeatureStatus
    outcome: ScenarioOutcome
    duration_s: float
    detail: str
    inventory_refs: tuple[str, ...]


def validate_manifest(manifest: SliceManifest, expected_slice_id: str) -> list[str]:
    errors: list[str] = []
    if not isinstance(manifest, SliceManifest):
        return [f"{expected_slice_id}: get_manifest() did not return SliceManifest"]
    if manifest.slice_id != expected_slice_id:
        errors.append(
            f"{expected_slice_id}: manifest.slice_id={manifest.slice_id!r} != {expected_slice_id!r}"
        )
    expected_file = SLICE_FILES.get(expected_slice_id)
    if manifest.owner_file != expected_file:
        errors.append(
            f"{expected_slice_id}: owner_file={manifest.owner_file!r} != {expected_file!r}"
        )
    if not manifest.name.strip():
        errors.append(f"{expected_slice_id}: empty manifest.name")
    if not manifest.domain.strip():
        errors.append(f"{expected_slice_id}: empty manifest.domain")
    if not isinstance(manifest.scenarios, tuple) or len(manifest.scenarios) == 0:
        errors.append(f"{expected_slice_id}: manifest.scenarios must be a non-empty tuple")
        return errors

    seen_ids: set[str] = set()
    kinds_seen: set[str] = set()
    for spec in manifest.scenarios:
        if not isinstance(spec, ScenarioSpec):
            errors.append(f"{expected_slice_id}: non-ScenarioSpec item {spec!r}")
            continue
        m = SCENARIO_ID_RE.match(spec.id)
        if not m:
            errors.append(
                f"{expected_slice_id}: invalid scenario id {spec.id!r} (expected S0X-N-NN or S0X-A-NN)"
            )
        else:
            id_slice, id_kind_code, _ = m.groups()
            if id_slice != expected_slice_id:
                errors.append(
                    f"{expected_slice_id}: scenario {spec.id} slice prefix {id_slice} != {expected_slice_id}"
                )
            expected_kind = "normal" if id_kind_code == "N" else "adversarial"
            if spec.kind != expected_kind:
                errors.append(
                    f"{expected_slice_id}: scenario {spec.id} kind={spec.kind!r} mismatches id code {id_kind_code}"
                )
        if spec.id in seen_ids:
            errors.append(f"{expected_slice_id}: duplicate scenario id {spec.id}")
        seen_ids.add(spec.id)
        if spec.slice_id != expected_slice_id:
            errors.append(
                f"{expected_slice_id}: scenario {spec.id} slice_id={spec.slice_id!r} != {expected_slice_id!r}"
            )
        if not spec.title.strip():
            errors.append(f"{expected_slice_id}: scenario {spec.id} has empty title")
        if spec.kind not in VALID_KINDS:
            errors.append(f"{expected_slice_id}: scenario {spec.id} invalid kind {spec.kind!r}")
        else:
            kinds_seen.add(spec.kind)
        if spec.feature_status not in VALID_FEATURE_STATUSES:
            errors.append(
                f"{expected_slice_id}: scenario {spec.id} invalid feature_status {spec.feature_status!r}"
            )
        if not isinstance(spec.targets, tuple) or not spec.targets:
            errors.append(f"{expected_slice_id}: scenario {spec.id} targets must be non-empty tuple")
        else:
            bad_targets = [t for t in spec.targets if t not in VALID_TARGETS]
            if bad_targets:
                errors.append(
                    f"{expected_slice_id}: scenario {spec.id} invalid targets {bad_targets!r}"
                )
        if not isinstance(spec.inventory_refs, tuple) or not spec.inventory_refs:
            errors.append(
                f"{expected_slice_id}: scenario {spec.id} inventory_refs must be non-empty tuple"
            )
        if not spec.oracle.strip():
            errors.append(f"{expected_slice_id}: scenario {spec.id} has empty oracle")
        if not callable(spec.fn):
            errors.append(f"{expected_slice_id}: scenario {spec.id} fn is not callable")
        if spec.timeout_s <= 0:
            errors.append(f"{expected_slice_id}: scenario {spec.id} timeout_s must be > 0")

    if "normal" not in kinds_seen:
        errors.append(f"{expected_slice_id}: slice must include at least one 'normal' scenario")
    if "adversarial" not in kinds_seen:
        errors.append(
            f"{expected_slice_id}: slice must include at least one 'adversarial' scenario"
        )
    return errors
