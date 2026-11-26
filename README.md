# duet

Share one `cargo nextest` run between your terminal, a live web page and your coding agents.

- **Terminal:** nextest's own output, untouched.
- **Web page:** every run on this machine as a tile, with each test's stdout and stderr streaming live.
- **Agents:** short text digests and blocking commands instead of a wall of output.

Everyone looks at the same run. Notes, claims, kills and reruns made by one participant show up for the others, and the page shows what each agent has actually read.

It is local-first: one binary, one small background process, state under `~/.duet`. Unix only (macOS and Linux).

## Install

```sh
cargo install --path .
```

Requires `cargo-nextest`. Developed against 0.9.115.

## Use

Run your tests through duet instead of calling nextest directly. Everything after `run` goes to `cargo nextest run`:

```sh
duet run                      # same output as cargo nextest run, plus a link to the page
duet run -p db -E 'test(/migration/)'
duet open                     # print the link again and open the page
```

An agent in the same workspace follows the same run:

```sh
duet status                   # counts, failures, what is running, notes
duet wait                     # block until a failure, a note, or the end; print only what is new
duet failures                 # failures grouped by cause, each with a repro command
duet slowest                  # the tests that took longest, and their share of the test time
duet show t3                  # one test: failure, notes, tail of its output
duet tail t7 --until 'listening on'   # block until a line matches
duet artifacts t3             # the files a test left behind, and where they are on disk
```

Or the agent starts the run and you watch it on the page:

```sh
duet run --detach             # returns at once with the run id
duet wait --until done
```

A habitual `duet run cargo nextest run …` is understood: the repeated words are dropped instead of being taken as test-name filters.

Until the first test starts, a run is **building**: the page and `duet status` show the crate cargo is compiling, and the page opens the console. Once it ends, the time is split into build and tests, and a build that failed is called that, with the compiler's errors in `duet status`.

Without a terminal, `duet run` prints a digest instead of nextest's full output, and its exit code is nextest's. From a terminal, nextest's output is followed by a short comparison with earlier runs (what was fixed, what regressed, what is unstable) when there is one.

A test keeps the same handle (`t42`) in every run of its workspace, so "look at t42" means the same test for you and for an agent, today and tomorrow.

### The page

- **Runs:** the run in front fills the page. Beside it, the newest run of each workspace stays open and older ones fold to a line; click any to bring it to the front.
- **Grouping:** tests fold into groups that carry their counts. Choose what to group by above the list, or with `g`:
  - **cause:** failures that share a cause are one entry, so one broken helper is not forty rows. Messages that differ only in numbers count as the same cause.
  - **program:** by test binary, such as `mycrate::integration`, with how many of its tests failed.
  - **module:** by test binary, then by the module path in the test names (`ir::definition::walk`). Inside a module, rows show only the test's own name.
  - **nothing:** one flat list.

  A long list starts as an outline of folded groups; a short one starts open. The comparison, the suite view and the catalog group the same way.
- **Output:** find with next and previous, jump to the panic (`e`), and source locations such as `src/lib.rs:12:5` open in your editor (choose it under `?`). Lines printed by the test harness are hidden unless you ask for them, except what it reports about the failure itself.
- **Output, continued:** wrap or scroll long lines, and copy the output as shown.
- **Overview:** the summary gives the outcome in figures, then the failures per test program and the most common causes; clicking either one shows those tests in the list. The other tabs are the comparison, every test's duration (longest first), the suite, and nextest's console. A running run shows its rate and an estimate of the time left.
- **Closing a run** archives it, with an undo; nothing is deleted. Cancel, kill and delete ask first.
- **Keyboard and assistive technology:** everything clickable is reachable with Tab and activated with Enter or Space, `j`/`k` move through tests, and the page passes Lighthouse's accessibility audit in both themes. Narrow windows stack the panes.
- **Type:** the whole page is set in one monospaced face, as a terminal would be, with programming ligatures on. It uses the first coding font it finds installed (JetBrains Mono, Fira Code, Cascadia Code, Monaspace and others, then the system's monospace); under `?` you can pick another installed face, turn ligatures off, and change the text size.
- **In the background:** the tab icon shows the state of the run in front, and `notify` sends a desktop notification on the first failure and when a run ends.

### Working together

```sh
duet note t3 "this is the real one, the rest is fallout"
duet note "ignore the timeouts, the database is down"
duet claim t3                 # others see who is on it; --release to give it up
duet kill t7                  # terminate one hung test
duet cancel                   # stop the run, as Ctrl-C would
duet rerun --failed           # new run with only the failures, linked to the old one
```

The page has the same actions. Agents should set a name so they can be told apart: `duet --as reviewer status`, or `DUET_ACTOR=reviewer`.

### Comparing runs

Every run records the git branch, the commit and a hash of all uncommitted changes, shown as `main@1a2b3c4 +3 files ~9f2e41`. Each test is compared with its last known result in the same workspace:

- **fixed**: it failed before and passes now
- **regressed**: it passed before and fails now
- **unstable**: the result flipped although the code is identical
- **still failing**, **new**

```sh
duet diff                     # previous run against the newest
duet diff r3 r7               # any two runs: results, and which files changed between them
```

On the page, the compare tab starts from each test's own earlier result, whichever run that came from. That works even when two runs share no test, as when an agent runs one narrow selection after another. Any other run can be picked instead; the files that differ between the two fold away under their count.

Nothing is written to your repository. Uncommitted files are compared by content hash, commits by `git diff --name-only`.

### Runs are kept

A run is a permanent record. Closing it on the page (the `×`) only archives it: it leaves the default view, stays on disk, and keeps counting in every test's history. Deleting is a separate, explicit step.

```sh
duet archive --run r12        # put it away (the page's × does the same, with an undo)
duet runs --archived          # archived runs are listed on request
duet restore r12
duet delete r12               # removes the run and its output for good; its results stay in the history
```

The page has an `archived` button to show what was put away, with restore and delete on each run. `DUET_KEEP_RUNS` bounds how many runs stay on disk (default 500); past that, archived runs go first, then the oldest.

### Artifacts: files a test leaves behind

A test can leave files with its run: emitted code, a dump of the state it failed in, a table of measurements. Each test finds a folder of its own in `DUET_ARTIFACTS`:

```rust
if let Some(dir) = std::env::var_os("DUET_ARTIFACTS") {
    std::fs::write(std::path::Path::new(&dir).join("matcher.s"), &listing)?;
}
```

The folder exists and is empty when the test starts. It sits inside the run's own directory, so nothing is copied afterwards: the files are kept, archived and deleted with the run. Outside duet the variable is not set.

**Where things go.** A run has one artifact folder, `~/.duet/runs/r12/artifacts`, and inside it the folders follow the tests: the test program, one folder per module of the test's name, then the test.

```
artifacts/
  mycrate::integration/            the test program, as nextest names it
    codegen/                       one folder per module
      emits_a_matcher/             the test: this is its DUET_ARTIFACTS
        matcher.s
        metrics/size.json          anything below is the test's to arrange
```

So a file's place says which test it belongs to, whoever wrote it. A fixture, a build step or a harness that runs outside the test can file something under a test by writing to that path below `DUET_ARTIFACTS_ROOT`, which every process of the run has. In a file name a `/` is written `%2F`, a `%` as `%25`, and a name that is only `.` or `..` as `%2E` or `%2E%2E`. What matches no test is still kept and shown, as plain folders.

When nextest retries a test, the new attempt again starts with an empty folder: what the earlier attempt left moves into `try-1` (then `try-2`, …) inside it.

```sh
duet artifacts                # the tests of the run that left files, each with its folder
duet artifacts t3             # one test's files, with sizes
cat "$(duet artifacts t3 --path)/matcher.s"
```

`duet status` and `duet show` say when there are files. With `--json`, every file comes with its full path.

On the page, a test that left files has a **files** tab next to its output, and the run overview has an **artifacts** tab for the whole folder. Both are a file explorer: the folder tree on the left, with each test's folder marked by its result and handle, and the chosen file on the right.

- **Text** has line numbers and syntax highlighting for the usual languages and formats (Rust, C and C++, JavaScript, Python, Go, shell, SQL, TOML, YAML, JSON, XML, diffs, assembly, LLVM IR, MLIR and more). It tells comments, strings, numbers and keywords apart; it is not a parser. A captured log keeps its own colours.
- **JSON, JSON Lines and XML** open as a tree that unfolds, and switch to their text and back.
- **CSV and TSV** open as a table, and switch to their text and back.
- **Images** (PNG, JPEG, GIF, WebP, SVG) are shown; an SVG can also be read as text.
- Files written while a test is still running show up as they appear. "copy path" gives the place on disk, for an editor or another tool.

A test can write anything, so a file is never loaded as a page: HTML is shown as text, and nothing in a file can run in the browser.

### The catalog: every test and its history

duet keeps a catalog of the tests of each workspace. It learns them from nextest's own listing at the start of every run, so tests that have never run are in it too, and tests removed from the code are marked as gone. Each test's results across runs are kept in a small history file that outlives the runs themselves.

```sh
duet tests                    # every known test, with its state and latest results (P passed, F failed, T timed out)
duet tests migr --failing     # by name, or only the failing, --unstable, --never-run, --gone, --slowest
duet history t42              # one test across runs: when, result, duration, configuration, code
```

`duet history` marks every change of verdict, and says when it happened on identical code, which means the test is unstable rather than fixed or broken. On the page, `tests` (or `t`) opens the same catalog with filters and a per-test timeline; each line of a test's history opens that test inside that run, and a test's detail has a `history` button. The catalog is grouped by test program and module, each group showing how many tests it holds and how many are failing, so a suite of many thousand tests opens as a short outline.

### Large suites and partial runs

Nobody runs a very large suite in full every time, so duet tracks what each run covered and what the runs add up to.

- **Scope:** the nextest arguments are sorted into what they select (packages, `-E` filters, name filters, targets, partition, ignored tests) and how they build (features, Cargo profile, target, nextest profile). Every run shows it, for example `scope: packages db · filter test(/migr/) · configuration features=tls release`.
- **Configuration:** results are only compared between runs built the same way. A test that fails with `--features tls` is not "fixed" by a default-features run.
- **Suite:** `duet suite` reports the last result of every test across all runs of the workspace, per configuration, and how many of those results predate the code as it is now.

```sh
duet run -p db -E 'test(/migr/)'     # a slice
duet run --partition count:1/4       # another
duet suite                           # 12,340 tests known · 12,297 passing · 43 failing · 1,203 results predate the current code
duet suite --config 'features=tls'
```

Arguments are passed to nextest untouched, so every filter, feature and profile option works as usual. The repro command of a test keeps the build options of its run, and `duet rerun --failed` keeps everything except `--partition`, which would slice the selection a second time.

The broker is built to stay up across many such runs:

- Test output is stored on disk; memory holds only an index of it.
- Finished runs are kept as summaries and read back when someone opens them (about 40 ms for 10,000 tests).
- The page holds failures, running tests and fixes; passing tests are fetched a page at a time, and the filter box searches on the broker.

Measured on a 10,000-test workspace (Apple silicon, release build): a run takes about 40% longer than plain nextest when every test is trivially short (0.2 ms of wall time per test), `--no-stream` costs nothing measurable, queries answer in about 10 ms, and the broker settles near 100 MB with a restart taking 0.2 s. `DUET_KEEP_RUNS` sets how many runs are kept (default 500).

### Colour

A run always records full colour, however and wherever it was started. Showing it is up to whoever reads it: the page renders colour (16, 256 and 24-bit colours, backgrounds, bold, dim, italic, underline, strike and inverse), `duet show` and `duet tail` follow the terminal they print to, and a terminal that asks for no colour (`NO_COLOR`, `CLICOLOR=0`) gets a copy of the run with the colours taken out while the record keeps them.

To get colour out of programs writing into pipes, duet tells cargo, nextest and the tests that the reader is a full-colour terminal: `TERM=xterm-256color` unless a capable one is already set, `COLORTERM=truecolor`, `CLICOLOR_FORCE=1`, `FORCE_COLOR=1`, `CARGO_TERM_COLOR=always`, and no `NO_COLOR`. `NO_COLOR` in the shell that starts a run describes that shell's screen, not the record, so it does not turn this off.

```sh
duet --ansi never run         # leave the environment of cargo, nextest and the tests alone for this run
duet --ansi always show t3    # keep the escape sequences in the output
duet --ansi always tail t7
```

When reading, `--ansi auto` (the default) follows the usual terminal conventions: `NO_COLOR` turns colour off, `CLICOLOR_FORCE` or `FORCE_COLOR` turn it on even into a pipe, and otherwise escapes are kept on a terminal (unless `TERM=dumb` or `CLICOLOR=0`) and stripped elsewhere. An agent therefore gets plain text unless it asks. On the page, test output and the captured nextest console are always shown in colour. `--grep` and `--until` always match the visible text. Tests that compare the output of a colour-aware program against a snapshot can change under forced colour; `--ansi never` or `DUET_ANSI=never` turns it off.

### Scope

Commands act on the newest run of the workspace you are in (the git worktree root). Use `--run r5` for a specific run and `duet runs --all` to list every workspace. Add `--json` to any command for structured output.

## How it works

```
duet run ──┬─ cargo nextest run ── stdout: JSON events ──┐
           │        └─ each test via `duet __shim` ──────┼─► broker ─► page (SSE), CLI (HTTP)
           └─ stderr: nextest's own UI, to you and recorded  │     └─ ~/.duet/runs/rN/events.jsonl
```

- **Statuses** come from nextest's experimental `libtest-json-plus` output, which is independent of what nextest prints. Reporter options such as `--status-level fail`, `--final-status-level` or `--success-output never` only change the terminal: the broker still records every test and its output.
- **Live output** comes from a shim (`duet-shim`) that nextest launches every test through, set with Cargo's `CARGO_TARGET_<TRIPLE>_RUNNER`. The shim hands the test's stdout and stderr pipes to the `duet run` process, which copies them to nextest unchanged and to the broker, and then `exec`s the test. The test is still the process nextest spawned, so exit codes, signals, timeouts and leak detection are unchanged, and no helper process is created per test.
- **The broker** starts on the first `duet run` and keeps running. It never owns a test run: if it is down, tests run as usual without the shared view.
- **The contract** is the set of Rust types in `src/proto.rs` and the `Rec` enum in `src/broker/state.rs`. Under `~/.duet`, each run has `events.jsonl` (one line per change), `output.bin` (test output), `summary.json` and, if its tests left files, `artifacts/`; `inventory/` holds the last result of every test per workspace.

`duet broker status|stop|restart` manages the background process. The page is served on `127.0.0.1:7399` (`DUET_PORT` to change it, `DUET_HOME` to move the state).

## Security

The page can start and kill processes, so every request needs a token, an expected `Host` header and a same-origin `Origin`. The token lives in `~/.duet/broker.json` (mode 600) and in the link `duet open` prints; the socket that runs stream into is owner-only. Test output and artifacts can contain secrets and are stored unencrypted under `~/.duet/runs`. Artifact files are served as text, images or plain bytes with a policy that forbids scripts, only from inside the run's artifact folder, and links that point out of it are not followed.

## Limits

- From a terminal, nextest draws on a pseudo-terminal that duet passes on to yours and records. Its progress bars work as usual; a terminal with `TERM=dumb` gets the digest instead. The recorded console keeps what stayed on screen, not every redraw.
- Output order between stdout and stderr is by arrival time; two writes in the same instant can swap.
- Child processes and C code block-buffer when writing to a pipe, so their output can arrive late. Rust's own `println!` is line-buffered and streams promptly.
- A target runner set in `.cargo/config.toml` is replaced for the run. One set through the environment variable is chained.
- With `--no-capture`, test output is sent to stderr, because stdout carries nextest's JSON events. Combined with `--no-stream`, the two share stdout and a test that prints without a trailing newline can hide an event.
- Statuses distinguish passed, failed, timed out and skipped. nextest's JSON does not say which signal killed a test, so an abort shows as "failed without a panic message".
- The reason for a failure is read from the panic message, or, for a test that returned an error, from what the harness prints about it under `---- name ----` (libtest-mimic's format; libtest's `---- name stdout ----` is read the same way). With a harness that reports differently, the reason shown is the last line the test wrote.
- A run is **lost** when its `duet run` process goes away before nextest finishes: it was killed (an agent's command timeout, for example), or the broker was restarted mid-run. Results from then on are missing. For long runs from an agent, use `duet run --detach` and `duet wait`.
- After upgrading duet, run `duet broker restart` so the background process uses the new binary; do it between runs. Runs recorded in an older file format are discarded; when only the way a log is read has improved, the runs are kept and their summaries are rebuilt at that start.
- The suite overview treats any code change as making every earlier result stale. The catalog only learns tests of the binaries a run builds and lists.
- Output is kept up to 16 MB per test. Artifacts have no limit of their own: they take the room the tests give them, until their run is deleted or pruned.
- The page loads the first 2 MB of an artifact file and shows up to 20,000 lines of it; a JSON or XML file larger than that is shown as text. The whole file is on disk. YAML and TOML are highlighted but have no structured view.
- A test's folder comes from the shim, so a run started with `--no-stream` sets only `DUET_ARTIFACTS_ROOT`. What a test files under its own path is still found.
- The files a test left are counted when it finishes. What another process adds to its folder later shows in the explorer but not in the count.
- nextest's JSON output and the format of `events.jsonl` are both unstable. Old runs recorded in an earlier file format are discarded on upgrade.
