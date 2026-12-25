# Task Bell

A small desktop overlay for macOS and Windows. It lists the Claude Code tasks running on this computer, barely visible, and lights a task up with a sound when it finishes.

- A running task is a lavender card with a purple shadow, in the colours of the finished card. Four balls in a colour of its own run round beside its name while Claude works.
- The cards of running tasks sit at 30% opacity. Point at the overlay to see them in full, drag it anywhere.
- When a task finishes, its row turns into a large lavender card with the time, the name and the folder. The character pops up on it and your sound plays. The overlay is wider for as long as such a card is up.
- The card goes by itself after 30 seconds, or sooner when you press "Dismiss" or give the task a new prompt. While your pointer is on the overlay it stays. "Stopped" with a square, instead of "Finished" with a tick, means Claude was closed or killed before the task was done.
- A task that waits for your answer gets a dark outline and its balls stand still, without a sound.
- Below the tasks are the two limits of your Claude plan: how much of the 5 hours and of the week is used, and when each one starts again. A bar turns red above 90%.
- Point at the overlay and open "Sound" to pick a system sound, upload your own (MP3, M4A, WAV, AIFF, FLAC, Ogg Vorbis), stop all movement or quit.

## Build

Needs [Rust](https://rustup.rs) and [Node](https://nodejs.org). Windows also needs the "Desktop development with C++" build tools. Run the same command on each system:

```bash
npx @tauri-apps/cli@2 build
```

- macOS: `target/release/bundle/macos/Task Bell.app`
- Windows: `target/release/bundle/nsis/Task Bell_0.1.0_x64-setup.exe`

`cargo test` checks the finish detection, the 30 seconds, the names of background runs and the reading of the plan usage, and decodes every system sound.

To use another character, replace `ui/character.png` (a see-through PNG, 718 x 736 pixels, chin about 560 down, where the button covers it) and build again. The app icon is separate: `npx @tauri-apps/cli@2 icon picture.png` writes a new set to `icons/`.

The large card is set in Fredoka, which is part of the app. Its licence is in `ui/fredoka-licence.txt` and has to stay with the app when you pass it on.

## How it knows

Claude Code keeps one small status file per session in `~/.claude/sessions`. Task Bell reads that folder once a second and never writes to it. That covers the Code tab of the desktop app and the terminal. Chats on claude.ai and cloud sessions leave no file here, so they are not listed.

Runs that a script starts in the background with `claude -p` are listed too. They have no name of their own, so Task Bell shows the first line of their prompt, read from the task's transcript in `~/.claude/projects`.

The plan usage comes from Claude Code for the terminal, which has to be installed and signed in with your plan. The desktop app alone is not enough. Task Bell looks for it in `~/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin`, then in the PATH. Every five minutes it starts Claude Code in the background and asks for the numbers that its own `/usage` shows. No model runs, so asking uses up nothing. Claude Code signs in by itself, so Task Bell never sees the login. Without a network, Claude Code repeats its last numbers for up to an hour.

Both are internal to Claude Code and can change with an update. If the list stays empty while Claude works, look at `struct Session` in `src/main.rs` first. If the usage goes missing, look at `fn plan_usage`.
