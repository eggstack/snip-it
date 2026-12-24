# snip-it

[![Crates.io](https://img.shields.io/crates/v/snip-it.svg)](https://crates.io/crates/snip-it)
[![Downloads](https://img.shields.io/crates/d/snip-it.svg)](https://crates.io/crates/snip-it)
[![License](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

![snip-it in use](demo/snip-it-demo.gif)

`snip-it` (`snp`) is a fast, terminal-first snippet manager for commands and
short scripts. Save commands as plain TOML, find them with fuzzy search, fill in
variables at use time, and run, copy, inspect, or insert them from a
keyboard-driven TUI.

Inspired by [pet](https://github.com/knqyf263/pet) and its simple, editable
snippet format, snip-it adds libraries, richer TUI navigation, shell
integration, themes, and optional self-hosted encrypted sync.

> Commands you run are executed through your shell exactly as stored after
> variable expansion. Snip-it is a snippet manager, not a sandbox or secrets
> manager. Only save and run commands you trust.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/eggstack/snip-it/main/packaging/install.sh | bash
```

Windows (inspect before running):

```powershell
irm https://raw.githubusercontent.com/eggstack/snip-it/main/packaging/install.ps1 -OutFile .\install-snip-it.ps1
Get-Content .\install-snip-it.ps1
& .\install-snip-it.ps1 -Component Snp
```

Or from crates.io (needs Rust 1.94+):

```bash
cargo install snip-it
```

The installer also takes `--server` for `snip-sync` and `--both`; see
[packaging/README.md](packaging/README.md) for pinned installs and the
verification/fallback contract.

## Quick start

**Store a snippet.**

```bash
snp new 'git push origin <branch=main>' --description 'Push a branch' --tags git,release
```

```
Command> git push origin <branch=main>
Snippet added
```

**See what you have stored.**

```bash
snp list
```

```
-----
Push a branch: git push origin <branch=main>
Tags: git, release
```

**Use it.** All three open the same fuzzy-search TUI: **run** executes the
snippet through your shell, **clip** copies it to the clipboard, **search**
inspects it. Typing `snp` on its own is a run, and it is the shortest way to
run a snippet.

```bash
snp          # run
snp clip     # clip
snp search   # search
```

Variables are prompted for at use time and come in three forms:

```text
ssh <user>@<host>                                 # prompt for both
git checkout <branch=main>                        # prompt, pre-filled default
kubectl config use-context <ctx=|_dev_||_prod_|>  # pet-compatible choice
```

## Scripting

`snp get` retrieves a snippet deterministically without opening the TUI or
executing it. Use it when a script needs a command:

```bash
snp get --query 'push a branch' --field command
```

```
git push origin <branch=main>
```

`--json` returns the whole record, including the expanded command and the
snippet's stable ID:

```bash
snp get --query 'push a branch' --json
```

```json
{
  "schema": 1,
  "id": "legacy-6e766362842b1bf257b5f65bc7e87fb4afcc6f11f8847f2a4ad1415a76d40155",
  "description": "Push a branch",
  "command": "git push origin <branch=main>",
  "expanded": "git push origin main",
  "tags": ["git", "release"],
  "library": "snippets",
  "library_id": ""
}
```

The full envelope is in
[docs/JSON_SCHEMAS.md](docs/JSON_SCHEMAS.md#get---json). `snp get` exits **3**
when nothing matches and **5** when a query matches more than one snippet
(default `--resolution unique`). For machine-readable listings use `snp list
--json` or `snp list --csv`. The full exit-code table is in
[docs/EXIT_CODES.md](docs/EXIT_CODES.md).

## What else it does

[docs/COMMANDS.md](docs/COMMANDS.md) lists every command. The ones worth
knowing before you start:

Most commands also answer to a short form, so `snp l` is faster to type than
`snp list`. The **Short** column shows the abbreviation; `snp --help` does not
list them.

| Feature | Command | Short | Detail |
|---------|---------|-------|--------|
| Run a snippet | `snp` | — | [command overview](docs/COMMANDS.md) |
| Keep snippets in separate libraries | `snp library create work` | `snp lib c work` | [user guide](docs/USER_GUIDE.md#libraries) |
| Print a snippet without running it | `snp select` | `snp sel` | [command overview](docs/COMMANDS.md) |
| Set favorites and folders without a TUI | `snp organize --id <id> --favorite` | `snp o --id <id> --favorite` | [user guide](docs/USER_GUIDE.md#scripting-with-snp-organize) |
| Delete a snippet without a TUI | `snp delete --query 'push a branch'` | — | [user guide](docs/USER_GUIDE.md#scripting-with-snp-delete) |
| Import from [pet](https://github.com/knqyf263/pet) | `snp import pet <file> --dry-run` | `snp i p <file> --dry-run` | [docs/PET_COMPATIBILITY.md](docs/PET_COMPATIBILITY.md) |
| Shell integration for bash, zsh, fish | `snp shell init bash` | `snp shell i bash` | [user guide](docs/USER_GUIDE.md#shell-integration) |
| Shell completions | `snp completions bash` | `snp g bash` | [user guide](docs/USER_GUIDE.md#shell-completions) |
| Coding agents (MCP) | `snp mcp instructions claude` | — | [docs/MCP.md](docs/MCP.md) |
| Premade snippet libraries | `snp premade list` | `snp p l` | [user guide](docs/USER_GUIDE.md#premade-libraries) |
| Self-hosted encrypted sync | `snp register --server <url>` then `snp sync run` | `snp reg --server <url>` then `snp y s` | [snip-sync/README.md](snip-sync/README.md) |
| Auto-sync after local edits | `snp sync config --auto-sync on` | `snp y c --auto-sync on` | [user guide](docs/USER_GUIDE.md#auto-sync) |
| Scheduled sync via cron | `snp cron` | `snp cr` | [user guide](docs/USER_GUIDE.md#automation) |
| Themes | press `e` in the TUI, or edit `themes.toml` | — | [user guide](docs/USER_GUIDE.md#themes) |
| Diagnostics | `snp doctor --library <name>` | — | [user guide](docs/USER_GUIDE.md#troubleshooting-and-recovery) |

Sync encrypts snippet content (description, command, tags) with AES-256-GCM
before sending it, and the server stores only ciphertext for that content. Sync
metadata, including snippet IDs, timestamps, device ID, and deletion markers,
travels in the clear. The server also sees your API key as a bearer token. See
[docs/THREAT_MODEL.md](docs/THREAT_MODEL.md) for the trust boundary.

## Configuration

Everything lives under `~/.config/snp/` (or `$XDG_CONFIG_HOME/snp/`). The
first write creates `snippets.toml`, `logs/`, and `.transaction/`; the rest
appear as you use the features. The API key for sync is kept in your OS
keychain, not in `sync.toml`.

[docs/USER_GUIDE.md#configuration](docs/USER_GUIDE.md#configuration) lists every
path and environment variable.

## Documentation

[docs/README.md](docs/README.md) indexes every document and marks which are
current contracts and which are archived snapshots.

| Start here | Subject |
|------------|---------|
| [docs/USER_GUIDE.md](docs/USER_GUIDE.md) | Task-oriented guide: libraries, variables, pet import, shell integration, themes, sync, auto-sync, recovery |
| [docs/COMMANDS.md](docs/COMMANDS.md) | Every command and its selection behavior |
| [docs/EXIT_CODES.md](docs/EXIT_CODES.md) | Stable exit codes 0–10 and their meaning |
| [docs/COMMAND_CONTRACTS.md](docs/COMMAND_CONTRACTS.md) | Per-command behavior, startup recovery, stdout/stderr split |
| [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md) | Sync trust boundary and what is not encrypted |
| [SECURITY.md](SECURITY.md) | Reporting a vulnerability and current posture |

Contributors and reviewers should start with
[architecture/overview.md](architecture/overview.md), which includes the module
map, cross-cutting invariants, and an index of 63 per-component deep dives.

## License

MIT. See [LICENSE](LICENSE).
