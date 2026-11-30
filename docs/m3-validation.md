# M3 background work and validation

SQLite schema 5 upgrades existing catalogs inside one transaction. Migration tests cover a populated schema 3 catalog with session metadata and view preferences and a schema 4 catalog with existing schedules. Paper continues to read M0–M2 journals. The catalog rebuilds its projections from the journal if their indexed data is unavailable or damaged.

## Clock and delivery

- Paper persists an IANA timezone at creation and stores due instants in UTC. The default uses a recognized `TZ` identifier, the system timezone, or UTC. Five numeric cron fields accept lists, ranges, and steps. When neither day field starts with a wildcard, a date may match either. A wildcard-led field such as `*/1` uses the same day-matching rule as `*`.
- Cron skips nonexistent spring minutes and uses the earlier UTC instant for each repeated autumn minute. An occurrence keeps its intended time even if delivery waits behind another turn.
- Startup snapshots the schedules already overdue. By default Paper skips those occurrences and consumes missed one-shots. With catch-up enabled it enqueues one missed occurrence per schedule, using the oldest pending deadline, then advances to the first future minute. The same bounded scan coalesces deadlines when a running daemon observes a forward jump. A backward jump preserves the persisted cursor. New schedules created after a rewind are treated as live work.
- The scheduler checks the wall clock at least once a second and wakes early for a new schedule. It scans batches of 32. A future schedule holds no session task or journal handle. SQL transactions enforce the limit of 50 active schedules. Once firing commits, deleting the schedule leaves the queued input available for admission. Archiving settles queued inputs and removes future schedules. An unreadable or invalid due schedule is disabled and listed under failures in `/cron list`. Healthy reminders and question deadlines continue.
- The firing transaction writes the input payload and advances or consumes the schedule together. Paper syncs the journal acceptance before acknowledging the input in SQLite. The input ID doubles as its submission ID. On startup Paper reconciles any unacknowledged acceptance at the head of the session queue. Schedule tools use a receipt keyed by session and tool-start sequence. `paper-session::Catalog` exposes `enqueue_input` and `input_delivery` for durable session inputs.

## Questions and goals

The journal checkpoint records the ordered calls, sequences of completed results, question ID, deadline, and undispatched calls. It contains redacted values. One session actor serializes answers, timeout, and cancellation. The resolution is synced before the worker resumes. Free-text answers have a 16 KiB limit. An oversized sheet draft stays editable so it can be shortened and submitted. A retry with the same answers returns the recorded resolution. A conflicting answer reports the winning resolution. A fork retains the historical question card and ends the inherited turn.

Recovery can resume after a synced resolution or an already committed question round. It uses journal observations for earlier calls. A dispatched tool with no durable result triggers the interrupted-turn rule and appears with an unknown outcome. Recovery never dispatches that tool a second time.

Goal wakes carry the identity of the goal that owns them. Replacement, completion, clearing, or budget exhaustion invalidates outstanding wakes for that goal. Paper charges each goal-driven provider request once, including summaries, using the final reported usage. When usage is unavailable after interruption, Paper records an estimate based on request bytes plus a 4,096-token completion allowance. Observed output bytes are included when the worker survives long enough to charge them. A response already in flight can exceed the budget. The goal projection reports the overrun and further autonomous requests stop.

## Tool limits

- File search walks regular directories in sorted order and treats symlinks as entries. Grep is case-sensitive literal matching. It skips binary and non-UTF-8 files. File search has a 15-second deadline, a 500-result cap, and a 30,000-byte result budget. Grep scans up to 1 MiB per file and clips matching excerpts to 2,048 bytes.
- Independent reads run in groups of up to four. Results keep provider call order and the original journal tool-start sequences. Mutations and session operations form barriers.
- Fetch follows up to five HTTP(S) redirects, reads up to 512 KiB of decoded content, and returns up to 30,000 bytes of Markdown. Fetch and search use a 25-second HTTP timeout. HTML conversion uses [htmd](https://docs.rs/htmd/latest/htmd/) and prefers the page’s main or article element when available.
- Brave search is selectable under `[web]`. Its credential comes from the configured environment variable. Search returns up to ten normalized titles, snippets and URLs. Credential handling was tested using a loopback fixture.
- Each monitor retains up to 128 KiB or 512 lines across retries, with a 4 KiB cap per line. A bounded channel and batches coalesced every 100 ms keep the live stream finite. Paper continues draining beyond the cap and records omission counters. A session can run eight monitors and the daemon can run 64. WebSocket reconnects default to enabled and shell retries are opt-in, with backoff from one to 60 seconds.
- Cancellation and graceful shutdown kill and reap shell monitor groups. After daemon loss Paper records running monitors as interrupted and does not signal any persisted PID. Command descendants can survive a hard daemon loss. The startup path leaves their PIDs alone.

## Acceptance checks

The local provider fixture runs the compiled Paper and paperd binaries with isolated XDG directories. A scheduled goal wake ran with all clients detached, updated the checklist, edited a file, started a monitor, and stopped for a question. After a hard restart, two PTY sheets raced to answer. The journal recorded one resolution and one accepted input. The provider received the earlier tool results, the answer, and the remaining ordered results. The file edit ran once. A further restart preserved goal usage and the winning resolution.

Separate crash fixtures leave SQLite at the committed firing with no acceptance, leave the journal acceptance with no SQLite acknowledgement, or leave a synced question resolution with no provider continuation. These fixtures restart paperd twice and count accepted inputs, turns, provider requests, and shell side effects separately. A deadline that elapsed with paperd down resumed the waiting turn with an explicit timeout.

Clock fixtures cover both DST transitions, a backward jump, a forward jump, one week of downtime, queueing behind a busy session, and the race for the 50th schedule. Tool fixtures cover out-of-order read completion, edit visibility, HTTP redirects and chunked caps, Brave credential and response errors, bounded monitor output, child cancellation, and loopback WebSocket reconnect. Budget fixtures cover exact exhaustion, an overrun in a summary request, cumulative provider usage, interruption estimates, and stale wakes.

The existing Veter host replay suite passed against revision `bb496b56f9f2b0d3c8c1129d873eaf518b6422e1`. An isolated real Veter and vmux run exercised two attached panes with scrollback, disclosure toggling, maximize and restore, detach, daemon restart, and a follow-up request with the original history.
