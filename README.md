[![textpod build status on GNU/Linux](https://github.com/freetonik/textpod/workflows/GNU%2FLinux/badge.svg)](https://github.com/freetonik/textpod/actions?query=workflow%3AGNU%2FLinux)
[![textpod build status on macOS](https://github.com/freetonik/textpod/workflows/macOS/badge.svg)](https://github.com/freetonik/textpod/actions?query=workflow%3AmacOS)
[![textpod build status on Windows](https://github.com/freetonik/textpod/workflows/Windows/badge.svg)](https://github.com/freetonik/textpod/actions?query=workflow%3AWindows)

# Textpod

Local, web-based note-taking app inspired by "One Big Text File" idea. Short demo:

[![Textpod short demo video](https://img.youtube.com/vi/VAqJJxaJNVM/0.jpg)](https://www.youtube.com/watch?v=VAqJJxaJNVM)

- Single page with all notes and a simple entry form (Markdown)
- All notes are stored in a single `notes.md` file
- A todo list next to your notes, on its own tab or side by side in a split view
- Search/filtering when you start typing with `/`
- Start a link with `+` and Textpod will save a local single-page copy
- File and image attachments
- Themes, some of them silly, and your own photo as the background
- Works offline: the page keeps showing your notes when the server can't be reached, and notes you write, edit or delete offline are sent once it's back (needs HTTPS or `localhost`; see [Tailscale](#remote-access-with-tailscale))

## Installation

#### Using [Cargo](https://crates.io/crates/textpod) (cross-platform)

```console
cargo install textpod
```

#### Via [Homebrew](https://brew.sh/) (macOS and GNU/Linux)

```console
brew tap freetonik/tap
brew install textpod
```

Links starting with `+` are saved as a local copy using [monolith](https://github.com/Y2Z/monolith), from either of two places:

- **Built in:** build with `cargo install --path . --features monolith` (or `mise run install --features monolith`). Nothing else to install, but the binary is larger.
- **A `monolith` program on your PATH:** `cargo install monolith` or `brew install monolith`.

If neither is available, `+` links are kept as plain links and the server logs that at startup.

## Usage

Run `textpod` in any directory. It will create a `notes.md` file if it doesn't exist. It will create `attachments` directory for file and image attachments.
Webpages are saved in `attachments/webpages`. You can specify the port with `-p` flag, e.g. `textpod -p 8080` and/or the address with `-l` flag, e.g. `textpod -l 0.0.0.0`.

## Todo list

The **Todo** tab is a separate list that holds only tasks: add, check off, edit and delete them, and tick **Hide done** to see just what's left. **clear done** deletes every checked task. **Split** shows notes and tasks together, each with its own scroll bar. The page remembers your view on each device. Task text can use Markdown, and tasks work offline and sync like notes do.

Tasks are stored next to your notes in `notes.todo.md` (or `<name>.todo.md` with `-f <name>.md`) as an ordinary Markdown task list:

```markdown
- [ ] Buy milk <!-- #3f2a9c1e... -->
- [x] Call the bank <!-- #81b0c4d2... -->
```

The comment is the task's id, which Markdown viewers hide. When you add a line by hand, leave it out and Textpod fills it in. The list is flat: indentation is dropped, and any other line, such as a heading, becomes a task.

## Themes

The **Theme** button picks a color theme and, if you like, a background photo, placed like a desktop background: fill, fit, stretch, center, tile or tile small. Each device keeps its own choice. The photo is stored on the server as an attachment, and removing or replacing it as the background doesn't delete the file.

To add a theme, set the same CSS variables as the others in `src/index.html` and add an `<option>` for it.

## Command line

With a command, `textpod` talks to a running Textpod server instead of starting one:

```sh
textpod list                 # newest first: short id, time, first line
textpod list milk            # only notes containing "milk"
textpod show 3f2a            # print a note; any unique start of its id works
textpod add Buy milk         # add a note from the arguments...
echo "from a script" | textpod add   # ...or from piped input, or $EDITOR when given neither
textpod edit 3f2a            # edit in $EDITOR, or replace with piped input
textpod delete 3f2a

textpod todo                 # tasks, newest first: short id, [ ] or [x], text
textpod todo add Buy milk    # like `add`, from arguments, piped input or $EDITOR
textpod todo done 81b0       # check off; `todo undo` unchecks
textpod todo edit 81b0       # like `edit`
textpod todo delete 81b0
textpod todo clear           # delete every checked task
```

They use the server at `http://localhost:3000` unless you pass `--server <URL>` or set `TEXTPOD_SERVER`, e.g. to your Tailscale address.

## Configuration

You can customize keyboard shortcuts by placing a `textpod.toml` file in the working directory (alongside `notes.md`). The file is optional — if absent, defaults apply.

```toml
[shortcuts]
save = "Cmd+Enter"
```

Supported modifiers: `Ctrl`, `Cmd`, `Alt`, `Shift`. Combine them with `+` and a key name (e.g. `Enter`, `s`). The default save shortcut is `Ctrl+Enter`.

## Remote access with Tailscale

To reach Textpod from your other devices, keep it on its default `127.0.0.1` address and let [Tailscale Serve](https://tailscale.com/kb/1312/serve) put it on your tailnet over HTTPS:

```sh
textpod -p 3000
tailscale serve --bg 3000
```

Textpod is then at `https://<machine-name>.<tailnet-name>.ts.net` from any device on your tailnet. The first run may ask you to enable HTTPS certificates for your tailnet. `tailscale serve status` shows the current setup and `tailscale serve --https=443 off` stops it.

Textpod has no login of its own: anyone who can reach that address can read, edit, and delete your notes. Use [Tailscale access controls](https://tailscale.com/kb/1018/acls) to limit which users and devices can reach the machine. Avoid `tailscale funnel` and `-l 0.0.0.0` unless you mean to expose your notes beyond your tailnet.

With Docker, publish the port to localhost only (e.g. `-p 127.0.0.1:8099:3000`) and run `tailscale serve --bg 8099` on the host.

## Sync between machines

Run Textpod on each machine where you want a local copy of your notes, pointed at one shared Textpod server:

```sh
textpod --sync https://<machine-name>.<tailnet-name>.ts.net
```

Changes go both ways within about a second: the server announces every change on a live event stream (`/sync/events`), and local changes are sent as soon as they're saved or, for edits made to `notes.md` by hand, within a second. If the stream is down, a full check still runs every minute. Open pages update live the same way. Each note's id says which note is which, so edits made in the page and edits made to `notes.md` by hand both sync. If a note changed on both sides, both versions are kept as separate notes. If one side deleted a note the other edited, the edit is kept. The local copy works without the server and catches up when it's back. The last synced state is kept next to `notes.md` in `.notes.md.synced`.

Attachments and saved web pages sync too. Each upload is stored in its own folder (`attachments/<random>/<file name>`) so uploads from different machines never collide; attachments are never deleted, by sync or otherwise.

## Docker

The `Dockerfile` builds this repo's Textpod from source, with monolith built in. With Docker Compose, which keeps notes in `./notes` and serves on `127.0.0.1:8099`:

```sh
docker compose up -d --build
```

Or by hand:

```sh
docker build -t textpod .
docker run -d --name textpod -v "$(pwd)/notes:/app/notes" -p 127.0.0.1:8099:3000 textpod
```

Port `8099` is published on localhost only, because Textpod has no login: reach it with `tailscale serve --bg 8099` on the host (see [Tailscale](#remote-access-with-tailscale)). Set `TZ` (e.g. `-e TZ=Europe/Berlin`) for timestamps in your time zone.

## Build and run

### Requirements
The Rust version is pinned in `rust-toolchain.toml`. With [mise](https://mise.jdx.dev), run `mise install`; with plain rustup, `cargo` picks up the pinned version automatically.

With mise, the common jobs are tasks (`mise tasks` lists them):

```sh
mise run dev -C ~/notes   # run the server from source; extra args go to textpod
mise run check            # everything CI checks: formatting, clippy, JavaScript syntax, tests
mise run fmt              # format the Rust code
mise run build            # optimized binary at target/release/textpod
mise run install          # install textpod to ~/.local/bin
```

The JavaScript check needs `node` on your PATH. mise provides `monolith` only inside this repo; to save web pages from an installed `textpod` elsewhere, run `mise use -g cargo:monolith` once.

Without mise, the plain cargo equivalents work: `cargo run`, `cargo test`, `cargo build --release`.

## Contributing

Feel free to open issues and pull requests. I want to keep the code very simple and accessible to beginners. The goal is not to create another feature-rich note-taking app, but to keep it simple and fast.
A "one big text file" idea is very powerful and I just want to make it slightly enhanced.
