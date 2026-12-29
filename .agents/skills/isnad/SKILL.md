---
name: isnad
description: Create, append to, synthesize, and validate an append-only research or decision register DAG (hadith-style sequential NNNN.md entries with verbatim transitive ancestor closure and new matn) using the bundled reglint CLI. Use for immutable research logs, multi-branch synthesis, clean-room restarts, or tamper-evident decision chains. Works standalone in any project and slots cleanly under wakeel and qadi as a verified provenance ledger.
---

Manage an **append-only register DAG** where every entry is one immutable *hadith* (`NNNN.md`): a 4-line header (*isnad*), a verbatim transitive ancestor closure, and the new *matn* last.

Every structural rule is machine-enforced by the bundled zero-dependency CLI `isnad/scripts/reglint` (Python 3.11+ stdlib only). See [the register contract](references/contract.md) for the full specification and error catalog.

## Core invariants

- **Strictly append-only (`E001`, `E002`):** Never edit or delete an existing `NNNN.md` entry. To correct, amend, refute, or revoke an earlier entry, compose a **new child** citing it as parent.
- **Literal quotation of primary sources:** When recording a user decision, ruling, or directive as an entry, quote the user's exact words verbatim—never paraphrase, sanitize, polish, summarize, or mix agent interpretation (*idraj*) into the quote. Record the speaker and timestamp in `source` (e.g., `user (YYYY-MM-DDTHH:MM:SSZ)`). Literal transmission *is* the isnad.
- **One atom per entry:** Each file adds one self-contained piece of work (a finding, proof, experiment, synthesis, ruling, or revocation) at the bottom after `<!-- REGISTER:MATN NNNN -->`.
- **DAG growth, minimal direct parents (`E201`–`E203`):** Any entry can branch into multiple children, and multiple branches can merge via a multi-parent child. List **only minimal direct parents**—never list `A, B` if `A` is already an ancestor of `B`.
- **Verbatim transitive closure (`E301`–`E306`):** Every child embeds every unique transitive ancestor in ascending ID order, verbatim (`header + matn`). Never quote parents partially, rewrite them, or mix new text into the ancestor block.
- **Self-contained roots vs. clean-room restarts:** Use `parents: none` iff a cold reader can check the matn with zero prior files. When unsure, spawn a root—false roots can merge later, false parents cannot be pruned. Clean-room restarts must restate all premises in full with zero pointers to the old chain.
- **No dangling references (`E403`):** A matn must never cite an existing entry ID (`0007.md`, `#0007`, `entry 0007`, `0007`) outside its own ancestor closure. If you rely on an entry, make it (or a descendant) a parent.
- **Keep mutable maps outside the entries folder (`E003`):** Living indexes, dashboards, cross-root maps, and `mandate.md` belong in a sibling folder (e.g., `index/`), never inside the append-only `entries/` directory.

## Authoring and verification workflow

Always author through `isnad/scripts/reglint compose`—never hand-assemble ancestor blocks or wire sentinels. Always pass `--dir isnad/entries` (or `<entries-dir>`).

1. **Inspect current state and topology:**
   ```sh
   python3 isnad/scripts/reglint check --dir isnad/entries --format human
   python3 isnad/scripts/reglint graph --dir isnad/entries
   python3 isnad/scripts/reglint next-id --dir isnad/entries
   ```
   *(Pass `--no-git` if the register is not inside a Git repo, or `--git-base REF` to check immutability against a specific commit/branch.)*

2. **Choose ancestry deliberately:**
   - **New root** (self-contained atom, user ruling, or clean-room restart): `--parents none`
   - **Extension / revision / revocation** of one branch: `--parents 0014`
   - **Synthesis / conflict resolution** merging independent branches: `--parents 0004, 0019` (if parents conflict, preserve both verbatim via `compose` and explain the conflict or resolution in the new matn)

3. **Compose and self-verify:**
   - For a user decision/ruling, quote the user's exact message verbatim as the matn (no rewriting, sanitizing, or invented implementation details).
   ```sh
   python3 isnad/scripts/reglint compose \
     --dir isnad/entries \
     --parents none \
     --source "user (YYYY-MM-DDTHH:MM:SSZ)" \
     --matn-file - <<'EOF'
   > Exact verbatim user quote goes here.
   EOF
   ```
   `compose` assigns the next sequential ID, validates minimal parents, embeds the exact verbatim transitive closure, writes with `O_EXCL` (no overwrites), and self-checks the new file.

4. **Validate the whole register before finishing:**
   ```sh
   python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human
   ```
   Exit codes: `0` pass, `1` contract violations (inspect `E*`/`W*` hints), `2` usage/IO/git error.

## Optional synergy with `wakeel` and `qadi`

`isnad` works completely standalone in any research or engineering project. When paired with `wakeel` and/or `qadi`, it serves as their tamper-evident memory layer:

- **With `wakeel`:** `reglint check` mechanically enforces *isnad* integrity (`E001`/`E002` catch silent edits/deletions; `E305` catches *idraj* or rewritten ancestors). Any `wakeel` ruling, user clarification, or revocation can be sealed as a child entry so fresh workers read one leaf file and see the entire verified causal chain.
- **With `qadi`:** Verified fatwa vetoes (citing `P`-IDs) and user-settled escalations can be sealed as append-only child entries so fresh `qadi` runs check the leaf and never re-veto an already settled action unless a new child introduces materially new facts.
