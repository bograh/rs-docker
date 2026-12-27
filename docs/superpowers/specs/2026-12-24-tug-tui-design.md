# tug TUI: design

**Phase 2 of the roadmap** in `2026-11-27-tug-engine-v1-design.md`.

## 1. Goal

`tug tui` opens a full-screen terminal interface for daily work with containers and images: see what is running and what it uses, read logs, open a shell, and start, stop, restart or remove things. Creating containers stays in `tug run`.

**Done when:**
- Everything in sections 3 and 4 works against a real `tugd`.
- The other CLI commands behave as before. `tug version` starts at most 1 ms slower (median of 100 runs, before and after). The change in binary size is recorded.
- With 50 idle containers and nothing changing except stats, the TUI uses under 2% of one CPU core.

**Not in this version:** the create form, kill, prune, disk usage, image details, log search, saving logs, mouse support, themes and configuration.

## 2. Structure

| Crate | Contents | Used by |
|---|---|---|
| `tug-client` (new library) | `client`, `format`, `run` and `tty`, moved unchanged from `crates/tug/src`, plus `ports_column` and `repo_and_tag` from `main.rs`, which go into `format` | `tug`, `tug-tui`, `tugd` root tests |
| `tug-tui` (new library) | The TUI, exposed as one async function: `run(client, tug_exe) -> Result<(), TuiError>` | `tug` |
| `tug` (now binary only) | The CLI, plus a `tui` subcommand that calls `tug_tui::run` | users |

`tugd`'s tests switch from `tug::` to `tug_client::`, so they never compile the TUI libraries. The desktop app can use `tug-client` later.

New dependencies, in `tug-tui` only: `ratatui` 0.30 and `crossterm` 0.29 with its `event-stream` feature. The plan must confirm that both build with Rust 1.88.

Inside `tug-tui`:

| Module | Job | Depends on |
|---|---|---|
| `app` | The state, and `update(&mut State, Message) -> Vec<Effect>`. No I/O, no clock: the current time arrives in messages. | API types |
| `view` | Draws a `State` into a ratatui frame. Changes nothing. | `app` |
| `logbuf` | Turns log frames into clean, bounded lines | API types |
| `tasks` | Carries out effects: requests, streams and actions. Results come back as messages. | `tug-client` |
| `term` | Enters and leaves full-screen mode, reads input, runs the shell | crossterm |

The main loop waits for the next message (a key, a daemon result or a one-second tick), applies it, starts the resulting effects and redraws. It redraws only when something changed, at most 30 times a second. Everything runs on the CLI's existing single-threaded tokio runtime. Messages travel through a bounded channel, so a very chatty container slows its own log stream instead of filling memory.

## 3. Screens

### Containers

```
 tug   [1] Containers 4   [2] Images 7                       ● connected
 NAME     IMAGE           STATUS        CPU    MEM      PORTS
▶web      nginx:latest    Up 2 hours    0.3%   12 MiB   8080→80/tcp
 db       postgres:16     Up 2 hours    1.1%   48 MiB   5432→5432/tcp
 worker   python:3-slim   Up 5 min     12.4%   31 MiB
 job      alpine:latest   Exited (0)

 enter open  l logs  e shell  s stop  r restart  d remove  / filter  ? help
```

- Lists every container, newest first, in the daemon's order. `a` hides or shows the ones that aren't running.
- The selection follows the container's ID, so it stays put when the list reloads. If the container disappears, the row that takes its place is selected.
- CPU and memory show `–` for containers that aren't running, and until a second stats sample arrives, because the first always reports 0% CPU.

### One container

`Enter` opens it on the logs tab. `Tab` and `Shift-Tab` move between tabs:

- **Logs:** see section 5.
- **Stats:** CPU, memory and limit, processes, disk and network totals, with graphs of CPU and memory over the last two minutes.
- **Details:** ID, image, command, status, exit code or error, address, ports, mounts, limits, network mode and environment, from the inspect endpoint. Scrollable.

`Esc` returns to the list. If the container is removed, the TUI goes back to the list and says so.

### Images

Columns are repository, tag, ID, age and size, with one row per tag like `tug images`.

`p` asks for an image name and pulls it. The pull's progress stays in the bottom line while you do other things. One pull runs at a time. The daemon can't cancel a pull, so quitting the TUI leaves it running, and the TUI says so.

## 4. Keys

| Key | Action | Where |
|---|---|---|
| `1`, `2` | Containers, images | lists |
| `↑` `↓` or `j` `k`, `PgUp` `PgDn`, `g` `G` | Move, by page, to the first or last row | everywhere |
| `Enter` / `Esc` | Open / go back, or clear the filter | lists, container |
| `/` | Filter by name or image; matches anywhere, ignoring case | lists |
| `l` | Open on the logs tab | containers |
| `e` | Shell | containers, container |
| `s` | Stop if running, otherwise start | containers, container |
| `r` | Restart | containers, container |
| `d` | Remove, after confirming | containers, container, images |
| `a` | Hide or show stopped containers | containers |
| `p` | Pull an image | images |
| `←` `→` | Scroll long lines sideways | logs |
| `?` | Help for all keys | everywhere |
| `q`, `Ctrl-C` | Quit | everywhere |

While you type in the filter or pull prompt, keys are text; `Enter` accepts and `Esc` cancels. `Ctrl-C` always quits.

**Actions**
- They run in the background. The row shows `stopping…`, `starting…`, `restarting…` or `removing…` until the daemon answers, and further actions on that container are refused until then.
- Stop and restart use the daemon's default 10-second grace period.
- Removing asks `Remove web? y/n`. For a running container it asks `web is running. Stop it and remove it? y/n`, and then removes it with `force`. `y` confirms; any other key cancels.
- Removing an image removes the selected tag, or the image itself if it has no tag. It is never forced. If the image is in use, the daemon's message is shown.
- Quitting during an action is safe. The daemon finishes it.

**Shell**
- The TUI leaves full-screen mode, runs `<this tug binary> exec -it <full ID> sh` as a child process with the same `TUG_HOST`, and comes back when it ends. Running it in-process would leave a thread reading stdin that swallows the next key.
- Before the child starts, the TUI stops reading input completely. It ignores `SIGINT` until the child ends. Meanwhile it keeps applying daemon messages without drawing, so nothing piles up.
- The child's stderr is captured. If the child fails and wrote something there, such as `sh` not being in the image, that text is shown. The exit code alone is not treated as a failure, because it is also the code of the last command typed in the shell.

## 5. Data flow

**Lists**
1. Subscribe to `/v1/events`, then load the containers and images. Subscribing first means a change during loading is never missed.
2. Reload the affected list after any event. Events within 100 ms cause one reload.
3. Reload both lists every 10 seconds, because the daemon skips events for a subscriber that falls behind.

**Stats**
- One `/stats` stream runs for each running container whose row is on screen, plus the open container. With the images screen open, none run.
- Streams start 200 ms after scrolling stops, and end when their row leaves the screen. The cost depends on the terminal's height, not on the number of containers.

**Logs**
- Opening the logs tab requests `/logs?follow=true&tail=1000`. The stream ends when you leave the container.
- The buffer keeps the newest 10,000 lines. Lines longer than 16 KiB are cut.
- Stdout and stderr are assembled into lines separately, so they never mix within a line. An unfinished line, such as a prompt, is shown as it is. Stderr gets its own colour.
- Escape sequences and control characters are removed, tabs become spaces, and a carriage return keeps only what follows it. Invalid UTF-8 is replaced. Container output never reaches the terminal unfiltered. The same cleaning applies to names, commands, environment values and error messages.
- Lines are not wrapped; `←` and `→` scroll sideways.
- Scrolling up pauses following, shows how many new lines have arrived, and keeps the same text in view. `G` resumes.
- When the container exits, a final line says so. If it starts again, the logs reopen.

## 6. Daemon change: bounded `tail`

Today `GET /logs?tail=N` loads the whole log file into memory before keeping the last lines. Log records carry their length only at the front, so the file can't be read backwards without changing its format.

Instead, the daemon reads the file once from the start in small chunks and keeps only the records needed for the last N lines. The output, the resume offset, and the handling of incomplete or corrupt records stay the same as now. Memory depends on the lines requested, not on the file size. The time still grows with the file.

Out of scope: `logs` without `tail`, and the log read in `attach`, which still load the file.

## 7. Errors

| Situation | What happens |
|---|---|
| Not run in a terminal | An error, exit code 1 |
| Daemon unreachable at launch | The CLI's usual connection error, exit code 1; full-screen mode is never entered |
| Connection lost later | The last data stays, dimmed and marked `○ disconnected`. The TUI retries after 1, 2, then every 5 seconds, and reloads everything on success. Actions are refused meanwhile. |
| A list request takes over 10 seconds | Treated as a lost connection |
| An action fails | The daemon's message in the bottom line for 5 seconds or until the next key |
| A stats or log stream fails | Only that view shows it; it is retried on the next list reload if the container is still running |
| Panic, `SIGTERM` or `SIGHUP` | The terminal is restored before the panic message is printed or the process exits |

**Display**
- Only the terminal's own 16 colours are used, and `NO_COLOR` is respected. Colour never carries meaning alone.
- All columns fit in 80. When narrower, `PORTS` goes first, then `IMAGE`. Below 40×10, a message asks for a larger window.

## 8. Testing

- **State:** every key on every screen, selection across reloads, confirmations, refused actions, reconnecting, and which stats streams should run.
- **Log lines:** split and mixed frames, invalid UTF-8, control sequences split across frames, carriage returns, and the length and line limits.
- **Drawing:** ratatui's `TestBackend` at 80×24, 120×40, 60×20 and 30×8, for each screen, the prompts and the disconnected state.
- **Tasks:** against a fake daemon on a temporary socket: event-driven reloads, streams starting and stopping, a dropped connection, a failed action.
- **Tail:** the new reader is compared with the current `tail_lines` on generated logs, covering records without newlines, mixed streams, filters and cut-off files. Another test checks that memory stays bounded on a large log.
- **Terminal:** the real binary in a pseudo-terminal: a shell opens and closes with no key lost in either direction, and the terminal is restored after quitting, a panic and `SIGTERM`.
- **Real daemon:** the existing root suites, then a manual pass over sections 3 and 4 with `tugd`, recorded in the plan's notes.
