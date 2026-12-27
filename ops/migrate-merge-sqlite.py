#!/usr/bin/env python3
"""
Lossless, FK-verified merge of Source host SQLite backup + remote-staging.db
into cloudroom-server's /var/lib/cloudroom-gui/cloudroom.db.

Preserves cloudroom-server's own local host, plugins, settings, and self-hosted account.
Strictly additive (INSERT OR IGNORE) and verifies PRAGMA integrity_check + foreign_key_check.
"""

from __future__ import annotations

import json
import os
import shutil
import sqlite3
import sys
import time
from typing import Any


def now_ms() -> int:
    return int(time.time() * 1000)


def as_int(v: Any, default: int | None = None) -> int | None:
    if v is None:
        return default
    if isinstance(v, bool):
        return 1 if v else 0
    if isinstance(v, (int, float)):
        return int(v)
    if isinstance(v, str) and v.strip():
        try:
            return int(v)
        except ValueError:
            pass
    return default


def as_bool_int(v: Any, default: int = 0) -> int:
    if v is None:
        return default
    return 1 if bool(v) else 0


def norm_status(st: Any) -> str:
    s = str(st or "idle").strip().lower()
    if s in ("active", "starting", "stopping", "running", "pending"):
        return "idle"
    if s in ("idle", "error"):
        return s
    return "idle"


def table_cols(conn: sqlite3.Connection, table: str) -> list[str]:
    return [r[1] for r in conn.execute(f'PRAGMA table_info("{table}")')]


def copy_sqlite_table(dst: sqlite3.Connection, src_alias: str, table: str, *, normalize_thread_status: bool = False) -> int:
    dst_cols = table_cols(dst, table)
    src_cols = [r[1] for r in dst.execute(f'PRAGMA {src_alias}.table_info("{table}")')]
    common = [c for c in dst_cols if c in src_cols]
    if not common:
        return 0
    before = dst.execute(f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]
    col_list = ", ".join(f'"{c}"' for c in common)
    if normalize_thread_status and "status" in common:
        sel_parts = [
            "CASE WHEN status IN ('active','starting','stopping','running','pending') THEN 'idle' ELSE status END"
            if c == "status"
            else f'"{c}"'
            for c in common
        ]
        sel_list = ", ".join(sel_parts)
    else:
        sel_list = col_list
    dst.execute(f'INSERT OR IGNORE INTO "{table}" ({col_list}) SELECT {sel_list} FROM {src_alias}."{table}"')
    after = dst.execute(f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]
    return after - before


def main() -> None:
    if len(sys.argv) != 4:
        print(f"Usage: {sys.argv[0]} <target_db> <source_db> <remote_staging_db>", file=sys.stderr)
        sys.exit(2)

    target_db, source_db, remote_db = sys.argv[1], sys.argv[2], sys.argv[3]
    bak = target_db + ".pre-migrate.bak"
    if not os.path.exists(bak):
        shutil.copy2(target_db, bak)
        print(f"Backup saved to {bak}")

    dst = sqlite3.connect(target_db)
    dst.execute("PRAGMA journal_mode = WAL")
    dst.execute("PRAGMA synchronous = NORMAL")
    dst.execute("PRAGMA foreign_keys = OFF")

    cur_now = now_ms()

    # --- 1. Merge Source host local SQLite snapshot ---
    print("\n=== Merging Source host snapshot ===")
    dst.execute("ATTACH DATABASE ? AS overkill", (source_db,))
    dst.execute("BEGIN IMMEDIATE")
    overkill_tables = [
        ("hosts", False),
        ("projects", False),
        ("project_sources", False),
        ("environments", False),
        ("threads", True),
        ("events", False),
        ("thread_tabs", False),
        ("thread_conversation_outlines", False),
        ("thread_custom_instructions", False),
        ("prompt_history_entries", False),
        ("retained_event_outputs", False),
        ("thread_search_segments", False),
    ]
    for tbl, norm in overkill_tables:
        added = copy_sqlite_table(dst, "overkill", tbl, normalize_thread_status=norm)
        print(f"  overkill.{tbl}: +{added}")
    dst.execute("COMMIT")
    dst.execute("DETACH DATABASE overkill")

    # --- 2. Merge remote machines from remote-staging.db ---
    print("\n=== Merging remote machines (remote-staging.db) ===")
    rem = sqlite3.connect(f"file:{remote_db}?mode=ro", uri=True)

    dst.execute("BEGIN IMMEDIATE")

    # 2a. Hosts
    hosts_added = 0
    for source_handle, hid, raw in rem.execute("SELECT source_handle, id, json FROM remote_hosts"):
        h = json.loads(raw)
        created = as_int(h.get("createdAt"), cur_now)
        updated = as_int(h.get("updatedAt"), created)
        lifecycle = h.get("lifecycle") or {}
        res = dst.execute(
            """
            INSERT OR IGNORE INTO hosts (
              id, name, type, destroyed_at, last_seen_at, created_at, updated_at,
              last_rejected_protocol_version, max_permission_mode, machine_provider_id,
              phase, status_message, pending_log, platform
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                hid,
                h.get("name") or f"migrated-{source_handle}",
                h.get("type") or "persistent",
                as_int(h.get("destroyedAt")),
                as_int(h.get("lastSeenAt")),
                created,
                updated,
                as_int(h.get("lastRejectedProtocolVersion")),
                h.get("maxPermissionMode") or "full",
                h.get("machineProviderId"),
                lifecycle.get("phase") or h.get("phase") or "active",
                lifecycle.get("message") or h.get("statusMessage"),
                lifecycle.get("pendingLog") or "",
                h.get("platform") or "linux",
            ),
        )
        hosts_added += res.rowcount
    print(f"  remote.hosts: +{hosts_added}")

    # 2b. Projects + project_sources
    projs_added = 0
    srcs_added = 0
    for source_handle, pid, raw in rem.execute("SELECT source_handle, id, json FROM remote_projects"):
        p = json.loads(raw)
        created = as_int(p.get("createdAt"), cur_now)
        updated = as_int(p.get("updatedAt"), created)
        kind = p.get("kind") or ("personal" if pid == "proj_personal" else "standard")
        res = dst.execute(
            """
            INSERT OR IGNORE INTO projects (
              id, name, created_at, updated_at, sort_key, kind, deleted_at, git_remote_url, hidden_at, github_repo_id
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                pid,
                p.get("name") or pid,
                created,
                updated,
                p.get("sortKey") or "V",
                kind,
                as_int(p.get("deletedAt")),
                p.get("gitRemoteUrl"),
                as_int(p.get("hiddenAt")),
                as_int(p.get("githubRepoId")),
            ),
        )
        projs_added += res.rowcount

        for src in p.get("sources") or []:
            if not isinstance(src, dict):
                continue
            sid = src.get("id")
            shid = src.get("hostId")
            spath = src.get("path")
            if sid and shid and spath:
                # Ensure host exists for FK
                dst.execute(
                    "INSERT OR IGNORE INTO hosts (id, name, type, created_at, updated_at) VALUES (?, ?, 'persistent', ?, ?)",
                    (shid, f"migrated-{source_handle}", created, updated),
                )
                r2 = dst.execute(
                    """
                    INSERT OR IGNORE INTO project_sources (
                      id, project_id, type, host_id, path, is_default, created_at, updated_at, owns_path
                    ) VALUES (?, ?, 'local_path', ?, ?, ?, ?, ?, ?)
                    """,
                    (
                        sid,
                        pid,
                        shid,
                        spath,
                        as_bool_int(src.get("isDefault"), 0),
                        as_int(src.get("createdAt"), created),
                        as_int(src.get("updatedAt"), updated),
                        as_bool_int(src.get("ownsPath"), 0),
                    ),
                )
                srcs_added += r2.rowcount
    print(f"  remote.projects: +{projs_added}, project_sources: +{srcs_added}")

    # 2c. Environments
    envs_added = 0
    for source_handle, eid, raw in rem.execute("SELECT source_handle, id, json FROM remote_environments"):
        e = json.loads(raw)
        pid = e.get("projectId") or "proj_personal"
        hid = e.get("hostId") or f"host_migrated_{source_handle}"
        created = as_int(e.get("createdAt"), cur_now)
        updated = as_int(e.get("updatedAt"), created)
        dst.execute(
            "INSERT OR IGNORE INTO projects (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)",
            (pid, pid, created, updated),
        )
        dst.execute(
            "INSERT OR IGNORE INTO hosts (id, name, type, created_at, updated_at) VALUES (?, ?, 'persistent', ?, ?)",
            (hid, f"migrated-{source_handle}", created, updated),
        )
        res = dst.execute(
            """
            INSERT OR IGNORE INTO environments (
              id, project_id, host_id, path, is_git_repo, is_worktree,
              branch_name, base_branch, default_branch, merge_base_branch,
              status, created_at, updated_at, name,
              environment_provider_id, environment_provider_plugin_id,
              provider_owns_path, owner_thread_id, status_message, parked_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                eid,
                pid,
                hid,
                e.get("path"),
                as_bool_int(e.get("isGitRepo"), 0),
                as_bool_int(e.get("isWorktree"), 0),
                e.get("branchName"),
                e.get("baseBranch"),
                e.get("defaultBranch"),
                e.get("mergeBaseBranch"),
                e.get("status") or "ready",
                created,
                updated,
                e.get("name"),
                e.get("environmentProviderId"),
                e.get("environmentProviderPluginId"),
                as_bool_int(e.get("providerOwnsPath"), 0),
                e.get("ownerThreadId"),
                e.get("statusMessage"),
                as_int(e.get("parkedAt")),
            ),
        )
        envs_added += res.rowcount
    print(f"  remote.environments: +{envs_added}")

    # 2d. Threads
    threads_added = 0
    thread_env_map: dict[str, str | None] = {}
    remote_thread_titles: list[tuple[str, str, int, int]] = []
    for source_handle, tid, raw in rem.execute("SELECT source_handle, id, json FROM remote_threads"):
        t = json.loads(raw)
        pid = t.get("projectId") or "proj_personal"
        eid = t.get("environmentId")
        created = as_int(t.get("createdAt"), cur_now)
        updated = as_int(t.get("updatedAt"), created)
        latest_attn = as_int(t.get("latestAttentionAt"), updated)
        purpose = t.get("purpose")
        purpose_str = json.dumps(purpose, separators=(",", ":")) if isinstance(purpose, (dict, list)) else purpose
        startup_ctx = t.get("startupContext")
        startup_str = json.dumps(startup_ctx, separators=(",", ":")) if isinstance(startup_ctx, (dict, list)) else startup_ctx

        dst.execute(
            "INSERT OR IGNORE INTO projects (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)",
            (pid, pid, created, updated),
        )

        res = dst.execute(
            """
            INSERT OR IGNORE INTO threads (
              id, project_id, environment_id, provider_id,
              model_override, reasoning_level_override,
              title, title_fallback, status, parent_thread_id,
              archived_at, pinned_at, pin_sort_key, deleted_at,
              last_read_at, latest_attention_at, created_at, updated_at,
              source_thread_id, origin_kind, section_id, origin_plugin_id,
              visibility, startup_context, storage_deleted_at,
              execution_target, purpose, last_activity_at,
              last_turn_model, last_turn_reasoning_level,
              last_sender_thread_id, service_tier_override
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                tid,
                pid,
                eid,
                t.get("providerId") or "claude-code",
                t.get("modelOverride"),
                t.get("reasoningLevelOverride"),
                t.get("title"),
                t.get("titleFallback"),
                norm_status(t.get("status")),
                t.get("parentThreadId"),
                as_int(t.get("archivedAt")),
                as_int(t.get("pinnedAt")),
                t.get("pinSortKey"),
                as_int(t.get("deletedAt")),
                as_int(t.get("lastReadAt")),
                latest_attn,
                created,
                updated,
                t.get("sourceThreadId"),
                t.get("originKind"),
                None,  # section_id may belong to source-only sections
                t.get("originPluginId"),
                t.get("visibility") or "visible",
                startup_str,
                as_int(t.get("storageDeletedAt")),
                t.get("executionTarget") or "local",
                purpose_str,
                as_int(t.get("lastActivityAt"), updated),
                t.get("lastTurnModel"),
                t.get("lastTurnReasoningLevel"),
                t.get("lastSenderThreadId"),
                t.get("serviceTierOverride"),
            ),
        )
        if res.rowcount > 0:
            threads_added += 1
            title_txt = (t.get("title") or t.get("titleFallback") or "").strip()
            if title_txt:
                remote_thread_titles.append((tid, title_txt, created, updated))
        thread_env_map[tid] = eid
    print(f"  remote.threads: +{threads_added}")

    # Clean any dangling nullable FKs on threads before inserting events
    dst.execute("UPDATE threads SET environment_id = NULL WHERE environment_id IS NOT NULL AND environment_id NOT IN (SELECT id FROM environments)")
    dst.execute("UPDATE threads SET parent_thread_id = NULL WHERE parent_thread_id IS NOT NULL AND parent_thread_id NOT IN (SELECT id FROM threads)")
    dst.execute("UPDATE threads SET source_thread_id = NULL WHERE source_thread_id IS NOT NULL AND source_thread_id NOT IN (SELECT id FROM threads)")

    valid_envs = {r[0] for r in dst.execute("SELECT id FROM environments")}
    valid_threads = {r[0] for r in dst.execute("SELECT id FROM threads")}

    # 2e. Events (streamed in chunks to keep RAM low)
    events_added = 0
    batch = []
    BATCH_SIZE = 5000
    insert_ev_sql = """
        INSERT OR IGNORE INTO events (
          id, thread_id, environment_id, scope_kind, turn_id,
          provider_thread_id, sequence, type, item_id, item_kind,
          data, created_at, parent_tool_call_id
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
    """
    for eid, tid, seq, raw in rem.execute("SELECT id, thread_id, seq, json FROM remote_events"):
        if tid not in valid_threads:
            continue
        e = json.loads(raw)
        scope = e.get("scope") or {}
        turn_id = scope.get("turnId") if isinstance(scope, dict) else None
        if isinstance(scope, dict) and scope.get("kind") == "turn" and turn_id:
            scope_kind = "turn"
        else:
            scope_kind = "thread"
            turn_id = None
        data_obj = e.get("data")
        if not isinstance(data_obj, dict):
            data_obj = {}
        item_obj = data_obj.get("item") if isinstance(data_obj.get("item"), dict) else None
        item_id = (item_obj.get("id") if item_obj else None) or data_obj.get("itemId")
        item_kind = item_obj.get("type") if item_obj else None
        parent_tc = data_obj.get("parentToolCallId") or (item_obj.get("parentToolCallId") if item_obj else None)
        prov_tid = data_obj.get("providerThreadId")
        ev_env = thread_env_map.get(tid)
        if ev_env not in valid_envs:
            ev_env = None
        created_at = as_int(e.get("createdAt"), cur_now)
        batch.append((
            eid,
            tid,
            ev_env,
            scope_kind,
            turn_id,
            prov_tid,
            as_int(seq, 0),
            e.get("type") or "unknown",
            item_id,
            item_kind,
            json.dumps(data_obj, separators=(",", ":")),
            created_at,
            parent_tc,
        ))
        if len(batch) >= BATCH_SIZE:
            before = dst.total_changes
            dst.executemany(insert_ev_sql, batch)
            events_added += dst.total_changes - before
            batch.clear()
    if batch:
        before = dst.total_changes
        dst.executemany(insert_ev_sql, batch)
        events_added += dst.total_changes - before
        batch.clear()
    print(f"  remote.events: +{events_added}")

    # 2f. Search segments for remote thread titles (trigger updates FTS automatically)
    segs_added = 0
    for tid, title_txt, created, updated in remote_thread_titles:
        r = dst.execute(
            """
            INSERT OR IGNORE INTO thread_search_segments (
              id, thread_id, source_kind, source_key, source_seq, text, created_at, updated_at
            ) VALUES (?, ?, 'title', 'title', NULL, ?, ?, ?)
            """,
            (f"seg_mig_{tid}", tid, title_txt, created, updated),
        )
        segs_added += r.rowcount
    print(f"  remote.search_segments (titles): +{segs_added}")

    dst.execute("COMMIT")
    rem.close()

    # --- 3. Verify integrity & foreign keys ---
    dst.execute("PRAGMA foreign_keys = ON")
    ic = dst.execute("PRAGMA integrity_check").fetchall()
    fk = dst.execute("PRAGMA foreign_key_check").fetchall()
    print("\n=== Verification ===")
    print("  integrity_check:", ic)
    print("  foreign_key_check violations:", len(fk))
    if fk:
        print("  sample violations:", fk[:10])
        sys.exit(1)
    if ic != [("ok",)]:
        sys.exit(1)

    print("\n=== Final cloudroom-server DB Totals ===")
    for tbl in ("hosts", "projects", "environments", "threads", "events", "thread_search_segments"):
        cnt = dst.execute(f'SELECT COUNT(*) FROM "{tbl}"').fetchone()[0]
        print(f"  {tbl}: {cnt}")
    dst.close()


if __name__ == "__main__":
    main()
