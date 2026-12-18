# tuber-rs

Rust client tools for [tuber](https://github.com/tuberq/tuber), a fast work queue server (beanstalkd-compatible).

This workspace contains three crates:

- **tuber-cli** — command-line client with JSON output, designed for scripting and AI agents
- **tuber-tui** — real-time terminal dashboard for monitoring queues
- **tuber-lib** — async client library: the protocol, tuber's extensions, and typed errors

## tuber-cli

An agent-friendly CLI for interacting with tuber/beanstalkd queues. Outputs JSON by default.

### Install

```
brew install tuberq/tuber/tuber-cli
```

Or build from source:

```
cargo install --path tuber-cli
```

### Usage

```bash
# Server stats
tuber-cli stats

# List all tubes
tuber-cli list-tubes

# Tube stats
tuber-cli stats-tube emails

# Put a job
tuber-cli put --tube emails "send user@example.com"

# Put from stdin
echo '{"user": "alice"}' | tuber-cli put --tube notifications

# A body is bytes, so a file needn't be text
tuber-cli put --tube thumbs < photo.jpg

# Tuber extensions: idempotent put, job groups, fan-in, concurrency limits
tuber-cli put --tube emails --idempotent welcome-42 "send welcome"
tuber-cli put --tube work --group batch-1 "shard 1"
tuber-cli put --tube work --after batch-1 "cleanup"
tuber-cli put --tube work --concurrency user-42 "resize avatar"
tuber-cli put --tube work --concurrency user-42:3 "resize avatar"   # up to 3 at once

# Many jobs, up to 1000 a command (tuber 0.18.0): one job per line of stdin,
# or per argument
tuber-cli put-batch --tube thumbs < jobs.txt
tuber-cli put-batch --tube work --group batch-1 "shard 1" "shard 2" "shard 3"

# Reserve a job
tuber-cli reserve --timeout 5

# Delete a job
tuber-cli delete 42

# Kick buried jobs (all, or one by ID)
tuber-cli kick 10 --tube emails
tuber-cli kick-job 42

# What failed, when and why, then retry only what a fix covers (tuber 0.31.0)
tuber-cli list-jobs emails buried
tuber-cli list-jobs emails buried --reason Net::ReadTimeout --after 2026-12-15T14:00:00Z
tuber-cli kick-buried emails 1000 --reason Net::ReadTimeout

# Peek at a job
tuber-cli peek 42

# Drain mode: reject new puts, let in-flight work finish
tuber-cli drain
tuber-cli undrain

# What's holding jobs back: a concurrency key's limit (tuber 0.22.0), a rate
# key's interval (0.24.0), or an unfinished group (0.23.0)
tuber-cli list-cons               # the keys with a limit set in the server
tuber-cli stats-con shopify
tuber-cli list-rates
tuber-cli stats-rate shopify
tuber-cli list-groups
tuber-cli stats-group batch-1     # and the buried jobs holding it up (tuber 0.34.1)

# The job an idempotency key names (tuber 0.23.0); exits 3 if there is none
tuber-cli stats-idp emails welcome-42

# Recurring schedules (tuber only): inspect them...
tuber-cli list-schedules --owner splat
tuber-cli stats-schedule splat rollup

# ...and replace an owner's whole set from a JSON file (- for stdin)
tuber-cli schedule-sync splat schedule.json

# Text output instead of JSON
tuber-cli stats --format text
```

Note that a reservation belongs to the connection that made it, and each
`tuber-cli` run is a new connection. The reservation is released the moment
the process exits, which is why there is no `tuber-cli bury`, `release` or
`touch` — nothing can follow `reserve` to finish the job. Use
[tuber-lib](#tuber-lib) (or one `nc` session) to reserve and finish a job
together; see `skill/SKILL.md`.

A job body that is UTF-8 comes out as `"body"`; one that isn't comes out
base64-encoded as `"body_base64"`, since a JSON string can't hold arbitrary
bytes.

`stats`, `stats-tube` and `stats-job` give every field the server sends. Where
the server sends a map, as in `stats-tube`'s `time-ready-within`, it's an object,
its keys in seconds: `jq '.time_ready_within["30"]'` is how many jobs started
within 30 seconds (tuber 0.25.0).

`list-jobs` gives each buried job's id, `buried_at`, `bury_reason` (`null` if it
was buried without one), counts and tags, oldest bury first, but not its body,
which `peek` gives. How many failed for each reason, and what one of them holds,
if that's JSON:

```bash
tuber-cli list-jobs emails buried | jq -r '.[].bury_reason' | sort | uniq -c
tuber-cli peek 42 | jq '.body | fromjson'
```

It lists up to 1000 jobs at once, and warns on stderr when there may be more.
For the next page, give the last job's `buried_at` as `--after`, until a page is
empty; jobs can be kicked or deleted between pages. `kick-buried` takes the
oldest first, and unlike `kick` it never takes delayed jobs. A reason comes from
the worker that buried the job: `tuber work` gives one, the Ruby gem from 0.19.0
can, and [tuber-lib](#tuber-lib) has `bury_with_reason`. Tuber gives its own to
the jobs it buries, such as `timeout`.

`list-cons` lists only keys with settings of their own. One that only jobs name
(`--concurrency user-42`) isn't listed, as there may be one per user, but
`stats-con user-42` shows it while it has jobs. An `interval` is in milliseconds.

Idempotency keys, group names and concurrency keys take letters, digits and
`- + / ; . $ _ ( )`. A colon is refused rather than sent, because tuber would
read `idp:series:123` as key `series` with a 123-second TTL: give a TTL with
`--idempotent-ttl`, and a concurrency limit as `--concurrency key:N`.

A put whose `--idempotent` key matches a buried job still exits 0 (the key did
its job), but warns on stderr, since that job failed:

- **`"state": "KICKED"`** (tuber after 0.31.0): the put kicked it, so it runs
  again, with its own body and not the one just put.
- **`"state": "BURIED"`**: nothing was queued, and nothing runs until that job is
  kicked or deleted, so a put from cron that keeps hitting it drops its work
  every time. Tuber up to 0.31.0 leaves any buried job so; a newer one, only a
  job whose body it can't read.

`put-batch` sends stdin's lines (empty ones skipped) or its arguments with
tuber's `put-batch`, in batches cut to the limits the server's `stats`
reports, so 20,000 lines go in 20 commands. Lines are sent as they're read: a
batch is what's already buffered when its first line arrives, so a slow
producer piped in isn't held up. Every job gets the same fields and
`--group`, `--after` and `--concurrency` tags; there's no `--idempotent`,
since one key would put the first job and dedup the rest. It prints the ids of
the jobs put, in order:

```json
{ "jobs": [{ "id": 41 }, { "id": 42 }, { "id": 43 }], "put": 3 }
```

Like the server, it stops at the first job refused, so what went in is always
the first jobs. It adds `refused`, tuber's reply, and `refused_at`, the line or
argument, counting from 1, that nothing from was put, and exits 5;
`tail -n +<refused_at>` resumes a file. A line over the server's
`max-job-size` stops it as `JOB_TOO_BIG` without being sent, since tuber would
refuse its whole batch without saying which line. If the connection fails part
way, the jobs confirmed so far are still printed before the error. Against
beanstalkd or a tuber before 0.18.0 nothing is sent, not even a `use`, and it
exits 5 with `UNKNOWN_COMMAND`: beanstalkd would read the batch's lines as
commands.

### Errors and exit codes

A failure prints one JSON object on stderr — `{"error": "NOT_FOUND",
"message": "NOT_FOUND"}` — or, with `--format text`, a line such as
`Error: NOT_FOUND`. `error` is tuber's own reply where there is one. The exit
code says which kind of failure it was:

| Exit | `error` | Meaning |
|---|---|---|
| 0 | | Success |
| 1 | `ERROR` | Anything else, such as a schedule file that won't parse |
| 2 | `INVALID_INPUT` | Bad arguments, refused before anything was sent |
| 3 | `NOT_FOUND` | No such job, tube or schedule entry; also `delete-batch` when any id wasn't found |
| 4 | `TIMED_OUT`, `DEADLINE_SOON` | A reserve that got no job |
| 5 | `DRAINING`, `OUT_OF_MEMORY`, `BAD_SCHEDULE`, … | Tuber refused the command; also `put-batch` when a job was refused (its output says which) |
| 6 | `UNREACHABLE`, `NO_REPLY`, `PROTOCOL_ERROR` | No server, or it stopped answering (30s) or made no sense |
| 6 | `NOT_UPGRADED` | A [URL](#over-http) answered with an HTTP error, which `message` gives: worth retrying on a 503, not on a 401 or 403 |
| 6 | `WRONG_PORT` | Tuber's queue port given as `http://`, or its HTTP port given without; `message` says how to give it |

### Recurring schedules

Tuber can fire jobs on a timer itself, so an app needs no scheduler process.
An app owns its entries under a name of its choosing (the *owner*) and
replaces the whole set in one sync; tuber's
[scheduling guide](https://github.com/tuberq/tuber/blob/main/docs/scheduling.md)
covers when and how. `schedule-sync` reads the set as a JSON array:

```json
[
  {"name": "rollup", "tube": "splat.maintenance", "cron": "5 * * * *",
   "idp": "rollup", "con": "maintenance", "pri": 1024, "ttr": 120,
   "body": {"class": "HistogramRollupJob", "args": []}},
  {"name": "retention", "tube": "splat.maintenance",
   "cron": "0 2 * * *", "zone": "Australia/Melbourne", "con": "maintenance",
   "body": {"class": "DataRetentionJob", "args": []}},
  {"name": "monitor", "tube": "splat.checkins", "every": 60,
   "idp": "monitor", "catchup": "never", "body": "monitor"}
]
```

| Field | |
|---|---|
| `name`, `tube`, `body` | Required. A string body is put verbatim; a JSON object or array is put as written, less whitespace. |
| `cron` + optional `zone` | 5-field cron or `@daily`-style macro, in an IANA zone (default UTC) |
| `every` + optional `offset` | Seconds, or `"10m"`/`"1h"`/`"1d"`, aligned to the Unix epoch |
| `spec` | The spec as tuber reads it, instead of the two above |
| `pri`, `delay`, `ttr` | As for `put`; default 65536, 0, 120, as tuber-ruby and `put` have them |
| `idp`, `con`, `grp`, `aft` | The tag's value, as on the wire: `"rollup"`, `"maintenance:2"` |
| `catchup` | After downtime: `"once"` (default), `"never"` (or `false`), or a number of seconds |

Exactly one of `cron`, `every` and `spec`. An unknown field is an error, so a
misspelled `zone` can't silently run an entry in UTC.

The set **replaces** the owner's entries: any the file leaves out are deleted.
An empty file is refused unless you pass `--allow-empty`, which is how you
remove them all. If tuber refuses one entry (an unknown zone, a cron that never
matches), the sync is aborted, nothing changes, and the run exits 5 naming the
entry. Sync at deploy or boot; don't re-sync an app's owner by hand, or its
next boot will undo it.

### Options

| Option | Default | Description |
|---|---|---|
| `-a, --addr` | `$TUBER_URL`, `$TUBER_ADDR`, `$BEANSTALKD_URL`, or `localhost:11300` | Server address: `host:port`, `host`, `:port`, `unix:<path>`, or a [URL](#over-http) |
| `-f, --format` | `json` | Output format: `json` or `text` |

`TUBER_URL` is the same variable the Ruby gem reads, so one setting points every
client at the same server. Despite the name it takes a bare address too, as `-a`
does; the Ruby gem doesn't take a URL yet. `TUBER_ADDR`, the name tuber-cli and
tuber-tui used before, still works.

### Over HTTP

A tuber started with `--http-port` (0.30.0) can be reached through a web
proxy such as Caddy, which can add TLS. tuber-cli and tuber-tui both take:

| Address | Connects to |
|---|---|
| `http://host[:port][/path]` | port 80 unless given |
| `https://host[:port][/path]` | port 443 unless given |

```bash
tuber-cli -a http://localhost:8080 stats
tuber-cli -a https://queue.example.com stats
tuber-cli -a https://example.com/client1/tuber stats   # behind a prefix
```

- **The path** is the whole path to ask on, `/tuber` unless given. Where a proxy
  puts tuber under a prefix, include both: `/client1/tuber`. The proxy has to
  take the prefix off again, as Caddy's `handle_path /client1/*` does.
- **The proxy** has to pass the upgrade on. Caddy's `reverse_proxy` does as it
  is.
- **Certificates** are checked against the public authorities. For a private
  one, such as Caddy's `tls internal`, name its root certificate in
  `SSL_CERT_FILE`, which is then trusted instead of them.
- **Logging in** isn't supported yet, so a proxy that wants a credential answers
  `401`. tuber-tui stops polling a server that answers `401` or `403`.

## tuber-tui

A real-time terminal dashboard for monitoring tuber queues.

![tuber-tui](screenshots/tuber-tui.gif)

### Features

- Live server stats: version, uptime, connections, memory and disk headroom, drain status, a red `WAL FAILED` when persistence has stopped and puts are being refused, and a red `REFUSING PUTS` when tuber has refused jobs for want of memory or disk since the poll before (tuber 0.28.0). Disk headroom is of what puts can use, as tuber's `/status` counts it: the limit less one WAL segment, which tuber keeps back for deletes
- Per-tube job counts in fixed, colour-coded columns — ready, urgent, reserved, delayed, held, buried — beside a log-scaled bar sizing each tube against the busiest
- Throughput rates: puts/s, reserves/s, deletes/s, and the two ways a reserved job goes back to the queue without its worker saying so: timeouts/s (its TTR ran out) and disconnects/s (its worker's connection closed; tuber 0.17.0-dev.4 and later). Puts, reserves and deletes count jobs, batched or not. A `reserve-batch` counted 1 however many jobs it handed over until tuber 0.18.0, which counts each, so reserves/s jumps on upgrading wherever workers batch
- How long each tube's longest-waiting job has waited, in yellow while the tube is short of workers: it has had a job that could start, and no worker free to take it, so more workers would help (tuber 0.26.0)
- A detail pane for whichever tube the cursor is on: how long its quick jobs and its slow ones run, percentiles of run times and waits, oldest job ages, bury rate, `idp:` dedups (a dedup against a buried job in red), jobs requeued by a timeout or a disconnect, watcher counts
- Server totals as a footer row on the table, selectable like a tube to turn the pane over to the server
- How busy the server's threads and its queue engine were over the last minute, and past 70%, what tuber's docs say would help: another thread (`--threads`), or batches when the engine, which runs on one thread, is near 100% (tuber 0.35.0)
- A band across the selected row, so a tube's numbers can be followed to the end of a long table. It is pale on a light terminal and slate on a dark one, and on macOS it switches with the system appearance when the terminal's theme follows it
- Queue growth indicators
- Buried job highlighting, and a list of a tube's buried jobs with when and why each was buried and what it holds, to retry only those that failed for one reason, or retry or delete them one by one (tuber 0.31.0)
- A red count of the groups a buried job holds up, beside the buried total: their `aft:` jobs wait until it's kicked or deleted, and `tuber-cli stats-group` names the buried jobs (tuber 0.34.1)
- Auto-reconnect on connection loss
- Several servers at once, switched with `←` `→` or their number, each polled in the background so one in trouble shows in the server list while you watch another

The detail pane follows the cursor. Over a tube it breaks down that tube's jobs,
runtimes, oldest ages and clients:

![tuber-tui with a tube selected](screenshots/tuber-tui-tube.png)

Move onto the `server` footer row and the pane turns over to server-wide totals —
memory, disk, WAL and TOAST headroom, jobs refused for want of room (tuber
0.28.0), recurring schedules, command counts, host.
From tuber 0.18.0 a `batches` line under the command counts says how many
`put-batch`, `reserve-batch` and `delete-batch` commands carried them, once a
client has sent one.
A `con` line for each concurrency key with a limit set in the server (tuber
0.22.0), and a `rate` line for each rate key with an interval (0.24.0), say what
the key allows and how many ready jobs it has, which is usually why a worker is
idle while jobs wait. The two share a line when they have the same name, and a
key paused with `limit=0` comes first:

```
con      imports  PAUSED · 0 running · 12 ready
rate     mailgun  2 ready · every 500ms
con+rate shopify  1/4 running · 2 ready · every 10.0s · next in 4.2s
```

Memory headroom counts schedule entries as well as job bodies, since tuber
charges both to `--max-jobs-size`:

![tuber-tui with the server row selected](screenshots/tuber-tui-server.png)

### Install

```
brew install tuberq/tuber/tuber-tui
```

Or build from source:

```
cargo install --path tuber-tui
```

### Usage

```bash
tuber-tui                        # connects to $TUBER_URL or localhost:11300
tuber-tui staging.example.com    # custom host
tuber-tui :11301                 # custom port
tuber-tui -a :11301              # or -a/--addr, as tuber-cli takes it
tuber-tui https://q.example.com  # through a proxy, or unix:/run/tuber.sock
tuber-tui -i 0.5                 # faster polling (0.5s)
tuber-tui hetz01 hetz02 staging  # several servers: 1, 2 and 3
TUBER_URLS=misc01,hetz01 tuber-tui  # or list them in the environment
```

| Option | Default | Description |
|---|---|---|
| `[HOST]...` positional | `$TUBER_URLS`; else `$TUBER_URL`, `$TUBER_ADDR`, `$BEANSTALKD_URL`, or `localhost:11300` | Server addresses, one per server to watch, each as tuber-cli takes it (same lookup too). `-a/--addr` may be repeated instead |
| `-i, --interval` | `1.5` | Poll interval in seconds, more than 0 and at most 86400 |

### Keys

| Key | Action |
|---|---|
| `↑` `↓` / `k` `j` | Move the cursor over the tubes, then the server row |
| `←` `→` / `h` `l` | Switch to the previous or next server, when watching more than one |
| `1`–`9` | Switch to that server |
| `p` | Pause the selected tube — prompts for a duration |
| `u` | Unpause the selected tube immediately |
| `K` | Kick the selected tube — prompts for how many jobs |
| `f` | Flush the selected tube — prompts for `buried` or `all` |
| `b` | List the selected tube's [buried jobs](#buried-jobs) (tuber 0.31.0) |
| `s` | Cycle sort: by name (default), then by size |
| `e` | Show/hide empty tubes (no jobs in any state) |
| `q` | Quit |

The last row of the screen lists the keys that do something where the cursor
is, so on the server row it leaves out the ones that act on a tube. The prompts
open in that row, and a command's result shows there for a few seconds before
the keys come back.

Empty tubes are hidden on startup, since most tubes on a busy server are empty
most of the time. The key row reports how many are out of view — `e show 11
empty` — and `e` brings them back. It shows the current sort beside `s` too.

Kick is `K` rather than `k`, which is already the vim-style cursor movement.
A single `kick` moves buried jobs whenever the tube has any, and only falls
through to delayed once there are none — one state per command, never both, so
a bound larger than the buried count does *not* spill into the delayed jobs.
The prompt therefore opens prefilled with everything one kick can move, and its
hint names the state as well as the number — ` = 42 buried` — so it is clear
which pile is about to move. Clearing a backlog is `K` then Enter; a smaller
bound is a matter of typing over the prefill. A tube with neither buried nor
delayed jobs refuses the prompt rather than opening one that could only report
`kicked 0`.

Flush is the counterpart: `K` retries a backlog, `f` throws it away. The prompt
opens *empty*, unlike kick's prefill — typing the scope word is the deliberate
act, because the server only ever answers `FLUSHED <n>` and there is no undo.
`buried` deletes only the buried jobs; `all` deletes every job in the tube,
including ones a worker currently holds reserved, and ignores a pause. Prefixes
are enough, so `b` and `a` do. The hint reads the plan back from the live
snapshot — ` = delete 23 buried`, ` = delete 1943 jobs (12 reserved)` — so the
reserved count is in front of you before Enter. A scope with nothing in it
shows ` = nothing to delete` and Enter does nothing; a tube with no jobs at all
refuses the prompt.

Pause durations are seconds by default, matching `tuber-cli pause --delay`.
`m` and `h` suffixes scale from there, so `90`, `5m` and `2h` are all valid, and
`0` unpauses. A paused tube carries a `PAUSED 12m` badge showing the time left,
and stays on screen even when it has drained and empty tubes are hidden — a
paused tube at zero is exactly the one you need to see.

### Buried jobs

`b` on a tube with buried jobs lists them in place of the tubes: when each was
buried and why, how many times it has been reserved, and how many times buried.
It needs tuber 0.31.0.

```
 emails · 53 buried ─────────────────────────────────────────────── [1-8 of 53]
 41 Net::ReadTimeout · 7 ActiveRecord::ConnectionTimeoutError · 2 more reasons
 id  buried at (UTC)      reserves  buries  reason
▌ 1  2026-12-15 17:13:46         1       1  Net::ReadTimeout
  2  2026-12-15 17:13:46         1       1  Net::ReadTimeout
  3  2026-12-15 17:13:46         1       1  no reason
 ↑↓  Enter contents  r only this reason  K kick  A kick all  Esc back  q quit
```

| Key | Action |
|---|---|
| `↑` `↓` / `k` `j`, `PgUp` `PgDn`, `Home` `End` | Move the cursor |
| `Enter` | Open the selected job, to see its contents |
| `r` | List only the jobs with the selected job's reason, or all of them again |
| `K` | Kick the selected job — asks first |
| `A` | Kick all the jobs listed, oldest first — prompts for how many |
| `Esc` / `b` | Back to the tubes |

So once a bug is fixed, `K` on one of the jobs it failed tries that one. If it
works, `r` lists the rest that failed the same way, and `A` kicks those and
leaves the others buried. `A` shows how many there are, and waits for you to type
a number. Neither key kicks delayed jobs, as `K` on the tube does when there are
no buried ones.

The server lists the oldest 1000. With more, the heading says how many there
are, and a kick can still take them all. The list is refreshed every three
seconds, or at the poll interval if that's longer, and straight after a kick.

`Enter` shows the selected job in place of the list: when and why it was buried,
how often it has been tried, and what it holds. JSON is indented, and anything
else is shown as it is, with control characters escaped.

```
 emails · job 42 ───────────────────────────────────────────────────────────────
 buried    2026-12-15 17:13:46 UTC
 reason    Net::ReadTimeout
 tried     1 reserve · 1 bury
 contents  60 bytes

 {
   "job_class": "WelcomeJob",
   "arguments": [
     "gid://shop/User/1"
   ]
 }
 ↑↓  PgUp PgDn scroll  K kick  d delete  Esc back to the list  q quit
```

| Key | Action |
|---|---|
| `↑` `↓` / `k` `j`, `PgUp` `PgDn`, `Home` `End` | Scroll |
| `K` | Kick this job — asks first |
| `d` | Delete this job — asks first, and takes a `y`, as there's no undo |
| `Esc` / `Enter` / `b` | Back to the list |

After a kick or a delete, the list is back with the cursor on the next job.
Neither touches a job that's no longer buried, as someone may have just retried
it. Only the first 256 KB of a bigger job is shown.

### Several servers

Give more than one address and tuber-tui watches them all. Or list them in
`TUBER_URLS`, separated by commas, spaces or both, which tuber-tui reads when
no address is given, before the single-server variables. It is tuber-tui's
alone: tuber-cli and the Ruby gem each talk to one server, and `TUBER_URL`
keeps meaning one address to all of them. A `TUBER_URLS` that is set but empty
is passed over, as a blank `TUBER_URL` is.

The top bar's title becomes a numbered list of the servers, in the order given,
with the one on screen in bold. Each is called by the name it reports (`--name`
or `TUBER_NAME` on the server), and the line under the title gives the address
of the one on screen:

```
 tuber-tui v0.32.0  1 booko │ 2 gr │ 3 c2a2-tuber │ 4 hetz01:11332
 tuber 0.19.0 — misc01:11300 | up 17h 2m | conns: 155 ...
```

A server is called by its address instead before its first `stats`, when it
has no name, or when another server you're watching reports the same name, so
no two entries look alike; the line under the title then gives the name, if it
has one. A disconnected server keeps the name it last reported. A name longer
than 16 characters is cut, with an ellipsis.

Every server is polled all the time, not only the one on screen, so switching
shows its rates at once. A server off screen is dimmed while it is healthy, and
coloured when it is not: red when it has no connection, its WAL has failed, or
it is refusing jobs for want of room, yellow when it is draining or its memory or disk is past the top bar's warning
level. Each server keeps its own cursor; the sort and the empty-tube toggle are
shared. A prompt stays with the server it was opened on, so the switching keys
do nothing while one is open, and a command's result that arrives after you
have switched away is prefixed with the server it came from. Short of room, the
list drops the port when every server called by its address shares it, then the
version.

### Layout

```
+------------------------------------------------------------------------+
| tuber-tui v0.32.0 - hetz01:11300                                       |
| tuber 0.13.0 - gr | up 41m | conns: 105 (producers:68 workers:35 ...)   |
| Mem: 77.7% (875.4MB / 1.1GB) | TOAST: 75% live | Disk: 57.1% (1.1/2.0G)|
+------------------------------------------------------------------------+
|              total     ready  urgnt  resvd  delay buried  size    wait |
|     book    10.1K —     9.9K      ·      ·      ·    145  ███████░  51s |
|   covers     1.6M ⇊     1.6M      ·    124     23      · ████████ 4m12s |
|     work      907 ↓      109    780      4     14      ·  ████░░░░   9s |
|             ────────────────────────────────────────────               |
|▌   server     1.9M       1.9M    988    343     17   1.0K              |
+------------------------------------------------------------------------+
| Throughput: 0.2 puts/s  16.5 reserves/s  177.7 deletes/s  (2.2M total) |
| Timeouts: 0.0/s  Disconnects: 0.0/s  Buried: 1043 total                |
| covers ----------------------------------------------------------------|
| jobs     1.6M ready · 124 delayed · 23 buried                          |
| runtime  79ms for 75% · 862ms for 25% · 100ms p50 · 1.3s p95           |
| oldest   4m12s ready · 2s reserved · 1m3s delayed · 2d3h buried        |
| waiting  1.2s p50 · 3.1s p95 · short of workers · 0.02/s buried        |
| requeued 4 timeouts · 2 disconnects                                    |
| clients  3 using · 5 watching · 0 waiting · 1.2M reserves              |
| ↑↓  p pause  K kick  f flush  s sort: name  e show 11 empty  q quit    |
+------------------------------------------------------------------------+
```

Every job state has a fixed column, right-aligned and coloured, so a count can
be read down the screen as well as across — a state holding nothing shows a dim
`·` rather than closing the gap and shifting the columns after it. The header
labels are drawn in their state colours, so they double as the legend. Every
state keeps its column whether anything is using it or not: the columns were
once chosen per frame from what had jobs in it, which held them still down the
screen but moved them between polls — a tube's last delayed job finishing
dropped the `delay` column and slid every number after it sideways, on a display
that repaints every second and a half. Fixed columns that are sometimes empty
beat columns that move.

The bar sizes each tube against the busiest one on screen, log-scaled, so a tube
holding one job draws one cell and the lengths are comparable down the column.
Its fill is split linearly between the states, so the colours read as the real
mix — a handful of buried jobs in a large queue correctly claims no cell, and the
red count column is what makes it visible.

The `wait` column is how long the tube's longest-waiting ready job has been
ready. It's yellow while the tube is short of workers. A long wait that isn't
yellow is one more workers wouldn't help: a `con:` or `rate:` key or a pause is
holding the jobs back. In the pane, `runtime` is how long workers hold the
tube's jobs, and if they're of more than one kind, such as quick ones with
nothing to do and slow ones with real work, how long each takes and its share
of the jobs. `waiting` is how long jobs wait for a worker, and says so when the
tube is short of them.

Those need tuber 0.25.0, and 0.26.0 for being short of workers. From an older
server, or beanstalkd, the last column is `ewma`, the average run time, and the
pane has the figures that tuber has had for longer.

The `server` row carries the whole server's totals in those same columns. They
are the server's own figures rather than the sum of the rows above, which would
change as you scroll or as `e` hides and shows tubes. It takes the cursor like a
tube: select it and the pane below describes the server instead — rates, memory
and disk headroom, the WAL and TOAST counters, and anything the server has had
to repair. `p`, `u` and `K` have no tube to act on there and say so.

The pane's lines are in reading order, so a terminal too short for all of them
keeps the ones you would have read first and reports the rest in its heading.

The top bar keeps only what you would want to be interrupted by while watching
something else: which server, how long it has been up, who is connected, and how
much memory and disk is left. CPU, RSS, the WAL and TOAST breakdowns and the
server-wide job counts all moved to the `server` row and its pane, which is
where there is room for them.

The frame is titled with the server's name, and without one with the address the
client dialled, which is otherwise on the line under the title. That is
deliberate: the `host` line in the server's pane is the server's *own* view of
where it is running — `hostname`, `os` and `platform` straight from `stats` — and
inside a container `hostname` is the container ID, so it identifies the
container rather than the machine. Set `--hostname` on the container if you want
that line to say something recognisable.

On a narrow terminal the bar gives way first, then the timing suffix, then the
name truncates. The counts and the total are the only numbers on a row that
appear nowhere else on screen, so they are never traded away.

## tuber-lib

The async client the other two are built on, for a worker that reserves and
finishes jobs on one connection. It isn't on crates.io yet:

```toml
tuber-lib = { git = "https://github.com/tuberq/tuber-rs" }
```

```rust
use tuber_lib::{tag, Reserved, TuberClient};

let mut client = TuberClient::connect("localhost:11300").await?;

// Produce
client.use_tube("emails").await?;
let tags = [tag::idp("welcome-42")?, tag::concurrency_limit("user-42", 3)?];
let put = client.put_tagged(1024, 0, 120, b"send welcome", &tags).await?;

// Consume
client.watch_only("emails").await?;
loop {
    match client.reserve_with_timeout(5).await? {
        Reserved::Job(job) => match handle(&job.body).await {
            Ok(()) => client.delete(job.id).await?,
            Err(_) => client.release(job.id, 1024, 30).await?,
        },
        Reserved::TimedOut => continue,
        // A job this connection holds is about to run out of TTR.
        Reserved::DeadlineSoon => _ = client.touch_all().await?,
    }
}
```

`connect` also takes `unix:<path>`, and `http://` and `https://` URLs as
[above](#over-http). `https://` needs the crate's `tls` feature, which is off by
default.

`put_batch` puts up to 1000 jobs with one command, each a `BatchJob` with its
own fields and tags, and returns the results of those put and, if one was
refused, why: the server stops there. `put_batch_limits` gives the server's
limits, and `None` from beanstalkd or a tuber before 0.18.0, where
`put_batch` sends nothing and returns `UnknownCommand`.

`bury_with_reason` says why a job failed, as one word such as an error's type.
Tuber before 0.31.0 and beanstalkd take no reason, and there it buries the job
without one. `list_buried` and `kick_buried` find and retry the jobs buried for
a reason.

Errors are `tuber_lib::Error`. Tuber's refusals (`NotFound`, `Draining`,
`InternalError`, …) leave the connection usable. An I/O error, a timeout (30
seconds per reply by default; see `set_timeout`) or a reply the client can't
read closes it, handing back any job it held; `is_fatal()` says which, and
every later call fails with `Closed` until you connect again. `will_persist()`
says when connecting again won't help either: a proxy answered `401` or `403`,
or the address is wrong. A put answered
`InternalError` wasn't queued but may come back after a tuber restart, so retry
it with an `idp:` key.

## Requirements

- A running [tuber](https://github.com/tuberq/tuber) server (or any beanstalkd-compatible server)
- Rust 1.88+ (for building from source)

## License

MIT
