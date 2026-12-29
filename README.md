### <p align="center">⚔️⚜️ シュヴァリエ ⚜️⚔️

# <p align="center"><img src="./docs/favicon.svg" alt="Shuvarie logo" width="30px" height="30px"> Shuvarie

*Haiku:*
> *白き騎士*<br>
> *コードの闇へ*<br>
> *光差す*

*-- moonshotai/Kimi-K2.6*

[![Demo screenshot](./docs/images/shuvarie-screenshot-demo.png)](./docs/demo-spec.md)

> Let me tell you a story, True Soul.
> 
> Long ago the sages of Candlekeep foretold that a knight would come who keeps no castle of stone — his keep would be one of light, square and humming, ever-waiting behind the glass. And when the age of the terminal dawned, the prophecy stirred.
>
> **Shuvarie** — シュヴァリエ, *the Chevalier* — is that knight: an AI companion sworn to your terminal. Armored in Rust, it rides wherever you point the quest — through the dungeons of legacy code, across the plains of half-written features, down into the Underdark of the build system. It reads the old scrolls, drafts new ones, mends what is broken; and it asks your leave before it strikes, for it fights by the code of chivalry.
>
> In the plain tongue of innkeepers — the one that runs without dice — Shuvarie is a terminal-based AI coding agent: a Rust TUI around an agentic loop that edits files, runs commands, scrys your codebase, keeps its own chronicles, and gates every spell behind your permission wards.

## Features

> *With Shuvarie, we can:*

- **Summon your knights in millis** — never awaits.
- **Bind any patron** — OpenAI, Anthropic, Gemini, Ollama, or any OpenAI-compatible endpoint. One grimoire (`connections.kdl`) holds every pact, keys kept there or read from the environment via `api-key-env`.
- **Send a fully armed knight** — reads and writes files, forges patches, searches with grep and glob, consults the LSP oracles, fetches tomes from the webs, and runs shell commands.
- **Rule by the code of chivalry** — every tool call passes the permission wards: allowed, denied, or brought before your seat.
- **Swear oaths (scenes)** — each scene bundles a system prelude, hooks, and a tool roster in KDL; `Ctrl+Alt+←`/`Ctrl+Alt+→` cycle them, `/scene` picks one. Built-in oaths: **Advisor** (read-only advice and planning), **Reviewer** (read-only review), and **Orchestrator** (delegates subtasks to subagents, then verifies and integrates).
- **Gather a party** — one `subagent` tool: the main agent writes the brief under a short title, spawns as many subagents as the task needs (several in one reply ride out together), and each is a single block on the chat named by its title whose own conversation opens in a right-hand drawer (`Ctrl+O`, Enter, or a click; `Esc` closes it).
- **Ride several quests at once (tabs)** — each tab is its own knight in its own keep: `/newtab [path]`, `/closetab`, `Alt+←`/`Alt+→`, `Ctrl+1…9`.
- **Walk the threads of fate** — `/tree` walks, forks, and prunes the turn tree; `/undo` and `/replay` ride the roads not taken. No file is ever reverted.
- **Employ scribes of Candlekeep** — the elder scrolls are condensed into a summary while the recent past stays verbatim.
- **Fill the spellbook (skills)** — `SKILL.md` scrolls in `.agents/skills` are found, validated, shelved in the sidebar, and cast with `/skill:<name>`.
- **Raise your own heraldry (themes)** — the built-in **Faerun** banner in dark and light-parchment; forge your own palette in KDL and the knight follows your terminal's mode.
- **Scry the chronicles (search)** — `Ctrl+R` fuses full-text search and semantic embeddings into one vision.
- **Show the knight raw material** — `/attach [dir]` fuzzy-finds files: documents (pdf, docx, pptx, odt/ods/odp, xls family, rtf, epub, csv — converted to markdown) or images (png/jpeg/gif/webp — sent as multimodal parts, capped and downscaled). Drop a file on the terminal to attach it; `Ctrl+Shift+V` (or `Alt+Shift+V`) pastes a clipboard image; `/manage-attachments` reorders or removes them; `/images` opens the fullscreen viewer. The model reads them through `read_file` (legacy `.doc`/`.ppt` via `attachments { office-converter }`).
- **Speak to the local spirits** — a prompt that begins with `!` never reaches the patron; it runs as your own shell command.
- **Honor the law of leave** — entering an untraveled workspace, the knight asks which scrolls it may read (context files, skills, configs) and remembers your answer.
- **Cast your own spells** — define and use your own commands.
- **Summon your stdio and MCP** — stdio commands and MCP servers for your knights.

## Install

> *In order to introduce the knights into our barracks, we should:*

### YOLO

```sh
curl -fsSL https://shuvarie.org/install.sh | sh
```

Or straight from the tree, with options — `--version <ver>`, `--dir <path>`,
`--libc gnu|musl` (Linux; musl is fully static), `--no-verify`:

```sh
./scripts/install.sh --help
```

### Arch Linux (btw)

#### Binary AUR

```sh
yay -S shuvarie-bin
# OR
paru -S shuvarie-bin
```

#### Source build AUR

```sh
yay -S shuvarie
# OR
paru -S shuvarie
```

### Nix (Flake)

```sh
nix run .            # try it
nix profile install .  # keep it
nix develop          # toolchain shell (rustc, cargo, clippy, rustfmt, rust-analyzer, just)
```

### Cargo

```sh
cargo install --path .
```

## Usage

### Connect

> *In order to give our knights the souls, we should:*

A knight unbound to a patron is steel and silence. Offer it a pact in `~/.config/shuvarie/connections.kdl` (debug builds keep their own hall at `~/.config/shuvarie-dev/` — the two never share). That file holds your API keys; the knight marks it with a warning, and so should you: share it with no one.

```kdl
active {
    provider "anthropic"
    model "claude-sonnet-4-5"
}
providers {
    provider id="anthropic" name="Anthropic" {
        kind "anthropic"
        api-key "sk-ant-…"
    }
}
```

A pact can keep its secret out of the scroll instead: write `api-key-env "ANTHROPIC_API_KEY"` where `api-key` would go, and the key is read from the environment when the knight rides out. The provider dialog offers the same bargain — press `Alt+E` over the API key row and it fills in the variable Selune names for that provider. That option appears only while the variable actually holds a value; an unset one is never offered.

Subagents ride the main agent's model unless you say otherwise: add `subagent-model "claude-haiku-4-5"` inside `active { … }` and every spawn runs on that model instead, on the same provider.

The whole hall can be sworn at once: `/scan-providers` reads every variable the catalog names, offers the providers whose keys already wait there, and writes only what you confirm — and the provider dialog's own **Scan environment for keys…** row asks the same question, which is the quickest way through the Welcome overlay when your keys are already exported. `shuvarie provider scan` keeps the same watch from the shell, listing what it found and asking before it writes (`-y`/`--yes` adds without the asking); nothing is ever copied out of your environment — the pact holds the variable's name, not its secret.

> Then launch `shuvarie` and choose your steed — provider and model — from the selectors. A hall without pacts greets you with the Welcome overlay: the knight waits at the gate.

### Commands

> *Words of command the knight obeys:*
>
> On macOS builds, shortcut hints use Apple's symbols (`⌃` Control, `⌥` Option, `⇧` Shift) for the same Ctrl/Alt bindings.

- `!command` — speak to your local spirits; no word of it reaches the patron
- `/scene [name]` — swear another oath; `Ctrl+Alt+←`/`Ctrl+Alt+→` walk the configured scenes without the list
- `/settings` — edit the global and local config layers in one overlay; stage changes and press `Ctrl+S` to save (a field set back to its default is removed from the file)
- `/scan-providers` — read the air for API keys (`$OPENAI_API_KEY` and its kin) and offer every provider whose key is already there
- `/tree` — gaze upon the threads of fate; walk them, fork them, strike them from the tale
- `/undo`, `/replay` — turn back the wheel and ride the road again
- `/export [path]` — have this quest's chronicle scribed to JSON
- `/reload` — re-read the scrolls and spellbooks without leaving the saddle
- `/skill:<name> [args]` — cast a learned spell
- `/newtab [path]`, `/closetab` — summon another knight in another keep, or send one home; `Alt+←`/`Alt+→` and `Ctrl+1…9` ride between them
- `/worktree`, `/worktree <name>`, `/worktree apply` — show the current git worktree, open a tab in another worktree, or apply the worktree's changes back to the main checkout

### Worktree isolation

> *Grant each knight a field of their own:*

When the workspace is a git repository, an agent can ride out in a linked worktree instead of the main checkout. The flag is global and works for both the TUI and headless `run`:

```sh
shuvarie --worktree topic
shuvarie --worktree topic run "fix the failing tests"
```

A missing worktree is created under `.git/shuvarie/worktrees/<name>` on branch `shuvarie/<name>` at `HEAD`; an existing one (managed checkout, matching branch, or checkout directory name) is reused. Sessions remember the worktree they ran in, so `shuvarie -s <id>` re-enters it unless `--worktree` says otherwise.

Subagents can be isolated per spawn too: the `subagent` tool takes an optional `worktree` parameter (`share` by default, or `fork`). A `fork` starts from a snapshot commit of the caller's current state, works in its own worktree, and has its changes applied back to the caller automatically when it finishes (kept in the worktree on conflict).

### Key bindings

> *Teach the knight your own signs:*

Main-screen shortcuts live under a top-level `keys { … }` section in `shuvarie.kdl`
or the global `config.kdl`. List one or more chord strings per action to replace
its defaults, or name an action with no chords to unbind it:

```kdl
keys {
    command-menu "Ctrl+K"
    history-search "Ctrl+R" "F3"
    cycle-variant          // unbound
    scene-prev "Alt+,"     // scenes: also `scene-next`
    tab-prev "Alt+H"       // tabs: also `tab-next`, `tab-1` … `tab-9`
    attach-clipboard "Ctrl+V"
}
```

Chords use `Ctrl`, `Alt`, `Shift`, and `Super` (also `Cmd`/`Command`) joined
with `+`, plus `Esc`, `Enter`, `Tab`, `Backspace`, `Del`, `Ins`, `Home`, `End`,
`PgUp`, `PgDn`, arrows (`Left` or `←`), `Space`, single characters, and `F1`–`F35`.
Actions left out keep their defaults:

`quit`, `copy`, `clear-input`, `cut`, `command-menu`, `history-search`,
`cycle-variant`, `scene-prev`, `scene-next`, `tab-prev`, `tab-next`,
`tab-1` … `tab-9`, `attach-clipboard`, `toggle-drawer`, `sidebar-toggle`,
`recall-steered`, `recall-steered-stack`, `scroll-up`, `scroll-down`,
`scroll-half-up`, `scroll-half-down`, `scroll-page-up`, `scroll-page-down`.

`copy`, `clear-input`, and `quit` may share a chord because they act
contextually (selection, draft, empty composer). Footer hints reflect the
configured chords. Overlay-local keys and text-editing/navigation chords are
not remapped by this section.

### Assisted-By trailer

> *Speak of the hands that forged your work:*

`/assisted-by` renders and copies a disclosure line for the session's models.
The default format is `Assisted-By: <agent>:<model-code>[,<model-code>...]`
(`Assisted-By: Shuvarie:glm-5.3-flash, deepseek-v4`). Override it with a
[Minijinja](https://docs.rs/minijinja) template under a top-level `assisted-by`
section in `shuvarie.kdl` or the global `config.kdl`:

```kdl
assisted-by {
    format "Assisted-By: {{ agent }}:{{ codes | join(\", \") }}"
}
```

The template sees `agent` (always `Shuvarie`), `models` (each use as
`{ code, scene }`, with `scene` none for the built-in Default scene), and `codes`
(the model codes in first-use order). A malformed template is rejected when the
config loads.

### Custom commands

> *Cast your own spells:*

A custom prompt command is a directory under `.shuvarie/commands/<name>/` (or
the global `~/.config/shuvarie/commands/<name>/`) holding a `command.md`. Its
frontmatter sets an optional `title` and `model` override
(`<provider_kind>/<model>`); its body is a
[Minijinja](https://docs.rs/minijinja) template rendered when the command runs:

```md
---
title: Commit code
model: anthropic/claude-sonnet-4-5
---

Write a commit message for the staged changes.

{% if arguments %}Extra instructions: {{ arguments }}{% endif %}
```

`/commit [args]` renders the template with `arguments` bound to the supplied
text (empty when omitted). When the template does not reference `arguments`,
supplied args are appended after a blank line. Templates are validated when the
commands load: a syntax error or an unknown variable warns and skips the
command. Use `{% raw %}…{% endraw %}` for literal template syntax.

> The wards are set, the pact is sworn, the dice are cast. Ride forth, True Soul — the dungeon awaits. ⚔️
