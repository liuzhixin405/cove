---
name: task-split
description: Split multi-file work taking over 5 minutes or requested parallel work into approved, independent units. Verify once.
---

# Split work for parallel execution (task-split)

Avoid making long tasks wait on unrelated steps. Split the work into small units, run them in parallel **without copying directories or creating branches**, and verify the combined result once. How you split the work determines everything that follows. Spend time on analysis rather than rushing into implementation.

## When to use this skill

- The task will take over 5 minutes (estimate in step 2) and at least two parts can run concurrently.
- The user explicitly asks you to split the work or have several agents do it together.

## When to work normally instead

- The task takes under 5 minutes or has fewer than two independent parts.
- Debugging requires observing each run to narrow the search.
- Changes are concentrated in one file or function, or the parts are tightly coupled.
- Requirements are unclear. Clarify them first, then decide.

## Step 1: Analyze

1. **Clarify** the goal in one or two sentences and list observable acceptance criteria. Ask the user about uncertainties that would change the split. For broad codebase searches, launch several read-only exploration agents in parallel.
2. **Assess impact**: identify affected modules, files and symbols (functions, types, methods), their callers and the tests that cover them. Use code indexes and caller analysis where available rather than relying on memory.
   - For each change, record a **write set** (`file` or `file::symbol` to modify), a **read set** (what you need to understand) and relevant tests.

## Step 2: Decide whether splitting pays off

- **Estimate duration** by adding up work on affected files and symbols, build and test time (use actual verification or CI timings when available), and external waits such as CI, deployment and approval.
- Proceed only if the estimate exceeds 5 minutes and at least two units can run in parallel. Otherwise give a one-sentence reason and work normally.
- **Each unit adds fixed overhead**: a subagent cannot see the main conversation and needs about 10,000 tokens and half a minute to read the background again. Tiny units cost more than they save.

## Step 3: Split the work

1. **Define interfaces before parallelizing**. When several units depend on a new interface, type or data structure, create a **contract unit** first. Define just the signatures, types and data structures, or document the interface first. Implementation and test units depend on this contract and can run in parallel once it is ready.
2. **Size each unit** as one coherent change, from a function to a few files, taking a few minutes. Fold smaller units into adjacent ones.
3. **Write a card for each unit**:

   | Field | Contents |
   |---|---|
   | ID and title | `U1 Add the VendorBackoff setting` |
   | Goal | One or two sentences specifying the outcome |
   | Write set | Only files or `file::symbol` entries the unit may modify. **No other edits.** |
   | Read set | Files to understand first |
   | Dependencies | IDs of prerequisite units |
   | Done when | A check that does not require the entire suite, e.g. compilation succeeds, a signature exists or new tests have been written |
   | Estimate | Minutes |

4. **Make tests separate units**. Depend on the contract, not the implementation, so tests and implementation can be written concurrently.

## Step 4: Check conflicts and resources

- **Overlapping write sets**: if two units modify the same symbol in the same file, combine them or order them so the second builds on the first. **Parallel units must have disjoint write sets.**
- **Steps that generate or rewrite files** belong in a separate serial phase after merging: code generation, database migrations, `npm install`/`dotnet restore`, formatters and lockfile changes.
- **Shared resources** also require serial execution at the end: build locks, ports, test databases and external services.
- Mark the critical path when applicable.

## Step 5: Check the plan and get user approval

- [ ] Every requirement and acceptance criterion belongs to a unit.
- [ ] Every unit has a write set and a definition of done.
- [ ] Parallel write sets are disjoint. Overlapping units are ordered.
- [ ] Contract units come before their dependents.
- [ ] File generation and shared-resource steps come last.
- [ ] Each unit is substantial enough to justify its overhead.

Present the plan and wait for approval. The user may edit, drop or combine units, or choose not to split.

```text
Goal: ...
Acceptance criteria: ...

| Unit | Write set | Depends on | Done when | Estimate |
|---|---|---|---|---|
| U1 Contract: ... | src/a.cs::IFoo | — | Interface compiles | 3 min |
| U2 Implement A | src/a.cs::Foo | U1 | ... | 6 min |
| U3 Implement B | src/b.cs | U1 | ... | 5 min |
| U4 Tests | tests/FooTests.cs | U1 | Cases written | 5 min |
| Finish (serial) | — | U2–U4 | Build, tests and review pass | 8 min |

Estimated time: 27 min serial, 17 min parallel (critical path U1 → U2 → Finish).
4 units, about 40,000 extra tokens.
Risks: ...
```

## Step 6: Execute in parallel

**Use the same working directory by default**. Disjoint write sets do not interfere, so no directory copies or worktrees are necessary.

- **cove**: use `todo` to record one item per unit with `id`, `depends` (dependencies), `writes` (file paths, globs or `file::symbol`), `estimate_minutes` and the rest of the card in the content. Leave serial finishing steps out of this plan; perform them yourself in the main workspace after merging. **Prefer** `execute_plan` with `parallel=true isolation="overlay"` (up to `max_agents` at a time, default 4; cove presents the plan for user confirmation first).
  - Every unit must specify `writes`. Each edits its own overlay. The main workspace stays unchanged until all units finish. Units targeting different `::symbol` entries in the same file can run concurrently. cove orders other overlaps automatically, layering later changes over earlier ones, and reports the order.
  - Units cannot run builds, tests or commands that write to disk. Only read-only commands are allowed and they do not see overlay edits. `write` and `edit` are restricted to the write set. If `overlay_check` is configured, units also get a `check` tool to compile in a shared check slot.
  - cove merges in dependency order using direct writes, line merges, validated anchor replay or structured merges, creating a single checkpoint (`/diff`, `/undo`). Conflicting units automatically retry once against the merged content. Files still in conflict are not written. The result lists copies with conflict markers for you to resolve.
  - After merging, run the serial steps from step 4 once in the main workspace, then build, test and review together.
  - When overlays are unsuitable (interactive runs, commands generating files, or user preference), use `isolation="main"`. Units edit the main workspace directly. Overlapping parallel write sets cause rejection of the whole plan before execution. Out-of-scope `write`/`edit`, package installation, generation and formatting commands remain blocked. Out-of-scope shell changes are only reported.
- **Claude Code**: launch several `general-purpose` subagents with the Agent tool in one response without `isolation`. Start dependent units only after prerequisites finish.
- **Copilot CLI**: use `/fleet` or start multiple subagents together. They already share a directory.
- **Use worktrees only** if the user wants one branch per unit or a unit needs iterative runs that change shared files. In cove use background agents (`agent {background: true}`); in Claude Code use `isolation: "worktree"`.

**Prompt for each unit** (include full context because subagents cannot see the main conversation):

```text
You own U2: <title>.
Background: <goal, relevant design, interfaces from the contract unit including signatures>
Write set: edit only <files/symbols>. All other files are read-only. If another edit is essential, stop and explain why instead of making it.
Read set: <files>
Done when: <...>
Rules:
- Do not run the full build or test suite. They run once after merging all units. Lightweight checks such as single-file syntax checks are fine.
- Do not run commands that generate or rewrite files: code generation, migrations, package installs or formatters.
- Report every file changed, whether you met the criteria, outstanding work and concerns.
```

## Step 7: Merge

- **Shared directory**: no merge needed. Check each unit's actual edits against its report with `git status` and `git diff --stat`. Investigate **changes outside the write set** for conflicts and scope violations.
- **Worktrees**: merge back into the main workspace in dependency order.
  - For a file modified by multiple units, use a three-way merge: `git merge-file -p --diff3 <current> <base> <unit-version>` on temporary copies. No branch is needed.
  - Do not guess at conflicts. Send the current main workspace content and conflict details to the original unit (or a new unit) and have it redo just that change against the current content.

## Step 8: Verify once and finish

1. Run the serial steps from step 4 first: generation, migrations, package installs and formatting.
2. Run one full build and test suite, plus any project review commands once.
3. Fix failures normally in the main workspace and rerun the checks.
4. **Do not commit automatically**. Leave that decision to the user.
5. Report:
   - Each unit's completion status and actual files changed.
   - Any out-of-scope edits and how merge conflicts were resolved.
   - Commands run and actual verification output.
   - **Estimates vs. actuals** for each unit, total duration and cost to improve future estimates.

## Common mistakes

- Splitting so finely that overhead outweighs time saved.
- Assuming overlapping write sets probably will not conflict. Order or combine those units.
- Skipping the contract unit and ending up with incompatible interfaces.
- Running full suites in each unit, introducing contention for build locks and test resources that makes execution slower than serial work.
- Generating code or installing packages inside a unit and modifying files owned by another.
- Picking one side of a conflict instead of having a unit that knows the intent redo the change.
