---
name: delete-comment
description: Audit and remove code comments across a file, directory, or the whole repo by classifying each as Tautology, Stale, Excuse, or Decision Record, filing issues for excuses, moving decision records into the isnad ADR register, and ratcheting down .comment-ratchet.json.
---

# Delete Comments

Eliminate code comments without losing real architectural decisions or hiding hacky implementations.

## Procedure

1. **Inventory comments in scope:**
   ```bash
   python3 ops/release/comment-lint.py --report [PATH ...]
   ```

2. **Inspect every comment in context and assign exactly one category:**
   - **Tautology** — Repeats what is already visible from the code, types, or function/variable names (including section banners and test step labels).
   - **Stale** — References removed code, superseded paths, old phase labels, or outdated behavior.
   - **Excuse** — Rationalizes a workaround, swallowed error, hacky shell/SQL/protocol shortcut, or suppressed lint warning instead of fixing the implementation.
   - **Decision Record** — Captures a non-obvious architectural invariant, external wire contract, security boundary, or failure-mode rationale that cannot be inferred from the code alone.

3. **Execute the required action for each comment:**
   - **Tautology / Stale:** Delete the comment.
   - **Excuse:** Delete the comment and open a GitHub issue describing the underlying hack, exact file/location, and concrete fix:
     ```bash
     gh issue create --title "<concise fix>" --body "<what the hack is, where it lives, and how to fix it>" --label bug
     ```
   - **Decision Record:** Delete the comment and seal its rationale as an append-only entry in `isnad/entries/` (use `--parents none` for a standalone decision or `--parents <ID>` when refining an existing entry), then update `isnad/index/INDEX.md`:
     ```bash
     python3 isnad/scripts/reglint compose \
       --dir isnad/entries \
       --parents none \
       --source "<file paths>" \
       --matn-file - <<'EOF'
     # <Title>
     ...
     EOF
     ```

4. **Ratchet down the baseline and verify:**
   ```bash
   python3 ops/release/comment-lint.py --update
   python3 ops/release/comment-lint.py --check
   python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human
   ```
   Never raise `.comment-ratchet.json` ceilings.

5. **Report:**
   - Total comments categorized per bucket (Tautology, Stale, Excuse, Decision Record).
   - Exact lines of code shed (and remaining lines if doing a partial sweep).
   - Links to every filed GitHub issue and newly composed `isnad/entries/NNNN.md` ADR.
