# Paper manual testing notes

## 1. Complete ChatGPT sign-in over SSH

**Feature request · Closed**

Paper was running on a PC over SSH. After granting permission in Firefox on the laptop, the browser redirected to `127.0.0.1:44581` and reported that it could not connect. Paper opens its callback listener on the PC, while Firefox follows the redirect on the laptop. The port varies per attempt.

Requested behavior: offer **Paste redirect URL** in the login sheet. Pasting the full URL from Firefox’s address bar should complete the pending sign-in over SSH. Keep the pasted value out of the transcript and logs.

## 2. Veter highlights hidden text behind Paper

**Bug · Closed**

With Paper showing the OpenAI authorization URL, press Veter’s `Ctrl+Shift+Space`, then `Tab` to highlight links and files. Veter placed hints over the Paper pane for text hidden behind the UI.

Expected behavior: hint labels correspond only to links and paths the user can see. To verify, print a distinctive file path before launching Paper, open the login sheet, and activate hints. The covered path should receive no label. Check that hints work again on the shell text after Paper exits.

Veter builds hints from the terminal text grid. The original report left the cause unconfirmed.

## 3. Start the daemon when launching Paper

**Feature request · Closed**

At the time of the report, launching `paper` with the daemon stopped asked the user to run `paper daemon start` and retry. Launching `paper` should start `paperd` automatically when needed and continue into the normal interactive flow.

To verify, stop the daemon and launch `paper`. The session or first-run login sheet should open without a second command. Launch `paper` in another terminal and confirm both clients use the same daemon PID.

## 4. Missing input caret on the signed-out welcome screen

**Bug · Closed**

Launch `paper` without a configured API key or ChatGPT login. The welcome screen appears, but its command input shows no caret. The caret should be visible at the insertion point before the first keystroke and follow the text as the user types `/login`.

## 5. Redirect paste reports a bad URL when the daemon lacks support

**Bug · Closed**

During SSH login, pasting the browser’s full loopback callback URL produced “Couldn't submit the redirect URL. Copy the full URL from your browser and try again.” The example had the expected callback path and query fields. Credential values are omitted.

The running daemon returned JSON-RPC error `-32601` (unknown method) for an empty `auth.redirect` probe. The client maps every submission error to the same copy-again prompt. When the daemon lacks this method, the sheet should explain that a matching daemon must be installed and restarted, then prompt for a fresh sign-in.

## 6. Simplify the lower panel

**Feature request · Closed**

Show only the current status and prompt text in the lower panel. Remove the persistent slash-command list (including `/model` and `/quit`) and keyboard hints such as `Ctrl+J Newline` and `Tab Sheet / @file`.

## 7. Remove clickable copy icons from sheet blocks

**Feature request · Closed**

Remove each block’s copy icon and its mouse click target. Keep the existing `c` and `C` keybindings for copying the selected block.

## 8. Search the current sheet

**Feature request · Closed**

Find text anywhere in the current sheet’s transcript, including earlier blocks above the viewport. Bring the matching passage into view, highlight it, and let the user move to the next or previous match. Closing search should preserve any draft in the prompt.

## 9. Highlight syntax in code blocks

**Feature request · Closed**

Use the language tag on a fenced code block to highlight its syntax in the sheet. Keep unrecognized or untagged code readable as plain text and preserve the original text when copying.

## 10. Make sheet entries collapsible

**Feature request · Closed**

Let the user collapse and reopen individual sheet entries with the same interaction used for thinking blocks. A collapsed entry should remain identifiable and selectable in the transcript. Reopening it should reveal its full contents.

## 11. Make the sheet scrollbar slightly wider

**Feature request · Closed**

The current scrollbar is hard to spot. Make it wider and use a darker shade of the sheet background for the thumb. Place it in the side margin so it has room even in wide mode and does not overlap transcript text.

## 12. Default to a pane-filling sheet with a narrow reading mode

**Feature request · Closed**

Open Paper in wide mode by default. Wrap the transcript to the available pane width and reflow it when the pane is resized. Follow vmd’s interaction: with the transcript focused, press `w` to toggle between the full pane width and a narrower reading column. Typing `w` in the prompt should still enter text.

## 13. Create and rename named sessions from the sheet

**Feature request · Closed**

`/new release review` should create a session named `release review`, just as `paper --name "release review"` does from the shell. Treat the full text after the command as the name, including spaces. Bare `/new` should still create an unnamed session.

`/rename release notes` should rename the current session in place. Its ID and transcript should stay intact, and the new name should appear in the session list and work with `/resume release notes` after restarting Paper.

## 14. Inherit the active model and account on /new

**Bug · Closed**

From a working GPT session, enter `/new` with DeepSeek as the daemon default and no DeepSeek key configured. Paper asks for a DeepSeek key because the client sends an empty model selection. Starting a fresh conversation from the sheet should carry over the current model, provider, authentication mode, and account, including changes made through `/model`.

## 15. Open the model picker from the welcome screen

**Feature request · Closed**

With a saved ChatGPT login and no session attached, entering `/model` on the welcome screen gives no feedback. Let the user pick an available model for the saved account and start a session. If the picker cannot open, explain why in the sheet.

## 16. Load project instructions automatically

**Feature request · Closed**

Follow Claude Code’s default project-file discovery. Before the first model request, check the session’s working directory and its ancestors. Prefer project `CLAUDE.md`, `.claude/CLAUDE.md`, and `CLAUDE.local.md` files. If that search finds none, load applicable `AGENTS.md` and `.claude/AGENTS.md` files. Load nested instructions on demand when Paper reads a file in that subtree. Support the common `@AGENTS.md` import in `CLAUDE.md` and include the shared instructions only once. [Claude Code’s documented behavior](https://code.claude.com/docs/en/memory#when-claude-code-reads-agentsmd)

Verify with a repository containing only a root `AGENTS.md`, then with a root `CLAUDE.md` that imports it. Start Paper in a subdirectory and inspect the first model request. Read a file in a deeper directory with its own instructions and check that they reach the next model request.

## 17. Discover Claude Code skills and custom Paper skills

**Feature request · Closed**

Automatically discover personal skills in `~/.claude/skills/` and project skills in `.claude/skills/`, including when Paper starts in a subdirectory of the repository. Use Claude Code’s `<skill-name>/SKILL.md` layout so existing skills work in place. [Claude Code skill locations](https://code.claude.com/docs/en/skills#where-skills-live)

Use the same layout for custom skills in `${XDG_CONFIG_HOME:-$HOME/.config}/paper/skills/`. For example, a user can put a skill in `~/.config/paper/skills/review/SKILL.md`. Make the name and description available for discovery and load the instructions when the skill is invoked. Resolve references to supporting files relative to the skill directory.

## 18. Wrap sheet prose at word boundaries

**Bug · Closed**

Ordinary words split across lines even when they would fit on the next line. Wrap at word boundaries and split a word only when it is wider than the available line. Verify by narrowing and widening the pane around a multiword paragraph.

## 19. Support Emacs-style navigation in the prompt

**Bug · Closed**

Match the navigation keys in the vmux rename editor. Ctrl+A and Ctrl+E move to the start and end of the line, Alt+B and Alt+F move by word, and Ctrl+B and Ctrl+F move by character. Verify the insertion point by typing after each movement in a multiline draft.

## 20. Match the vmux edit-box caret

**Bug · Closed**

The typing caret appears as a block with a line through its middle. Match the caret in the vmux pane-rename edit box. Compare the two in the same terminal with the insertion point at the beginning, in the middle, and at the end of the text.

## 21. Show argument previews for tool calls

**Feature request · Closed**

Show a short argument preview alongside the tool name as soon as the call starts. For a shell call, show the beginning of the command. For other tools, show the relevant argument, such as the path being read. Truncate long previews with an ellipsis and apply the existing secret redaction before display.

## 22. Group consecutive tool calls and inspect them in a full-screen view

**Feature request · Closed**

Group consecutive finished tool calls and their results in one compact, selectable sheet block. An intervening conversation entry ends the group so transcript order stays clear. See #34 for how running calls are displayed.

Select the group and press Enter to open a full-screen inspector like `/help`. Show each call in order with its arguments, status, and output, preserving secret redaction. Let the user scroll through the calls and press Esc to return to the same block in the sheet.

## 23. Place the status line below the prompt and align their edges

**Feature request · Closed**

Place the status line at the bottom of the sheet, directly below the prompt box. Give both the same left and right margins so their outer edges line up. Keep that alignment when the pane resizes or the prompt grows to multiple lines. This complements the lower-panel cleanup in #6.

## 24. Show the expand arrow only on collapsed sheet blocks

**Feature request · Closed**

Hide the margin arrow on expanded blocks. Double-click an expanded block to collapse it. Once collapsed, show an expand arrow roughly twice the original size so it is easy to spot. A single click on the arrow reopens the block. Enter still toggles the selected block in either state.

## 25. Increase horizontal sheet padding in wide mode

**Feature request · Closed**

Leave more space between the transcript and both pane edges in wide mode. On resize, retain the side padding and wrap the text within the remaining width.

## 26. Remove the “You” label from sent messages

**Feature request · Closed**

Remove the “You” label from user-sent messages and give those messages an accent background color.

## 27. Show live activity in the sheet

**Feature request · Closed**

Remove the generic “Working” text from the status line. Show the current activity at the active turn in the sheet, for example “Thinking…” or the name and argument preview of a running tool. Show active calls as described in #34 and clear the running indicator when the work finishes.

## 28. Choose a new or recent session on startup

**Feature request · Closed**

Launching `paper` with no arguments opens a session picker. **New session** appears first, followed by up to 10 recently active sessions, newest first. The picker shows each session’s custom name when available and its ID otherwise. Use the arrow keys and Enter to start a new session or resume the selected conversation.

Paper creates a session only when the user chooses **New session**. Press Esc to close the picker and leave the recent list intact. With no history, the picker shows **New session** on its own.

## 29. Handle links in local and SSH sessions

**Feature request · Closed**

Click a Markdown link to see its destination and choose a terminal tool or `xdg-open`. With a sheet block selected, press `l` and use the arrow keys to focus a link. Enter opens the chooser, `o` opens directly in the terminal, `O` opens directly with `xdg-open`, and `c` copies the link’s path or URL. Esc returns focus to the same block. Outside link navigation, `c` copies the block.

Relative file links resolve against the session’s working directory. Terminal tools run on the Paper host. Local sessions can invoke `xdg-open` directly. In SSH sessions, the chooser disables graphical opening and the `O` shortcut. Terminal opening and copying remain available.

PTY coverage exercises the chooser, shortcuts, and opener arguments with a web URL and a workspace file whose labels differ from their destinations. The SSH case sets `SSH_CONNECTION` and checks that graphical opening is disabled.

## 30. Page long sessions and bound memory use for image-heavy sheets

**Feature request · Closed**

Paper opens a long session at its latest entries and loads adjacent history windows on demand as the user scrolls. Adjacent windows overlap to keep the visible block anchored, and off-screen terminal images are released. Search traverses history windows and images reload from session artifacts when revisited.

Integration tests cover anchoring, live eviction, cross-window search, and reloading the earliest image. In a separate Veter/X11 run with 681 records and 40 distinct 960×570 images, the earliest image redisplayed on revisit. Paper RSS started at 17.6 MiB, peaked at 31.5 MiB, and ended at 19.1 MiB. Veter RSS started at 204.7 MiB and peaked at 209.4 MiB.

## 31. Remember project decisions across sessions in the same repository

**Feature request · Closed**

Paper lets the model save durable decisions for the current Git repository by default. Later sessions see a short index of the repository's notes and can read them on demand, including from subdirectories and linked worktrees. Use `/remember TEXT` to save a note manually, `/memory` to list notes, and `/forget ID` to remove one.

The integration test saves notes through both the sheet and the model, restarts the daemon, and checks that fresh sessions can read their own notes on demand. It also checks that a second repository cannot read or remove the first repository's notes.

## 32. Keep generated images in the session state directory

**Feature request · Closed**

A resumed session lost all 15 image previews because the transcript referenced files under `/tmp/plate-investigate/` that had disappeared. Paper now saves local images referenced in assistant Markdown under `${XDG_STATE_HOME:-$HOME/.local/state}/paper/sessions/<id>/artifacts/` and records a session-relative reference alongside the original Markdown.

The integration test displays an image from a temporary directory, removes the original, restarts the daemon, and reopens the session and a fork. Both redisplay the image after scrolling away and back.

## 33. Delete a session from the resume screen

**Feature request · Closed**

Select a saved session in the startup or resume picker and press Delete. The confirmation shows its name and ID. Press Enter to delete it permanently or Esc to cancel. The picker refreshes and stays open. Close any open sheets for the session and let active work finish before deleting it.

The integration test covers cancellation, confirmed deletion, picker refresh, and recovery after a daemon restart.

## 34. Keep running tool calls expanded in the sheet

**Bug · Closed**

Each running call has its own expanded row with its tool name and argument preview. Finished calls fold into the consecutive tool group with their final status.

The terminal test covers two running calls, a completed call beside a running shell command, and the final group after the shell command fails.

## 35. Lower transcript blocks disappear when scrolling up

**Bug · Closed**

Dense transcript frames could fill one VGE element's command limit before reaching the bottom of the sheet. Paper now splits those frames across clipped elements in paint order, keeping available transcript content visible down to the prompt.

The terminal test negotiates a low command limit, scrolls up in small increments, and checks that even partially visible lower rows still draw. It also checks that resizing releases unused elements.

Long sheets also went blank during normal follow-tail scrolling when many journal events represented only a few rows. The live client now retains at least a screen of entries when trimming. On resume and during manual paging it can read multiple bounded journal pages to fill the viewport and preserve overlap. A terminal regression streams hundreds of short deltas, checks the surrounding messages on resume and at the live tail, then scrolls back through earlier turns.

## 36. Report background process progress through vstatus

**Feature request · Closed**

Monitored commands can report transfer progress on a line beginning with `PAPER_PROGRESS` followed by a JSON object with `bytes` and an optional `total`. The assistant can also use the progress action of `shell.monitor` to report observed bytes for a task ID. Each task updates its own vstatus item. Known totals show a percentage. Unknown totals show a busy indicator and any reported byte count.

The integration test drives two concurrent transfer fixtures and checks distinct vstatus keys, determinate and indeterminate progress, completion, failure, and cancellation.

## 37. Make background tasks visible in Paper

**Feature request · Closed**

Use `/tasks` to see running and recent background tasks in the current session. Each task uses its monitor ID and appears when it starts. Select a task and press Enter to inspect its command, recent output, progress, and outcome.

The task list and vstatus use the same progress and final state. The integration test also checks that a build with no progress reports appears immediately and that its inspector shows recent output after the transcript capture limit is reached.

## 38. Notify the owning session when a monitored task finishes

**Bug · Closed**

Paper queues one completion or failure notice for the owning session when a monitored task ends. An idle session can report the outcome immediately. A busy session handles the notice when it is ready. Routine progress updates the task display without starting a turn.

Long-lived watchers in signal mode report the watched task's outcome with `PAPER_COMPLETE`. The watcher can keep running after the task finishes, and its later exit does not generate another notice.

The integration test covers success and failure without another user prompt, repeated watcher signals, watcher exit, and restart without duplicate notices.

## 39. Remember the last-used model and provider for New session at startup

**Bug · Closed**

Paper remembers the model, provider, billing mode, and account after a successful turn. New session at startup reuses this selection when no route was supplied. If the account is unavailable or the model is missing from its catalog, Paper opens the model picker.

A terminal regression test uses an OpenAI fixture to verify the first prompt on a fresh startup sheet and model selection after the saved model is removed.

## 40. Support word deletion in the prompt

**Bug · Closed**

Alt+D now deletes forward by word. The prompt also supports Ctrl+W and Alt+Backspace for backward word deletion, Ctrl+D for forward character deletion, Ctrl+Delete for forward word deletion, and Ctrl+Left/Right for word movement. A regression test feeds terminal bytes through the input decoder and composer with multibyte text.

## 41. Wrap editable prompts at word boundaries

**Bug · Closed**

The prompt keeps words together when they fit on a row, splits words longer than the available width, and respects explicit newlines. A composer regression test checks caret placement in a wrapped Unicode draft at two pane widths.

## 42. Give the prompt editor a border and scroll long drafts

**Feature request · Closed**

The session prompt has a visible border with status below it. The editor grows from one to ten visual rows, including wrapped text, and uses fewer rows in a short pane. A scrollbar appears inside the border when part of the draft is off screen. The editor scrolls as needed to keep the caret visible.

Terminal tests cover wrapping after resize, the scrollbar at ten and eleven rows, caret movement to both ends of the draft, deletion back to ten rows, and a short pane.

## 43. Show active monitors in the session status line

**Feature request · Closed**

Show a compact count such as `1 active monitor` or `2 active monitors` in the session status line. Keep it visible while the assistant is idle and while the user scrolls. Derive the count from the current session’s task state and hide it when the last monitor stops. The existing `/tasks` view provides names and details.

The terminal test starts two monitors on an idle sheet, reopens the session, and verifies that the count drops to one on exit and disappears when the remaining monitor is cancelled.

## 44. Let the model set monitor runtime and inactivity limits

**Feature request · Closed**

The model can pass either or both of `max_runtime_secs` and `inactivity_timeout_secs` to `shell.monitor` when starting a task. The runtime limit includes retries. Subprocess output, WebSocket data messages, and advancing progress reset the inactivity timer. Status polls and repeated progress values leave the deadline unchanged.

The first limit reached stops the task, ends retries, and records the reason in `/tasks`. Expiration uses the owning session's existing one-time task notification. A regression test covers a stalled transfer reporting the same progress and an active transfer that reaches its maximum runtime.

## 45. Show active scheduled actions in the session status line

**Feature request · Closed**

The status line shows the current session’s pending one-time actions and active recurring schedules alongside its monitor count. The count survives resume, stays visible while scrolling, and disappears at zero. Use `/cron list` for details.

A terminal regression test uses a controlled clock to verify that the count drops when a one-time action fires, stays steady when a recurring schedule fires, and disappears when the recurring schedule is deleted.
