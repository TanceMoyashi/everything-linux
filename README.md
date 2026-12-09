# everything-linux (working name)

> Instant filename search for the Linux command line and AI agents —
> a resident index that stays fresh, so a file exists in search the
> moment it exists on disk.

**Inspired by [Everything](https://www.voidtools.com/) by voidtools.**
Everything's idea — a resident filename index, updated the instant the
filesystem changes, making name search effectively free — is superb,
so this project re-implements that idea from scratch for Linux CLI
use. Everything itself is freeware (not open source); this is an
**unofficial, original implementation** that shares no code with it
and is not affiliated with voidtools.

## Why

On a Linux server today, finding a file by name means `find` — a full
tree walk of 0.5 s to several seconds, every time. Index-based tools
(`plocate`) are fast but rebuild their database on a daily timer, so
the file you created a second ago is invisible. AI agents feel both
problems repeatedly: they re-run `find` again and again while
exploring, and they cannot find artifacts they just generated.

everything-linux keeps the index **in memory and continuously fresh**
with inotify, and exposes it through:

- a **CLI** with digested results (total count + a capped list, so a
  10,000-hit query cannot flood an agent's context), and
- an **MCP server** (stdio) with `search` and `stats` tools.

## Quick start

```sh
cargo build --release

# start the daemon (indexes $HOME by default; repeat --root to add trees)
./target/release/everything-linux daemon --root /home --root /srv/data

# search: space-separated AND substrings of the full path
./target/release/everything-linux search fastsh cargo
./target/release/everything-linux search ext:rs config
./target/release/everything-linux search --regex '.*\.toml$'
./target/release/everything-linux stats
```

Search syntax is a subset of the ES command-line syntax documented at
<https://www.voidtools.com/support/everything/command_line_interface/>:
whitespace = AND, `"quoted phrases"`, `ext:` filters, and a regex
mode. Two deliberate simplifications: plain terms match as substrings
of the **full path** (the original matches against the name unless
the term contains a path separator), and multiple `ext:` filters
union into one OR set (substring terms are ANDed).

## MCP

Run `everything-linux mcp` as a stdio MCP server; it forwards to the
daemon (which must be running, on the default socket path). Tools:

- `search` — `{query, limit?, regex?}` → digested results
- `stats` — index size, watched directories, freshness state

## Design notes

- The daemon holds entries (path, size, mtime, is-dir) in memory;
  file **contents are never indexed**.
- Freshness comes from recursive inotify watches. If the kernel
  watch budget (`fs.inotify.max_user_watches`) is too small for a
  tree, some directories cannot be watched — `doctor` reports the
  watched-directory count honestly rather than pretending coverage.
- A binary snapshot is kept under
  `~/.local/share/everything-linux/index.bin` so a restart starts
  from the last state and reconciles with a re-walk; a periodic
  re-walk (default 24 h, `--refresh-hours`) repairs any events that
  were missed, and an inotify queue overflow triggers one immediately.
- Pseudo filesystems (`/proc`, `/sys`, …) are out of scope: choose
  roots that hold real files.
- File names that are not valid UTF-8 are indexed under a lossy
  UTF-8 rendering of the path. They remain searchable in the static
  index, but byte-exact identity is not guaranteed, and live updates
  for such names can be missed (event handling works with the lossy
  rendering). Two different byte-level names that render to the
  same string share one index key. A known 0.1 limitation.
- If the same directory is visible at several paths (bind mounts),
  inotify reports it under one watch: updates are attributed to the
  most recently registered path, and the other aliases go stale
  until the next re-walk.

## Status

Phase 0.1 — daemon + CLI + MCP search, measured against `find` on
real trees. Query-syntax extensions (date/size filters, full boolean
logic) are deliberately left for later phases.

## License

Apache License 2.0. See `LICENSE` and `NOTICE`.
