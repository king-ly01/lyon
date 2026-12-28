# TX-P1-10@s7719 record-isolation assertion ledger

Baseline: `e7bf483` (c1). Worktree is the audit candidate; no commit performed.
Independent item: this ledger covers assertion history only, not `TX-P1-10@s2138`.

| Test | Old assertion (e7bf483) | New assertion | Justification |
|---|---|---|---|
| `engine::subagent_record::tests::transplanted_records_keep_their_session_and_workspace_binding` | Record directory keyed only by request; a record copied into another session/workspace remained listable and recoverable | `begin_run_in` persists `session` and `workspace` inside the record file; copying `s1.json` to `s2.json` makes `list_in(s2, workspace/a)` fail; requesting `s1` with `workspace/b` fails; the matching `(s1, workspace/a)` request returns exactly one entry; rewriting the file's workspace to `/workspace/b` makes `(s1, workspace/a)` fail while `(s1, workspace/b)` reads it because the file itself is authoritative for the requested pair | Closes cross-session and cross-workspace record transplant/leak; `load` refuses every mismatch between stored and requested identity instead of falling back to directory-wide listing |
