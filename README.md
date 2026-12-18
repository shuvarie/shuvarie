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
- **Bind any patron** — OpenAI, Anthropic, Gemini, Ollama, or another OpenAI-compatible plane. One grimoire (`connections.kdl`) holds every pact, and its secrets live nowhere else.
- **Send a fully armed knight** — it reads and writes scrolls (files), forges patches, scrys with grep and glob, consults the LSP oracles for diagnostics, fetches tomes from the far webs, and lights the ritual circle (your shell) when the quest demands.
- **Rule by the code of chivalry** — every tool call passes the permission wards: allowed, denied, or brought before your seat. A denied incantation cuts the turn; a questionable one waits for your seal.
- **Swear oaths (scenes)** — change the knight's oath mid-campaign: each scene is a named bundle of system prelude, injected hooks, and a tool roster, forged in KDL. `Ctrl+Alt+←`/`Ctrl+Alt+→` ride through the configured oaths (wrapping at either end, stepping over the start-only ones once the quest is under way), `/scene` opens the list to pick one. Built-in oaths ride along: **Advisor** (advice and planning, read-only), **Reviewer** (code review without edits), and **Orchestrator** (agent orchestration: delegate subtasks to subagent workers — a planning bench for design-heavy topics, the execution workers for the doing — then verify and integrate) — reshaped fieldwise in KDL or shadowed by your own.
- **Gather a party** — worker subagents ride out on their own errands with their own preambles and tools — scenes can also forge extra members (`description` + `toolset`) — or stand down by decree.
- **Ride several quests at once (tabs)** — each tab is its own knight in its own keep: `/newtab ~/another-project` summons a second agent there, and the first rides on undisturbed while you talk to the second. `Alt+←`/`Alt+→` between them, `Alt+1…9` leaps straight to one, `/closetab` sends one home.
- **Walk the threads of fate** — every turn is a branch in a living tree: `/tree` to walk it, fork it, strike it from the tale; `/undo` and `/replay` to ride the roads not taken. No file is ever reverted — only fate re-chosen.
- **Employ scribes of Candlekeep** — when a quest outgrows the patron's memory, the elder scrolls are condensed into a summary while the recent past stays verbatim, and the ride goes on unbroken.
- **Fill the spellbook (skills)** — lay `SKILL.md` scrolls in `.agents/skills`; they are found, validated, shelved in the sidebar, and cast with `/skill:<name>`.
- **Raise your own heraldry (themes)** — the built-in banner is **Faerun**, dark and light-parchment both; forge a palette in KDL and the knight reads your terminal's mode at dusk and dawn.
- **Scry the chronicles (search)** — `Ctrl+R` first reads the plain ink (full-text search), then listens for omens (semantic embeddings), and fuses both into one vision.
- **Show the knight raw material** — `/attach` (optionally `/attach <dir>`) opens a fuzzy finder over the current directory and attaches whatever you pick (`Ctrl+D` changes the directory being searched, with path hints as you type): documents (pdf, docx, pptx, odt/ods/odp, xls family, rtf, epub, csv — converted to markdown) or images (png/jpeg/gif/webp — sent as multimodal parts when the model supports them, capped and downscaled to fit). Drag a file onto the terminal and its path becomes an attachment, and `Ctrl+Shift+V` (or `Alt+Shift+V`) pastes an image straight off the system clipboard (`attachments { clipboard-command }`, auto-detecting `wl-paste`/`xclip`/`pngpaste`). `/manage-attachments` opens one dialog over the pending strip to add another file through the same finder, reorder what will be sent, and remove what will not. Attached images render right in the chat pane; the `/images` command (or a click on the image) opens the fullscreen viewer. The model reads documents and images through the `read_file` tool (`read_file plan.pdf`, `read_file shot.png`); text files get the line-windowed view, documents return converted markdown, and images return image content to multimodal models; legacy `.doc`/`.ppt` can ride an external converter (`attachments { office-converter }`).
- **Speak to the local spirits** — a prompt that begins with `!` never reaches the patron; it runs as your own shell command, inside the keep.
- **Honor the law of leave** — entering an untraveled workspace, the knight asks which scrolls it may read (context files, skills, configs) and remembers your answer.
- **Cast your own spells** — defining and using your own commands.
- **Summon your stdio and MCP** — letting your knights use stdio commands and MCP servers like a druid.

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

The whole hall can be sworn at once: `/scan-providers` reads every variable the catalog names, offers the providers whose keys already wait there, and writes only what you confirm — and the provider dialog's own **Scan environment for keys…** row asks the same question, which is the quickest way through the Welcome overlay when your keys are already exported. `shuvarie provider scan` keeps the same watch from the shell, listing what it found and asking before it writes (`-y`/`--yes` adds without the asking); nothing is ever copied out of your environment — the pact holds the variable's name, not its secret.

> Then launch `shuvarie` and choose your steed — provider and model — from the selectors. A hall without pacts greets you with the Welcome overlay: the knight waits at the gate.

### Commands

> *Words of command the knight obeys:*
>
> On macOS builds, shortcut hints use Apple's symbols (`⌃` Control, `⌥` Option, `⇧` Shift) for the same Ctrl/Alt bindings.

- `!command` — speak to your local spirits; no word of it reaches the patron
- `/scene [name]` — swear another oath; `Ctrl+Alt+←`/`Ctrl+Alt+→` walk the configured scenes without the list
- `/scan-providers` — read the air for API keys (`$OPENAI_API_KEY` and its kin) and offer every provider whose key is already there
- `/tree` — gaze upon the threads of fate; walk them, fork them, strike them from the tale
- `/undo`, `/replay` — turn back the wheel and ride the road again
- `/export [path]` — have this quest's chronicle scribed to JSON
- `/reload` — re-read the scrolls and spellbooks without leaving the saddle
- `/skill:<name> [args]` — cast a learned spell
- `/newtab [path]`, `/closetab` — summon another knight in another keep, or send one home; `Alt+←`/`Alt+→` and `Alt+1…9` ride between them

> The wards are set, the pact is sworn, the dice are cast. Ride forth, True Soul — the dungeon awaits. ⚔️
