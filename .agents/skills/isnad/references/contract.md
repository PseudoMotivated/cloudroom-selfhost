# Register Contract

Append-only research register. Each entry is one hadith.

## Core rules

- Folder is append-only. Never edit or delete a file.
- Each file is one atom of research.
- Growth is a DAG. Not one chain.
- A can spawn B and C independently.
- Or chain: A to B to C.
- Child contains full ancestors, deduped.
- New content goes last.
- Long chains may become massive. Allowed.

## File shape

- Markdown, one file per hadith.
- Filename is the ID. Example: `0007.md`.
- IDs are sequential. No reuse.

Header:

- `id`: this file.
- `parents`: direct parent IDs, or `none`.
- `source`: where it came from.
- `date`: when added.

Body:

1. Ancestor block. Each unique transitive ancestor in ascending ID order, copied verbatim as (header + its own matn), excluding its ancestor block. Omitted when parents is none.
2. New matn. Separated clearly from the ancestor block. Only the new work.

## Wire format

- LF line endings. UTF-8, no BOM.
- Filename: NNNN.md, 4-digit zero-padded from 0001. Expands past 9999 naturally.
- Header: exactly 4 lines in fixed order. `id`, `parents`, `source`, `date`. Single space after colon. No trailing spaces.
- `parents`: `none`, or comma-space separated IDs in strictly ascending order.
- `source`: non-empty single line.
- `date`: YYYY-MM-DD, or full UTC timestamp for same-day ordering.
- Structure uses HTML comment sentinels. Invisible when rendered.
- Root: header, blank line, `<!-- REGISTER:MATN <id> -->`, matn.
- Child: header, blank line, `<!-- REGISTER:ANCESTORS -->`, one `<!-- REGISTER:ENTRY <id> -->` block per ancestor in ascending order, then `<!-- REGISTER:MATN <id> -->`, new matn.
- Exactly one blank line between header and first sentinel, between entries, and before MATN. Zero blank lines after ENTRY or MATN sentinels.
- EOF: exactly one trailing newline.
- Sentinels parse at column 0 outside fenced code blocks only. Raw sentinels in matn prose are forbidden.
- Authoring goes through `reglint compose`. Every clause is enforced by `reglint check`.

## Ancestor rule

- A to B to C means C holds A and B plus C-new.
- Shared ancestors appear once.
- Order: oldest first, by ID.
- Copy is verbatim. No rewrites.
- If parents conflict, keep both and note it in new matn.

## Branch rule

- Any node can spawn a child.
- Child cites only its direct parents.
- Full ancestry comes through the copies.
- No listed parent may already be an ancestor of another listed parent.

## Root rule

- A file has parents: none iff its new matn is self-contained.
- Test: a cold reader can understand and check it with zero prior files.
- Same topic does not imply same chain.
- Merge independent roots later via a multi-parent child.
- When unsure, spawn a root. False roots can merge. False parents cannot be pruned.
- Clean-room restarts are valid roots only if all premises are restated in full.
- Restarts are strictly disconnected. No pointers to the old chain.
- Cross-root maps live outside the register, in a mutable index.

## Literal quotation rule

- User decisions, rulings, and directives are primary sources and must be quoted literally (verbatim, unedited, unsanitized) in the matn.
- Never paraphrase, summarize, soften, or mix agent interpretation (*idraj*) into a quoted user decision.
- Record provenance in `source` (speaker and timestamp or message locator).

## Forbidden

- No edits to old files.
- No deletes.
- No partial quotes of parents.
- No paraphrasing or sanitizing of quoted user decisions (*idraj*).
- No new content mixed into ancestor block.
- No parent listed but not embedded.
- No other edge types or pointers between entries.

## Verification

- New file lists parents that exist.
- Ancestor block equals the exact transitive ancestor closure of parents, deduped, ascending by ID, with each ancestor's header + matn verbatim.
- New matn is non-empty.
- ID is new and next in sequence.
- New matn references no ID outside its own ancestor block.

---

## Diagnostic Rule Catalog (`scripts/reglint`)

- `E001` Committed file modified (history is immutable; revert edit and append a new child)
- `E002` Committed file deleted (restore file; never delete entries)
- `E003` Invalid filename inside entries dir (only `NNNN.md`, `REGISTER_CONTRACT.md`, `INDEX.md`)
- `E004` Gap in sequential IDs (`0001..max` must be contiguous)
- `E005` Header `id` does not match filename stem
- `E101` Encoding error (must be UTF-8, LF line endings, no BOM)
- `E102` Malformed header (must be exactly `id`, `parents`, `source`, `date` in order)
- `E103` Invalid `parents` syntax (`none` or strictly ascending unique IDs joined by `, `)
- `E104` Empty `source`
- `E105` Invalid `date` (`YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SSZ`)
- `E201` Listed parent does not exist
- `E202` Non-causal parent (parent ID must be strictly smaller than child ID)
- `E203` Redundant direct parent (already an ancestor of another listed parent)
- `E301` Ancestor block present on a root (`parents: none`)
- `E302` Ancestor block missing on a child
- `E303` Embedded ancestors do not match transitive closure of `parents`
- `E304` Embedded ancestors out of ascending order or duplicated
- `E305` Embedded ancestor copy differs from canonical file (verbatim mismatch / *idraj*)
- `E306` Stray content or separator violation in ancestor block
- `E401` `<!-- REGISTER:MATN NNNN -->` sentinel missing, mismatched, duplicated, or mis-separated
- `E402` Empty matn body
- `E403` Matn references an existing entry ID outside its own ancestor closure
- `E404` Raw `<!-- REGISTER:... -->` sentinel inside matn prose outside code fences
- `W101` Child date older than parent date
- `W401` Possible non-ancestor ID pattern inside a fenced code block
- `W402` Trailing whitespace or missing/extra final newline
