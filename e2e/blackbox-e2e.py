#!/usr/bin/env python3
from __future__ import annotations

import json
import sys
import time
from typing import Any

from e2e_client import passed, run_step
from scenarios.auth_settings import step_health_and_auth, step_settings_and_policies
from scenarios.cli_modes import delete_thread, verify_persistence, verify_template_wake
from scenarios.core_relay import (
    step_core_protocol_and_relay,
    step_p0_parity_callbacks_wakes_and_access,
)
from scenarios.loops_and_consolidation import (
    step_native_stdb_scheduled_loop,
    step_phase2a_consolidation_and_state_machines,
)
from scenarios.machines import step_general_acp_sandbox_machine_and_gate
from scenarios.sandbox_lifecycle import step_real_lxd_lifecycle


def main() -> None:
    run_id = str(int(time.time()))
    state: dict[str, Any] = {
        "run_id": run_id,
        "parent_session": f"cr_e2e_parent_{run_id}",
        "child_session_1": f"cr_e2e_child1_{run_id}",
        "child_session_2": f"cr_e2e_child2_{run_id}",
    }

    run_step("Health, LXD backend, BootstrapAuthPolicy & DesktopPrincipal", lambda: step_health_and_auth(state))
    run_step("Secrets, ThreadAccessLevel lattice & AutoDeletePolicy", lambda: step_settings_and_policies(state))
    run_step("Real LXD Sandbox Lifecycle (Template/Reuse/Stop/Resume/Archive/Delete + action-graph.sh)", lambda: step_real_lxd_lifecycle(state))
    run_step("Core API (History Gzip + 412 Dedup + Session Continue + Real Woken-Core Relay + 410)", lambda: step_core_protocol_and_relay(state))
    run_step("Real SpacetimeDB Native ScheduleAt Loop Autonomous Tick + Outbox Wake", lambda: step_native_stdb_scheduled_loop(state))
    run_step("Phase-2A SQLite Consolidation + Real SpacetimeDB WASM State-Machine Enforcement", lambda: step_phase2a_consolidation_and_state_machines(state))
    run_step("General ACP Sandbox Machine Lifecycle & Fail-Closed Machine Gate", lambda: step_general_acp_sandbox_machine_and_gate(state))
    run_step("P0 Parity (Core Projects/Threads/Chat/Usage, Desktop Records, Wake/Cron Runs & ThreadAccessLevel)", lambda: step_p0_parity_callbacks_wakes_and_access(state))

    with open("/tmp/e2e_state.json", "w", encoding="utf-8") as f:
        json.dump(state, f)

    print(f"\nALL {len(passed)} BLACKBOX E2E SCENARIOS PASSED.", flush=True)


if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--verify-persistence":
        verify_persistence()
    elif len(sys.argv) > 1 and sys.argv[1] == "--verify-template-wake":
        verify_template_wake(sys.argv[2], sys.argv[3])
    elif len(sys.argv) > 1 and sys.argv[1] == "--delete-thread":
        delete_thread(sys.argv[2])
    else:
        main()
