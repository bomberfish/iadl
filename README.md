# iadl - The Internet Archive Downloader

`ia` downloads from archive.org as fast as your connection allows.

Every IA item lives on one or two storage nodes in the US, often with another
copy at an alternate location such as `dnNNNNNN.ca.archive.org`, and
`archive.org/download/` sends you to just one of them. `ia` asks the metadata
API which nodes are up, alternates included, and has
[aria2c](https://aria2.github.io/) pull from all of them at once, with
16 connections per node per file and several files in parallel. That's about
twice as fast as a single node at 8 connections (see [Speed](#speed)). Items
with a torrent come over BitTorrent by default, with live IA nodes as web seeds
alongside the swarm.

```
ia https://archive.org/details/some-item                 # pick files in a TUI
ia https://archive.org/download/some-item/disc1.iso      # just that file
ia -a -f flac some-item -d ~/music                       # every FLAC, no questions
ia --no-torrent -g '*.iso' some-item                     # direct, no BitTorrent
```

## Install

Download a binary for Linux, macOS or Windows from the
[releases page](https://github.com/bomberfish/iadl/releases) and put `ia` on
your `PATH`, or build it with `cargo install --path .`.

Either way you also need aria2:

```
brew install aria2             # macOS, or your distro's aria2 package
winget install aria2.aria2     # Windows
```

The macOS binaries aren't notarized. If macOS blocks a downloaded one, run
`xattr -d com.apple.quarantine ia`.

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
- On Windows, characters that filenames can't contain (`" * : < > ? \ |`) are
  %-encoded, the same way aria2 does it for torrents.
- Files that already exist at the expected size are skipped. `--overwrite`
  deletes them (and any `.aria2` control file) and fetches them again.
  Partial downloads with a `.aria2` control file resume, including after
  Ctrl-C.
- MD5 sums from the metadata are checked by aria2 after each download
  (`--no-verify` to skip).

## Speed

The defaults come from benchmarks against IA (a 495 MB file, run to
completion, which includes the slow finish where connections drop off):

| setting                                 | time  |
|-----------------------------------------|-------|
| 1 node, 8 connections, 16M pieces (old) | 75s   |
| 1 node, 16 connections, 1M pieces       | 52s   |
| both US nodes, 16 connections, 1M pieces| 35s   |
| US + Canadian nodes (current default)   | 28s   |

With the Canadian node included, every combination reached about 19 MiB/s,
which looks like the test connection's limit; US nodes alone took 46s. Which
nodes are fastest depends on where you are, so `ia` uses all of them and lets
aria2 shift work toward whichever is quickest.

On multi-file selections, 2 or more files in parallel gained another ~40%
over 1; 4 and 8 were no faster than 2, but 4 helps items with many small
files. None of these runs hit any errors or throttling, at up to 128
connections.

- `--nodes all` (default): every working node at once, including the
  alternate locations listed under `alternate_locations` in the metadata
  (`--no-alternates` to leave those out). aria2's adaptive URI selector
  favors the faster ones.
- `--nodes fastest`: speed-test each node for `-t` seconds (default 6) on the
  largest selected file, then use only the winner. Selections under
  `--speedtest-min` (128M) skip the test. The bytes fetched during the test
  aren't wasted: each node continues the destination file where the previous
  one stopped, and aria2 resumes from there. The MD5 check covers the joined
  file.
- `--nodes redirect`: let archive.org choose.
- `--node HOST`: use a specific host (repeatable).
- `-x` sets connections per node per file (default 16, aria2's maximum), `-j`
  sets files in parallel (default 4), `-k` sets the minimum piece size per
  connection (default 1M).

## BitTorrent

When an item has a torrent, `ia` fetches its `_archive.torrent` and downloads
the selected files through it. `--no-torrent` (or `t` in the picker, or
`torrent = false` in the [config file](#config-file)) downloads straight from
the storage nodes instead; `-T` turns torrents back on over either. IA's torrents carry web seeds baked in
when the torrent was made, and those often point at dead hosts. aria2 then
sits on them forever, so `ia` replaces them with the item's current nodes. This
is safe: the info-hash covers only the `info` dict, and `ia` checks that the
dict is unchanged byte for byte. Files that aren't in the torrent, or whose
size changed since it was made, are fetched directly instead. Placeholder files
that aria2 creates for unselected files are removed when the torrent finishes.
By default `ia` stops when done; `--seed-ratio R` keeps seeding.

That makes torrent mode a hybrid: aria2 pulls pieces from the IA mirrors and from any
peers at the same time.

A stopped torrent download resumes from aria2's record of finished pieces
(`<id>.aria2` next to the item folder). Only when files are already there
without that record, such as from an earlier direct download, does aria2 hash
them first. While a torrent download is unfinished, a direct download of the
same item (`--no-torrent`) leaves its files alone and says why.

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
  `IA_NODES`, `IA_NO_ALTERNATES`, `IA_TORRENT`, `IA_PROGRESS`,
  `IA_SUMMARY_INTERVAL`, `IA_COOKIE`, `IA_ARIA2C`. On/off ones take `1`/`0`,
  `true`/`false`, `yes`/`no` or `on`/`off`.

Exit status: `0` ok, `1` error, `2` usage, `3` some downloads failed,
`4` nothing selected, `130` interrupted.

## Config file

Defaults for any long option can go in `~/.config/iadl/config.toml`
(`$XDG_CONFIG_HOME/iadl/config.toml` if that's set). Keys are option names
without the dashes; `split-size` and `split_size` both work:

```toml
torrent = false            # direct downloads unless -T
dir = "~/Downloads/ia"
jobs = 6
nodes = "fastest"
aria2-opt = ["--max-overall-download-limit=40M"]
```

Flags on the command line win over environment variables, which win over the
file. A list (`aria2-opt`, `node`) set on the command line replaces the file's
list rather than adding to it. Options that pick files or change what a run
does (`all`, `glob`, `exclude`, `format`, `source`, `interactive`,
`overwrite`, `list`, `dry-run`) can't go in the file, since they'd silently
apply to every run. Unknown keys and bad values are errors that name the file.
`--config PATH` (or `IADL_CONFIG`) reads another file, and `--no-config`
ignores it.

## Restricted items

Credentials come from the `ia.ini` that the official Python tool's
`ia configure` writes (`~/.config/internetarchive/ia.ini`,
`~/.config/ia.ini`, `~/.ia`, or `$IA_CONFIG_FILE`). You can also pass
`--cookie "logged-in-user=...; logged-in-sig=..."`. `--no-auth` sends nothing.

## Progress and interrupts

Each running file shows its speed, connection count and ETA. The total line
shows overall speed, an ETA that includes queued files, and elapsed time.
ETAs use a smoothed speed so they don't jump around. Columns are sized to the
terminal (and follow resizes) so lines never wrap; narrow terminals show a
percentage instead of byte counts.

Like aria2c, `ia` also prints a timestamped report every 60 seconds that
stays in the scrollback, with a line per file when several are running.
`--summary-interval SECS` changes the interval (`0` turns it off), and in
`--progress plain` mode it sets how often progress lines are printed.

After a file finishes downloading, aria2 reads it back to check its MD5,
which can take several minutes for a very large file on a slow disk. The bar
shows `md5 check NN%` while this runs. Ctrl-C there skips the check: the file
is complete on disk, so `ia` marks it done instead of checking it all over
again on the next run.

aria2 answers `ia`'s status requests from the same loop that reads the disk,
so when the disk is slow or busy (another program extracting archives on the
same USB drive, say) it can go quiet. The total line then shows `waiting on
disk 12s` instead of freezing.

While `ia` runs, typed keys are not echoed, so they can't break up the
display; anything typed is discarded on exit.

Ctrl-C during a download stops aria2 gracefully, and running the same
command again resumes. Ctrl-C earlier (metadata, picker, speed test) exits
at once with status 130 and keeps whatever the speed test already wrote.

## How it runs aria2

`ia` starts a private aria2c with JSON-RPC on a random localhost port and a
random secret, in its own process group, tied to `ia`'s lifetime with
`--stop-with-process`. It adds each download over RPC and polls status to draw
progress. On Ctrl-C it asks aria2 to shut down gracefully so control files get
written and the next run resumes.

## License

MIT. See [LICENSE](LICENSE).
