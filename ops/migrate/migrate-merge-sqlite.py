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
from graphlib import CycleError, TopologicalSorter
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

def table_cols(conn: sqlite3.Connection, table: str, schema: str = "main") -> list[str]:
    return [r[1] for r in conn.execute(f'PRAGMA {schema}.table_info("{table}")')]

def common_columns(dst: sqlite3.Connection, table: str, source_table: str) -> list[str]:
    src_cols = set(table_cols(dst, source_table, "overkill"))
    return [c for c in table_cols(dst, table) if c in src_cols]

def copy_sqlite_table(dst: sqlite3.Connection, table: str, source_table: str | None = None) -> int:
    source_table = source_table or table
    common = common_columns(dst, table, source_table)
    if not common:
        return 0
    col_list = ", ".join(f'"{c}"' for c in common)
    return dst.execute(
        f'INSERT OR IGNORE INTO main."{table}" ({col_list}) '
        f'SELECT {col_list} FROM overkill."{source_table}"'
    ).rowcount

def merge_sections(dst: sqlite3.Connection, rem: sqlite3.Connection, cur_now: int) -> dict[str, str]:
    section_tables = ("thread_sections", "sections")
    target_table = next((t for t in section_tables if table_cols(dst, t)), None)
    if target_table is None:
        return {}
    source_table = next((t for t in section_tables if table_cols(dst, t, "overkill")), None)
    names_by_source_id = {}
    if source_table is not None:
        added = copy_sqlite_table(dst, target_table, source_table)
        names_by_source_id.update(dst.execute(f'SELECT id, name FROM overkill."{source_table}"'))
        print(f"  overkill.{source_table}: +{added}")

    if table_cols(rem, "remote_sections"):
        added = 0
        for sid, raw in rem.execute("SELECT id, json FROM remote_sections"):
            section = json.loads(raw)
            name = section.get("name")
            created = as_int(section.get("createdAt"), cur_now)
            updated = as_int(section.get("updatedAt"), created)
            added += dst.execute(
                f'INSERT OR IGNORE INTO main."{target_table}" (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)',
                (sid, name, created, updated),
            ).rowcount
            names_by_source_id.setdefault(sid, name)
        print(f"  remote.sections: +{added}")

    names_by_id = dict(dst.execute(f'SELECT id, name FROM main."{target_table}"'))
    ids_by_name = {name: sid for sid, name in names_by_id.items()}
    section_ids = {sid: sid for sid in names_by_id}
    for sid, name in names_by_source_id.items():
        if sid not in section_ids and name in ids_by_name:
            section_ids[sid] = ids_by_name[name]
    return section_ids

def ensure_remote_project(
    dst: sqlite3.Connection, origin: str, pid: str, created: int, updated: int,
) -> None:
    if dst.execute("SELECT 1 FROM main.projects WHERE id = ?", (pid,)).fetchone() is None:
        print(f"  WARN {origin}: orphaned project_id={pid!r}; creating a project placeholder", file=sys.stderr)
        dst.execute(
            "INSERT INTO projects (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)",
            (pid, pid, created, updated),
        )

def order_threads(
    dst: sqlite3.Connection, pending: dict[str, dict[str, Any]], section_ids: dict[str, str],
) -> list[str]:
    projects = {row[0] for row in dst.execute("SELECT id FROM main.projects")}
    environments = {row[0] for row in dst.execute("SELECT id FROM main.environments")}
    existing_threads = {row[0] for row in dst.execute("SELECT id FROM main.threads")}
    known_threads = existing_threads | pending.keys()
    parents = TopologicalSorter()
    orphaned_projects = False

    for tid, thread in pending.items():
        if thread.get("project_id") not in projects:
            print(f"  ERROR thread {tid!r}: orphaned project_id={thread.get('project_id')!r}", file=sys.stderr)
            orphaned_projects = True
        for column, known_ids in (
            ("environment_id", environments),
            ("section_id", section_ids),
            ("parent_thread_id", known_threads),
            ("source_thread_id", known_threads),
        ):
            ref = thread.get(column)
            if ref is not None and ref not in known_ids:
                print(f"  WARN thread {tid!r}: orphaned {column}={ref!r}; clearing reference", file=sys.stderr)
                thread[column] = None
        if thread.get("section_id") is not None:
            thread["section_id"] = section_ids[thread["section_id"]]

        parent = thread.get("parent_thread_id")
        if parent in pending:
            parents.add(tid, parent)
        else:
            parents.add(tid)

    if orphaned_projects:
        sys.exit("Migration aborted because snapshot threads reference missing projects")
    try:
        return list(parents.static_order())
    except CycleError as exc:
        cycle = " -> ".join(exc.args[1])
        sys.exit(f"Migration aborted because parent_thread_id contains a cycle: {cycle}")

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
    dst.execute("PRAGMA foreign_keys = ON")

    cur_now = now_ms()

    print("\n=== Merging Source host snapshot and remote staging ===")
    dst.execute("ATTACH DATABASE ? AS overkill", (source_db,))
    rem = sqlite3.connect(f"file:{remote_db}?mode=ro", uri=True)
    dst.execute("BEGIN IMMEDIATE")
    dst.execute("PRAGMA defer_foreign_keys = ON")
    for tbl in ("hosts", "projects", "project_sources", "environments"):
        added = copy_sqlite_table(dst, tbl)
        print(f"  overkill.{tbl}: +{added}")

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

    envs_added = 0
    for source_handle, eid, raw in rem.execute("SELECT source_handle, id, json FROM remote_environments"):
        e = json.loads(raw)
        pid = e.get("projectId") or "proj_personal"
        hid = e.get("hostId") or f"host_migrated_{source_handle}"
        created = as_int(e.get("createdAt"), cur_now)
        updated = as_int(e.get("updatedAt"), created)
        ensure_remote_project(dst, f"remote environment {eid!r}", pid, created, updated)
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

    section_ids = merge_sections(dst, rem, cur_now)
    thread_env_map = dict(dst.execute("SELECT id, environment_id FROM main.threads"))
    pending: dict[str, dict[str, Any]] = {}
    local_cols = common_columns(dst, "threads", "threads")
    if local_cols:
        col_list = ", ".join(f'"{c}"' for c in local_cols)
        for values in dst.execute(f'SELECT {col_list} FROM overkill.threads'):
            thread = dict(zip(local_cols, values))
            tid = thread["id"]
            if tid in thread_env_map:
                continue
            if thread.get("status") in ("active", "starting", "stopping", "running", "pending"):
                thread["status"] = "idle"
            pending[tid] = thread

    snapshot_ids = set(pending)
    for tid, raw in rem.execute("SELECT id, json FROM remote_threads"):
        if tid in thread_env_map or tid in pending:
            continue
        t = json.loads(raw)
        pid = t.get("projectId") or "proj_personal"
        created = as_int(t.get("createdAt"), cur_now)
        updated = as_int(t.get("updatedAt"), created)
        purpose = t.get("purpose")
        purpose_str = json.dumps(purpose, separators=(",", ":")) if isinstance(purpose, (dict, list)) else purpose
        startup_ctx = t.get("startupContext")
        startup_str = json.dumps(startup_ctx, separators=(",", ":")) if isinstance(startup_ctx, (dict, list)) else startup_ctx

        ensure_remote_project(dst, f"remote thread {tid!r}", pid, created, updated)
        pending[tid] = {
            "id": tid,
            "project_id": pid,
            "environment_id": t.get("environmentId"),
            "provider_id": t.get("providerId") or "claude-code",
            "model_override": t.get("modelOverride"),
            "reasoning_level_override": t.get("reasoningLevelOverride"),
            "title": t.get("title"),
            "title_fallback": t.get("titleFallback"),
            "status": norm_status(t.get("status")),
            "parent_thread_id": t.get("parentThreadId"),
            "archived_at": as_int(t.get("archivedAt")),
            "pinned_at": as_int(t.get("pinnedAt")),
            "pin_sort_key": t.get("pinSortKey"),
            "deleted_at": as_int(t.get("deletedAt")),
            "last_read_at": as_int(t.get("lastReadAt")),
            "latest_attention_at": as_int(t.get("latestAttentionAt"), updated),
            "created_at": created,
            "updated_at": updated,
            "source_thread_id": t.get("sourceThreadId"),
            "origin_kind": t.get("originKind"),
            "section_id": t.get("sectionId"),
            "origin_plugin_id": t.get("originPluginId"),
            "visibility": t.get("visibility") or "visible",
            "startup_context": startup_str,
            "storage_deleted_at": as_int(t.get("storageDeletedAt")),
            "execution_target": t.get("executionTarget") or "local",
            "purpose": purpose_str,
            "last_activity_at": as_int(t.get("lastActivityAt"), updated),
            "last_turn_model": t.get("lastTurnModel"),
            "last_turn_reasoning_level": t.get("lastTurnReasoningLevel"),
            "last_sender_thread_id": t.get("lastSenderThreadId"),
            "service_tier_override": t.get("serviceTierOverride"),
        }

    snapshot_added = 0
    remote_added = 0
    remote_thread_titles: list[tuple[str, str, int, int]] = []
    for tid in order_threads(dst, pending, section_ids):
        thread = pending[tid]
        columns = ", ".join(f'"{c}"' for c in thread)
        placeholders = ", ".join("?" for _ in thread)
        res = dst.execute(
            f"INSERT OR IGNORE INTO main.threads ({columns}) VALUES ({placeholders})",
            tuple(thread.values()),
        )
        if not res.rowcount:
            sys.exit(f"Migration aborted because thread {tid!r} could not be inserted")
        thread_env_map[tid] = thread.get("environment_id")
        if tid in snapshot_ids:
            snapshot_added += 1
        else:
            remote_added += 1
            title_txt = (thread["title"] or thread["title_fallback"] or "").strip()
            if title_txt:
                remote_thread_titles.append((tid, title_txt, thread["created_at"], thread["updated_at"]))
    print(f"  overkill.threads: +{snapshot_added}")
    print(f"  remote.threads: +{remote_added}")

    for tbl in (
        "events",
        "thread_tabs",
        "thread_conversation_outlines",
        "thread_custom_instructions",
        "prompt_history_entries",
        "retained_event_outputs",
        "thread_search_segments",
    ):
        added = copy_sqlite_table(dst, tbl)
        print(f"  overkill.{tbl}: +{added}")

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
        if tid not in thread_env_map:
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
        created_at = as_int(e.get("createdAt"), cur_now)
        batch.append((
            eid,
            tid,
            thread_env_map[tid],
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

    dst.execute("COMMIT")
    dst.execute("DETACH DATABASE overkill")
    rem.close()

    print("\n=== Final cloudroom-server DB Totals ===")
    for tbl in ("hosts", "projects", "environments", "threads", "events", "thread_search_segments"):
        cnt = dst.execute(f'SELECT COUNT(*) FROM "{tbl}"').fetchone()[0]
        print(f"  {tbl}: {cnt}")
    dst.close()

if __name__ == "__main__":
    main()
