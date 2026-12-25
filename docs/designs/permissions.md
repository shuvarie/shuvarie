# Permissions

Every tool action that touches the world — a file read or write, a shell
command — passes one gate. The gate is a pure decision (`allow` / `ask` /
`deny`) plus a blocking question to the user when the answer is `ask`, and it
lives in two crates: the rule schema in `shuvarie-config`, the engine in
`shuvarie-core`.

## Where it lives

- `crates/config/src/permissions.rs`: the schema. `Verb` (`Allow`/`Ask`/`Deny`),
  `RuleSet<R>` (a scope's optional bare `-all` verb plus its rules in
  declaration order), `PathRule`, `ShellRule`, `ShellPatternKind`, `ShellCheck`,
  and `PermissionsConfig` with the `builtin()` policy used when no `permissions`
  section exists anywhere in the chain.
- `crates/core/src/permissions.rs`: the engine. `Permissions` (the compiled
  rule set: patterns pre-compiled to regex, paths canonicalized),
  `PermissionGate` (the `ask` path: a request goes out on an mpsc channel and
  the TUI answers on a oneshot), `Decision`, `AskScope`, `PathKind`,
  `OutputInterrupt`.
- `crates/core/src/tools/*`: the call sites. Every tool resolves its target
  first (`resolve_read_at` / `resolve_write_at` canonicalize the path, symlinks
  and all, before the gate sees it) and then asks `Permissions` for a verdict.

## How a verdict is reached

1. **Scope.** A file action is `PathKind::Read` or `PathKind::Write`; a shell
   action carries the command line; a few tools (`decide`) have neither and go
   through the optional tool check.
2. **First matching rule wins**, in declaration order, within its scope.
   A scope's bare `-all` verb answers when no rule in that scope matches; the
   top-level `default` verb answers when the scope sets none; absent
   everything, the answer is `Ask`.
3. **Path rules** match the canonicalized path, so a symlink cannot be used to
   step outside a rule's reach. `except_hidden` skips rules for hidden targets
   (a dot-directory below the workspace root), which is what keeps an `allow
   path "**"` rule from silently permitting writes into `.git`. A short list of
   roots stays hidden-exempt: `.agents` (agent-owned skills) and the workspace
   data dir (`.shuvarie`).
4. **Shell rules** match the command text (`exact`, `prefix`, `glob`, or
   `regex` — `ShellPatternKind`). A `deny` shell rule also produces an
   `OutputInterrupt`: the same pattern is watched against the command's captured
   *output*, and a match cuts the turn even though the command was allowed to
   start.
5. **Checks** (`shell-patterns { check … }`) are opt-in decision-model calls
   run against a command before the verdict is acted on. A check can only
   tighten a verdict (`Allow` becomes `Ask`), never loosen it; its answer is
   trimmed to a bounded length before it is shown. Because a check costs a model
   call per command, the default is none.

## Asking

`Ask` becomes a `PermissionRequest` on the gate's channel; the tool awaits the
oneshot. The user's answer carries a `PermissionAnswer` and an `AskScope`
(`Once`, `Session`, `Directory`) — a broader answer is latched as a rule for
the rest of the session (or that directory), so the same question is not asked
again. A cancelled or closed gate denies.

The built-in policy allows the workspace and asks for anything outside it or
hidden; `shell` is allowed by default (the agent's whole job is running
commands) with the deny patterns above as the safety net.

## Invariants

- The engine never touches the filesystem to decide: the path it is handed is
  already canonical, and every rule is matched on that value.
- A rule that would widen access is only ever `Ask`-tightened by a check.
- A `deny` shell rule watches output as well as the command line.
- With no `permissions` section anywhere, the built-in policy is the answer —
  there is no "no rules means allow everything".
