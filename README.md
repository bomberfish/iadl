# iadl - The Internet Archive Downloader

`ia` downloads from archive.org as fast as your connection allows.

Every IA item lives on one or two storage nodes, and `archive.org/download/`
sends you to one of them, which isn't necessarily the fast one. `ia` asks the
metadata API which nodes are up, speed-tests them, and hands the winner to
[aria2c](https://aria2.github.io/) with several connections per file and
several files at once. Items with a torrent can come over BitTorrent instead,
with live IA nodes as web seeds alongside the swarm.

```
ia https://archive.org/details/some-item                 # pick files in a TUI
ia https://archive.org/download/some-item/disc1.iso      # just that file
ia -a -f flac some-item -d ~/music                       # every FLAC, no questions
ia -T -g '*.iso' some-item                               # over BitTorrent
```

## Install

```
brew install aria2        # or your distro's aria2 package
cargo install --path .
```

## Targets

| target                                      | does                                  |
|---------------------------------------------|---------------------------------------|
| `https://archive.org/download/ID/path/file` | downloads that file                   |
| `https://archive.org/download/ID[/dir/]`    | opens the picker for the item (or dir)|
| `https://archive.org/details/ID`            | opens the picker                      |
| `ID`                                        | same as a details link                |
| `ID/path/file`                              | same as a download link               |
| `-`                                         | reads targets from stdin, one per line|

Direct storage-node links (`iaNNNNNN.us.archive.org/N/items/ID/...`) work too.
Paths that aren't in the item's file list, such as a member of a zip
(`ID/thing.zip/inner.txt`), are fetched through archive.org's redirect.

## Picking files

You get the picker when stderr is a terminal and you haven't passed a
selection flag. It draws on stderr, so stdout stays clean for pipes.

```
space/tab  toggle          a / n / i  select, clear, invert everything shown
/          fuzzy filter    f / F      cycle format filter
s          cycle sort      m          show IA metadata files
t          toggle torrent  enter      go (with nothing selected: the row under the cursor)
j k g G, arrows, pgup/pgdn, ^u ^d     move
q, esc     quit            ?          all keys
```

The filter uses fzf syntax: `'exact`, `^prefix`, `suffix$`, `!negate`.

Without the picker, these flags select files. They AND together, and each
flag can be repeated:

```
-a, --all            everything
-g, --glob GLOB      path glob, case-insensitive ('*.flac', 'disc1/**')
-e, --exclude GLOB   drop matches
-f, --format FMT     IA format substring, case-insensitive ('mp3' matches 'VBR MP3')
    --source SRC     original | derivative | metadata
-i, --interactive    open the picker anyway, with the flags as the preselection
```

## Where files go

- A single file from a download link goes to `DIR/<basename>`.
- Anything picked from an item goes to `DIR/<id>/<path>`, or `DIR/<path>` with
  `--no-item-dir`. This matches the torrent layout.
- Files that already exist at the expected size are skipped (`--overwrite` to
  re-fetch). Partial downloads with a `.aria2` control file resume, including
  after Ctrl-C.
- MD5 sums from the metadata are checked by aria2 after each download
  (`--no-verify` to skip).

## Speed

- `--nodes fastest` (default): tests each node for `-t` seconds (default 6)
  using the largest selected file, then uses the fastest. When the selection
  is under `--speedtest-min` (128M) there's no test; every node is used and
  aria2's adaptive URI selector sorts them out.
- `--nodes all` / `-b`: all nodes at once, with no test.
- `--nodes redirect`: let archive.org choose.
- `--node HOST`: use a specific host (repeatable).
- `-x` sets connections per node per file (default 8; IA throttles past
  that), `-j` sets files in parallel (default 4), `-k` sets the minimum split
  size.

## BitTorrent

`-T` (or `t` in the picker) fetches the item's `_archive.torrent` and downloads
only the selected files through it. IA's torrents carry web seeds baked in
when the torrent was made, and those often point at dead hosts. aria2 then
sits on them forever, so `ia` replaces them with the item's current nodes. This
is safe: the info-hash covers only the `info` dict, and `ia` checks that the
dict is unchanged byte for byte. Files that aren't in the torrent, or whose
size changed since it was made, are fetched directly instead. Placeholder files
that aria2 creates for unselected files are removed when the torrent finishes.
By default `ia` stops when done; `--seed-ratio R` keeps seeding.

When you don't use `-T` on an item that has a torrent, `ia` prints a one-line
hint. Turn it off with `--no-hints` or `IA_NO_HINTS=1`.

## Scripting

- `-l, --list`: list files. On a terminal you get an aligned table; otherwise
  TSV with `size, format, source, id/path`. The last column is a valid target:

  ```
  ia -l some-item | awk -F'\t' '$1 > 1e9 {print $4}' | ia -
  ```

- `-n, --dry-run`: resolve everything, including the speed test, then print
  an aria2 input file (or JSON with `--json`) and exit:

  ```
  ia -n -a some-item > list.txt && aria2c -i list.txt
  ```

- `--progress auto|bars|plain|json|none|aria2`: `json` writes NDJSON events
  (`start`, `progress`, `done`, `error`, `summary`) to stdout. `aria2` hands
  the terminal to aria2c's own readout.
- `-q`: errors only. `--color auto|always|never`; `NO_COLOR` is respected.
- `--completions bash|zsh|fish|elvish|powershell`
- Raw aria2 options: `--aria2-opt=--max-overall-download-limit=20M`, or
  anything after a bare `--`.
- These env vars stand in for flags: `IA_DIR`, `IA_CONNECTIONS`, `IA_JOBS`,
  `IA_NODES`, `IA_TORRENT`, `IA_NO_HINTS`, `IA_PROGRESS`, `IA_COOKIE`,
  `IA_ARIA2C`.

Exit status: `0` ok, `1` error, `2` usage, `3` some downloads failed,
`4` nothing selected, `130` interrupted.

## Restricted items

Credentials come from the `ia.ini` that the official Python tool's
`ia configure` writes (`~/.config/internetarchive/ia.ini`,
`~/.config/ia.ini`, `~/.ia`, or `$IA_CONFIG_FILE`). You can also pass
`--cookie "logged-in-user=...; logged-in-sig=..."`. `--no-auth` sends nothing.

## How it runs aria2

`ia` starts a private aria2c with JSON-RPC on a random localhost port and a
random secret, in its own process group, tied to `ia`'s lifetime with
`--stop-with-process`. It adds each download over RPC and polls status to draw
progress. On Ctrl-C it asks aria2 to shut down gracefully so control files get
written and the next run resumes.

## License

MIT. See [LICENSE](LICENSE).
