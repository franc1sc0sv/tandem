# Logs and the audit journal (T-376)

Two records of what an agent did, with different jobs.

| | Text log | Audit journal |
|---|---|---|
| Files | `tandemd.log`, rolled `tandemd-<yyyymmdd>-<hhmmss>.log[.gz]` | `journal/journal-YYYY-MM-DD.jsonl[.gz]` |
| For | A person reading a stream | Audits and reconstructing an incident |
| Loses lines | `TRACE`/`DEBUG`/`INFO` under a burst, by design (T-367); never `WARN`/`ERROR` | Never silently: any loss is counted and written as a `journal_gap` record |
| Content | Free text | One JSON record per state change |

Both live in `<data>/logs/`: macOS `~/Library/Application Support/Tandem/logs/`, Windows
`%APPDATA%\Tandem\logs\`.

## Record format

One JSON object per line:

```json
{"ts":"2026-12-10T14:30:00.123Z","mono_ns":8123456789,"seq":42,"boot":"a1b2c3d4e5f60718",
 "machine":"a","os":"macos","version":"1.0.2","event":"focus.changed","f":{"epoch":7,"owner":"b","cause":"peer_claim"}}
```

- `ts`: UTC, millisecond precision, fixed width (text order is time order).
- `mono_ns`: monotonic nanoseconds since the agent started; immune to clock changes.
- `boot`: random id of this run of the agent. `seq` restarts at 1 with each `boot`.
- `seq`: assigned by the writer thread, so it has no holes inside a boot. A hole means part of
  the file is missing (a torn write after a crash, a deleted file). A queue overflow shows as a
  `journal_gap` record (`lost`, `cause`) instead.
- `f`: the event's fields.

### Events

| Event | When |
|---|---|
| `agent.start`, `agent.exit` (code, kind, reason), `agent.panic` | Process life; the last two are written durably (synced) before the process ends |
| `focus.changed` | The keyboard/mouse owner changed: `owner`, `previous`, `epoch`, `peer_epoch`, `cause` (`local_input`, `peer_claim`, `peer_grant`, `peer_state`, `declared`, `link`, `hub`) |
| `input.session.start` / `.end` (role, reason), `input.session.status` | Input sessions |
| `input.focus.enter` / `input.focus.leave` | The keyboard/mouse focus went to / came back from the other machine (T-385): `cause` (`edge`, `settle`, `emergency`, `peer_restart`, `link_lost`, `grab_refused`, `layout`), `edge`, `local_screens`, `remote_screens`. Emergency exit: Ctrl+Alt+Esc |
| `input.grab`, `input.cursor.warp` (macOS), `input.cursor.force` (Windows: force/repair/nudge/gave_up), `input.hooks.reinstall` (Windows), `input.lock`, `input.problem`, `hub.changed` | Capture and cursor |
| `link.up`, `link.suspect`, `link.recovered`, `link.dead`, `link.active`, `stall.local_ping` | Link manager |
| `peer.status`, `peer.power`, `peer.lost`, `peer.back` | The other machine |
| `txn.requested`, `txn.started`, `txn.step` (monitor input switches and their DDC result are steps), `txn.committed`, `txn.failed`, `txn.outcome` | Transactions: power, monitor switches, scenes |
| `scene.state`, `monitor.state`, `module.changed`, `desk.changed` (diff summary), `permission.changed` | Configuration and observed state |
| `display.state`, `display.builtin` | Displays this machine turns off/on or mirrors |
| `window.rescue` | Windows moved off a hidden screen and back |
| `stall` | The T-367 watchdog's reports |
| `clipboard.session` | Clipboard task start/end |
| `tunnel.open`, `tunnel.close`, `tunnel.exec` (program only, never arguments or environment) | Tunnels |
| `latency.summary` (every minute), `latency.slow` (a window over 20 ms p99 or 200 ms max), `link.clock` | Measurements |

`link.clock` carries the estimated offset between the two machines' clocks (`offset_us`: the
peer's clock minus this one's). Focus epochs are shared by both machines, so the same `epoch`
in both journals is the same change.

Not recorded yet: UAC / secure desktop transitions, and the peer's boot id (that would need a
protocol field).

## Durability

A dedicated thread writes the file. The queue holds 131 072 records; a producer facing a full
queue waits up to 5 ms and then drops that one record and counts it. The writer `fsync`s after
any batch with an event that is not periodic, and at least every 2 s otherwise. The panic hook,
`Exit::log` (every exit, SIGTERM included) and `journal::flush` wait for the disk.

## Retention (disk stays light)

Configurable in `tandem.toml`:

```toml
[logs]
journal_max_mb = 200   # total size of journal/
text_max_mb = 100      # total size of tandemd*.log*
max_age_days = 30
```

- The journal rolls by UTC day; the text log rolls by UTC day and at 16 MB.
- Closed files are gzipped (written as `.gz.tmp`, synced, renamed, then the original removed).
- After each roll (and hourly for the journal), files older than `max_age_days` go, then the
  oldest until the family fits its cap. The file being written is never deleted.
- stdout only gets a copy of the text log when it is a terminal (or `TANDEM_LOG_STDOUT=1`). Under launchd
  it is a file, and the copy made `~/Library/Logs/Tandem/tandemd.log` grow for ever.
- On macOS, at start, what that old file holds moves into the log directory
  (`tandemd-<time>-legacy.log`, then compressed and trimmed) and the file is emptied. launchd keeps
  the path for what is printed before the log opens.
- Periodic latency lines are `DEBUG` unless the window is slow; one `INFO` line per minute remains.
  The journal gets a `latency.summary` per minute.

## Reading

```
tandem logs --since 2h --event focus,link --tail 50      # records, as JSON in --json
tandem logs --bundle --since 2026-12-10T14:00:00Z --out freeze.gz
zcat freeze.gz | less
```

`tandem logs` (and the `logs` MCP tool) read the files directly. The bundle has a `manifest`,
`local.journal` and `local.text` sections. To diagnose an incident that involves both machines,
run it on each and merge by `ts` (`tandem_journal::bundle::timeline` does it for files read
back); use `link.clock` to correct the offset.

Pulling the other machine's journal through the tunnel into the same file is not done yet.
