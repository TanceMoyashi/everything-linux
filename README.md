# tutto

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

tutto keeps the index **in memory and continuously fresh**
with inotify, and exposes it through:

- a **CLI** with digested results (total count + a capped list, so a
  10,000-hit query cannot flood an agent's context), and
- an **MCP server** (stdio) with `search` and `stats` tools.

## Quick start

```sh
cargo build --release

# start the daemon (indexes $HOME by default; repeat --root to add trees)
./target/release/tutto daemon --root /home --root /srv/data

# search: space-separated AND substrings of the full path
./target/release/tutto search fastsh cargo
./target/release/tutto search ext:rs config
./target/release/tutto search --regex '.*\.toml$'
./target/release/tutto stats
```

Search syntax follows a subset of the ES command-line syntax.
<https://www.voidtools.com/support/everything/command_line_interface/>

Whitespace means AND, `|` means OR, and `!` negates the following
predicate. NOT binds before AND, which binds before OR. Use `<...>`
to group expressions and double quotes to keep a phrase literal.
Regex mode treats the entire query as a single regular expression.

- `ext:` takes a list of extensions separated by semicolons or commas.
- `dm:` filters modified dates by local calendar day. Use `today`,
  `yesterday`, `YYYY`, `YYYY-MM`, or `YYYY-MM-DD`. Slashes also work
  as date separators. Years and months represent entire periods.
- `size:` filters byte sizes. It accepts integers or decimals with
  optional `b`, `kb`, `mb`, `gb`, or `tb` units based on powers of 1024.
  Decimal values round to the nearest byte.

Both `dm:` and `size:` support inclusive `A..B` ranges and the
comparisons `=`, `>`, `>=`, `<`, and `<=`. A bare value means equality
with the size or membership in the date period. For date periods,
`>` and `<=` compare against the end, while `<` and `>=` compare
against the start.

Two deliberate simplifications apply. Plain terms match substrings
of the **full path** (ES defaults to matching the name for terms
without a path separator). Multiple positive `ext:` filters within
one AND chain union their extensions. Negated filters are independent.

```sh
./target/release/tutto search '<config | settings> ext:rs ext:toml'
./target/release/tutto search 'dm:>=2024-02 !ext:log'
./target/release/tutto search 'size:1.5kb..2mb dm:yesterday..today'
```

## MCP

Run `tutto mcp` as a stdio MCP server; it forwards to the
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
  `~/.local/share/tutto/index.bin` so a restart starts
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

Phase 0.2 (version 0.2.1) adds `dm:` date filters, `size:` size filters,
and full boolean logic (AND, OR, NOT, and grouping) to daemon, CLI,
and MCP search.

## License

Apache License 2.0. See `LICENSE` and `NOTICE`.
