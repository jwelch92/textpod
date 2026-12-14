use axum::{
    extract::{DefaultBodyLimit, Multipart, Path, State},
    http::{header, StatusCode},
    response::Html,
    routing::{get, post, put},
    Json, Router,
};
use base64::{display::Base64Display, engine::general_purpose::STANDARD};
use chrono::Local;
use clap::Parser;
use comrak::{markdown_to_html, Options};
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self},
    io::Write,
    net::SocketAddr,
    path::PathBuf,
    process,
    sync::{Arc, Mutex},
};
use tokio::process::Command;
use tokio::spawn;
use tokio::sync::watch;
use tower_http::services::ServeDir;
use tracing::{error, info};

mod client;
mod sync;

const INDEX_HTML: &str = include_str!("index.html");
const FAVICON_SVG: &[u8] = include_bytes!("favicon.svg");
const SW_JS: &str = include_str!("sw.js");
const MANIFEST: &str = include_str!("manifest.webmanifest");
// favicon.svg drawn light on dark at 512px: home-screen icons can't use the SVG's currentColor
const ICON_PNG: &[u8] = include_bytes!("icon.png");

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
// Without a command, runs the server. With one, talks to a running server.
struct Args {
    #[command(subcommand)]
    command: Option<client::Command>,
    /// The server the commands talk to
    #[arg(
        long,
        global = true,
        env = "TEXTPOD_SERVER",
        default_value = "http://localhost:3000"
    )]
    server: String,
    /// Change to DIR before doing anything
    #[arg(short = 'C', long, value_name = "DIR")]
    base_directory: Option<PathBuf>,
    /// Port number for the server
    #[arg(short, long, default_value_t = 3000)]
    port: u16,
    /// Listen address for the server
    #[arg(short, long, default_value = "127.0.0.1")]
    listen: String,
    /// Save notes in FILE
    #[arg(short = 'f', long, value_name = "FILE", default_value = "notes.md")]
    notes_file: PathBuf,
    /// Keep notes in sync with the textpod server at URL, e.g. https://textpod.example.ts.net
    #[arg(long, value_name = "URL")]
    sync: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    id: String,
    timestamp: String,
    content: String,
    html: String,
}

/// The two documents. A task is a `Note` in a different file format, so tasks share the
/// notes' API handlers, offline queue and sync.
#[derive(Clone, Copy, PartialEq)]
enum List {
    Notes,
    Tasks,
}

impl List {
    /// Where the list's API lives
    fn path(self) -> &'static str {
        match self {
            List::Notes => "/notes",
            List::Tasks => "/tasks",
        }
    }

    fn parse(self, text: &str) -> (Vec<Note>, bool) {
        match self {
            List::Notes => parse_notes(text),
            List::Tasks => parse_tasks(text),
        }
    }

    fn block(self, note: &Note) -> String {
        match self {
            List::Notes => note_block(note),
            List::Tasks => format!("- {} <!-- #{} -->\n", note.content, note.id),
        }
    }

    /// Content as a reload of the file would give it, so memory and disk always match
    fn clean(self, content: &str) -> String {
        match self {
            // "---" would collide with the note separator in notes.md
            List::Notes => content.trim().replace("---", "<hr>"),
            List::Tasks => task_content(content),
        }
    }

    fn html(self, content: &str) -> String {
        match self {
            List::Notes => md_to_html(content),
            // Without the "[ ] ": the page draws its own checkbox
            List::Tasks => md_to_html(&content[4..]),
        }
    }
}

#[derive(Clone)]
struct AppState {
    /// Which document `notes` and `notes_file` hold
    list: List,
    html: String,
    notes: Arc<Mutex<Vec<Note>>>,
    notes_file: PathBuf,
    /// Goes up on every change to notes or attachments; /sync/events streams it
    changes: Arc<watch::Sender<u64>>,
    /// Becomes true at shutdown, so open event streams end instead of holding the server up
    stopping: watch::Receiver<bool>,
    page_saver: PageSaver,
}

/// How `+https://...` links get a saved local copy, decided once at startup
#[derive(Clone, Copy, Debug, PartialEq)]
enum PageSaver {
    /// monolith compiled in (`--features monolith`)
    #[cfg(feature = "monolith")]
    BuiltIn,
    /// A `monolith` binary on PATH
    Binary,
    /// Neither: `+https://...` becomes a plain link
    Unavailable,
}

fn detect_page_saver() -> PageSaver {
    #[cfg(feature = "monolith")]
    return PageSaver::BuiltIn;
    // Run it rather than look for it on PATH: a mise shim can be on PATH with no monolith behind it
    #[allow(unreachable_code)]
    let works = std::process::Command::new("monolith")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if works {
        PageSaver::Binary
    } else {
        PageSaver::Unavailable
    }
}

/// Saves `url` as a single HTML file at `path`
async fn save_page(saver: PageSaver, url: &str, path: &str) -> Result<(), String> {
    match saver {
        #[cfg(feature = "monolith")]
        PageSaver::BuiltIn => {
            let (url, path) = (url.to_string(), path.to_string());
            // monolith's HTTP client blocks
            tokio::task::spawn_blocking(move || save_page_built_in(&url, &path))
                .await
                .map_err(|e| e.to_string())?
        }
        PageSaver::Binary => {
            let out = Command::new("monolith")
                .args([url, "-o", path])
                .output()
                .await
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }
        PageSaver::Unavailable => Err("monolith is not available".into()),
    }
}

#[cfg(feature = "monolith")]
fn save_page_built_in(url: &str, path: &str) -> Result<(), String> {
    use monolith::{
        core::{create_monolithic_document, MonolithOptions},
        session::Session,
    };
    // The same defaults the monolith command uses
    let options = MonolithOptions {
        silent: true,
        timeout: 120,
        threads: 30,
        user_agent: Some(
            "Mozilla/5.0 (X11; Ubuntu; Linux x86_64; rv:135.0) Gecko/20100101 Firefox/135.0".into(),
        ),
        ..Default::default()
    };
    let (html, _title) =
        create_monolithic_document(Session::new(None, None, options), url.to_string())
            .map_err(|e| e.to_string())?;
    fs::write(path, html).map_err(|e| e.to_string())
}

impl AppState {
    fn changed(&self) {
        self.changes.send_modify(|version| *version += 1);
    }
}

#[derive(Deserialize, Default)]
struct Config {
    #[serde(default)]
    shortcuts: ShortcutsConfig,
}

#[derive(Deserialize, Serialize)]
struct ShortcutsConfig {
    #[serde(default = "default_save_shortcut")]
    save: String,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        Self {
            save: default_save_shortcut(),
        }
    }
}

fn default_save_shortcut() -> String {
    "Ctrl+Enter".to_string()
}

const CONTENT_LENGTH_LIMIT: usize = 500 * 1024 * 1024; // allow uploading up to 500mb files... overkill?

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let args = Args::parse();

    // ureq is built without a default crypto provider (see Cargo.toml). ring lacks
    // post-quantum key exchange, hence the deprecation; over a tailnet, WireGuard already
    // wraps this traffic. Switch to aws-lc-rs once the Windows cross-build can take it.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    if let Some(command) = args.command {
        if let Err(e) = client::run(command, &args.server) {
            eprintln!("error: {e}");
            process::exit(1);
        }
        return;
    }

    if let Some(path) = args.base_directory {
        if let Err(e) = env::set_current_dir(&path) {
            error!("could not change directory to {}: {e}", path.display());
            process::exit(1);
        }
    }

    let config: Config = match fs::read_to_string("textpod.toml") {
        Ok(contents) => match toml::from_str(&contents) {
            Ok(cfg) => cfg,
            Err(e) => {
                error!("failed to parse textpod.toml: {e}; using defaults");
                Config::default()
            }
        },
        Err(_) => Config::default(),
    };

    if let Err(e) = fs::create_dir_all("attachments") {
        error!(
            "could not create attachments directory in {}: {e}",
            env::current_dir().unwrap().display()
        );
        process::exit(1);
    }

    let favicon = Base64Display::new(FAVICON_SVG, &STANDARD);
    let shortcuts_json =
        serde_json::to_string(&config.shortcuts).expect("failed to serialize shortcuts config");
    let page_saver = detect_page_saver();
    let html = INDEX_HTML
        .replace(
            "{{FAVICON}}",
            format!("data:image/svg+xml;base64,{favicon}").as_str(),
        )
        .replace("{{SHORTCUTS_CONFIG}}", &shortcuts_json)
        .replace("{{SAVE_SHORTCUT_DISPLAY}}", &config.shortcuts.save)
        .replace(
            "{{SAVE_PAGES_HINT}}",
            if page_saver == PageSaver::Unavailable {
                ""
            } else {
                "&#10;Start links with + to save local copies."
            },
        );

    let notes = Arc::new(Mutex::new(load_notes(List::Notes, &args.notes_file)));
    // notes.md -> notes.todo.md, so every notes file has its own
    let tasks_file = args.notes_file.with_extension("todo.md");
    let tasks = Arc::new(Mutex::new(load_notes(List::Tasks, &tasks_file)));

    // Start from the clock, so a restarted server never repeats a version a client has seen
    let first_version = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let (stop, stopping) = watch::channel(false);
    let state = AppState {
        list: List::Notes,
        html,
        notes,
        notes_file: args.notes_file,
        changes: Arc::new(watch::channel(first_version).0),
        stopping,
        page_saver,
    };
    let tasks_state = AppState {
        list: List::Tasks,
        notes: tasks,
        notes_file: tasks_file,
        ..state.clone()
    };
    match state.page_saver {
        PageSaver::Unavailable => {
            info!("monolith not found: links starting with + are kept as plain links, not saved")
        }
        saver => info!("Saving web pages with monolith ({saver:?})"),
    }

    if let Some(url) = args.sync {
        let url = url.trim_end_matches('/').to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            error!("--sync needs an http:// or https:// URL, got {url}");
            process::exit(1);
        }
        spawn(sync::run(state.clone(), tasks_state.clone(), url));
    }

    let task_routes = Router::new()
        .route("/tasks", get(get_notes).post(save_note))
        .route(
            "/tasks/:id",
            get(get_note).put(update_note).delete(delete_note),
        )
        .with_state(tasks_state);

    let app = Router::new()
        .route("/", get(index))
        // no-cache so browsers pick up a new service worker promptly
        .route(
            "/sw.js",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript"),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    SW_JS,
                )
            }),
        )
        .route(
            "/manifest.webmanifest",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/manifest+json")],
                    MANIFEST,
                )
            }),
        )
        .route(
            "/icon.png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], ICON_PNG) }),
        )
        .route(
            "/favicon.svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], FAVICON_SVG) }),
        )
        .route("/notes", get(get_notes).post(save_note))
        .route(
            "/notes/:id",
            get(get_note).put(update_note).delete(delete_note),
        )
        .route("/upload", post(upload_file))
        .route("/sync/events", get(sync::events))
        .route("/sync/attachments", get(sync::list_attachments_handler))
        .route("/sync/attachments/*path", put(sync::put_attachment))
        .layer(DefaultBodyLimit::max(CONTENT_LENGTH_LIMIT))
        .nest_service("/attachments", ServeDir::new("attachments"))
        .with_state(state)
        .merge(task_routes);

    let server_details = format!("{}:{}", args.listen, args.port);
    let addr: SocketAddr = server_details
        .parse()
        .expect("Unable to parse socket address");
    info!("Starting server on http://{}", addr);

    if let Ok(listener) = tokio::net::TcpListener::bind(&addr).await {
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown(stop))
            .await
        {
            error!("Server error: {}", e);
        }
    }
}

async fn shutdown(stop: watch::Sender<bool>) {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install ctrl + c handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("It's supposed to run in a unix system.")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    let _ = stop.send(true);
}

/// Loads notes, giving an id to any note that lacks one (e.g. added by hand in an editor)
/// and saving those ids back so they stay stable across restarts.
fn load_notes(list: List, file: &PathBuf) -> Vec<Note> {
    let Ok(content) = fs::read_to_string(file) else {
        return Vec::new();
    };
    let (notes, assigned_ids) = list.parse(&content);
    if assigned_ids {
        match write_notes(list, file, &notes) {
            Ok(()) => info!("Added ids to notes in {}", file.display()),
            Err(e) => {
                // Without saved ids they would change on every restart; refuse rather than drift.
                error!("could not save note ids to {}: {e}", file.display());
                process::exit(1);
            }
        }
    }
    notes
}

/// Parses notes.md. Each note's header line is `<timestamp> #<id>`; a header with
/// only `<timestamp>` gets a new id. Returns the notes and whether any were given a new id.
fn parse_notes(content: &str) -> (Vec<Note>, bool) {
    let mut assigned_ids = false;
    let notes = content
        .split("\n\n---\n\n")
        .filter(|s| !s.trim().is_empty())
        .map(|block| {
            let (header, content) = match block.split_once('\n') {
                Some((header, content)) => (header.trim(), content.trim()),
                None => ("", block.trim()),
            };
            let (timestamp, id) = match header.split_once(" #") {
                Some((ts, id)) if valid_id(id) => (ts.to_string(), id.to_string()),
                _ => {
                    assigned_ids = true;
                    let ts = if header.is_empty() {
                        Local::now().format(TIMESTAMP_FORMAT).to_string()
                    } else {
                        header.to_string()
                    };
                    (ts, new_id())
                }
            };
            Note {
                id,
                timestamp,
                content: content.to_string(),
                html: md_to_html(content),
            }
        })
        .collect();
    (notes, assigned_ids)
}

/// Parses notes.todo.md: one Markdown task per line, with its id in a comment that Markdown
/// viewers hide. Any other line becomes a task too, so nothing typed by hand is lost.
/// Returns the tasks and whether the file needs saving, as parse_notes does.
fn parse_tasks(text: &str) -> (Vec<Note>, bool) {
    // A missing last newline would glue the next added task onto the last line
    let mut needs_saving = !text.is_empty() && !text.ends_with('\n');
    let mut seen = std::collections::HashSet::new();
    let tasks = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let with_id = line
                .trim_end()
                .strip_suffix(" -->")
                .and_then(|line| line.rsplit_once("<!-- #"))
                .filter(|(_, id)| valid_id(id));
            let (raw, id) = match with_id {
                Some((raw, id)) if seen.insert(id.to_string()) => (raw, id.to_string()),
                // No id yet, or a line copied along with its id
                other => {
                    needs_saving = true;
                    (other.map_or(line, |(raw, _)| raw), new_id())
                }
            };
            let content = task_content(raw);
            Note {
                id,
                timestamp: String::new(),
                html: List::Tasks.html(&content),
                content,
            }
        })
        .collect();
    (tasks, needs_saving)
}

/// Any text as a one-line task: `[ ] text` or `[x] text`
fn task_content(raw: &str) -> String {
    let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line
        .strip_prefix("- ")
        .or(line.strip_prefix("* "))
        .unwrap_or(&line);
    // The box must stand alone: "[x](https://...)" is a link
    let after = |mark| {
        line.strip_prefix(mark)
            .filter(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    let (mark, text) = match (after("[x]").or(after("[X]")), after("[ ]")) {
        (Some(text), _) => ("[x]", text),
        (_, Some(text)) => ("[ ]", text),
        _ => ("[ ]", line),
    };
    format!("{mark} {}", text.trim())
}

fn note_block(note: &Note) -> String {
    format!(
        "{} #{}\n{}\n\n---\n\n",
        note.timestamp, note.id, note.content
    )
}

/// Rewrites a whole list file via a temp file + rename, so a crash mid-write can't truncate it.
fn write_notes(list: List, file: &std::path::Path, notes: &[Note]) -> std::io::Result<()> {
    let tmp = file.with_extension("md.tmp");
    fs::write(
        &tmp,
        notes.iter().map(|n| list.block(n)).collect::<String>(),
    )?;
    fs::rename(&tmp, file)
}

/// 128-bit random hex id. Ids must stay unique across devices once sync exists.
fn new_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    // RandomState is seeded from OS randomness, which avoids adding a `rand`/`uuid` dependency.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let half = |salt: u8| {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u64(count);
        h.write_u8(salt);
        h.finish()
    };
    format!("{:016x}{:016x}", half(0), half(1))
}

// route / (root)
async fn index(State(state): State<AppState>) -> Html<String> {
    Html(state.html)
}

// GET /notes
async fn get_notes(State(state): State<AppState>) -> Json<Vec<Note>> {
    let notes = state.notes.lock().unwrap();
    Json(notes.iter().cloned().collect::<Vec<_>>())
}

fn not_found(id: &str) -> (StatusCode, String) {
    (StatusCode::NOT_FOUND, format!("no note with id {id}"))
}

// GET /notes/:id
async fn get_note(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Note>, (StatusCode, String)> {
    let notes = state.notes.lock().unwrap();
    let note = notes
        .iter()
        .find(|n| n.id == id)
        .ok_or_else(|| not_found(&id))?;
    Ok(Json(note.clone()))
}

// PUT /notes/:id — replaces a note's content, keeping its id and creation timestamp
async fn update_note(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(content): Json<String>,
) -> Result<Json<Note>, (StatusCode, String)> {
    let content = state.list.clean(&content);
    let mut notes = state.notes.lock().unwrap();
    let mut updated = notes.clone();
    let note = updated
        .iter_mut()
        .find(|n| n.id == id)
        .ok_or_else(|| not_found(&id))?;
    note.html = state.list.html(&content);
    note.content = content;
    let note = note.clone();

    // Write first so memory never shows an edit that isn't on disk
    write_notes(state.list, &state.notes_file, &updated)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    *notes = updated;
    drop(notes);
    state.changed();

    info!("Note updated: {}", id);
    Ok(Json(note))
}

// DELETE /notes/:id
async fn delete_note(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let mut notes = state.notes.lock().unwrap();
    let mut remaining = notes.clone();
    let before = remaining.len();
    remaining.retain(|n| n.id != id);
    if remaining.len() == before {
        return Err(not_found(&id));
    }

    write_notes(state.list, &state.notes_file, &remaining)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    *notes = remaining;
    drop(notes);
    state.changed();

    info!("Note deleted: {}", id);
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NewNote {
    Plain(String),
    // Sent by offline-capable clients: a client-made id makes retried sends idempotent,
    // and the timestamp records when the note was written rather than when it arrived.
    WithId {
        id: String,
        content: String,
        timestamp: Option<String>,
    },
}

const TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

// POST /notes — body is the note text, or {id, content, timestamp?}
async fn save_note(
    State(state): State<AppState>,
    Json(body): Json<NewNote>,
) -> Result<(), StatusCode> {
    let (id, mut content, timestamp) = match body {
        NewNote::Plain(content) => (new_id(), content, None),
        NewNote::WithId {
            id,
            content,
            timestamp,
        } => {
            let bad_timestamp = timestamp.as_deref().is_some_and(|t| {
                chrono::NaiveDateTime::parse_from_str(t, TIMESTAMP_FORMAT).is_err()
            });
            if !valid_id(&id) || bad_timestamp {
                return Err(StatusCode::BAD_REQUEST);
            }
            (id, content, timestamp)
        }
    };

    content = state.list.clean(&content);
    let links_to_download: Vec<String> = content
        .split_whitespace()
        .filter(|word| word.starts_with("+http"))
        .map(|s| s.to_string())
        .collect();

    let links_to_download = if state.page_saver == PageSaver::Unavailable {
        // No way to save pages: keep each one as a plain link
        for link in &links_to_download {
            content = content.replace(link, &link[1..]);
        }
        Vec::new()
    } else {
        links_to_download
    };

    if !links_to_download.is_empty() {
        fs::create_dir_all("attachments/webpages")
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    }

    for link in &links_to_download {
        let url = &link[1..];
        let escaped_filename = url_to_safe_filename(url);
        let filepath = format!("attachments/webpages/{}.html", escaped_filename);
        content = content.replace(link, &format!("{} ([local copy](/{}))", url, filepath));
    }

    let timestamp = match state.list {
        List::Notes => {
            timestamp.unwrap_or_else(|| Local::now().format(TIMESTAMP_FORMAT).to_string())
        }
        List::Tasks => String::new(), // notes.todo.md has no timestamps
    };
    let html = state.list.html(&content);
    let note = Note {
        id: id.clone(),
        timestamp: timestamp.clone(),
        content,
        html,
    };

    {
        // Hold the lock across the append so a concurrent delete/update rewrite can't interleave
        let mut notes = state.notes.lock().unwrap();
        if notes.iter().any(|n| n.id == id) {
            return Ok(()); // a retry of a note that already arrived
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&state.notes_file)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        file.write_all(state.list.block(&note).as_bytes())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        notes.push(note);
    }
    state.changed();

    info!("Note created: {} ({})", timestamp, id);

    if !links_to_download.is_empty() {
        spawn(async move {
            for link in links_to_download {
                let url = &link[1..];
                let escaped_filename = url_to_safe_filename(url);
                let filepath = format!("attachments/webpages/{}.html", escaped_filename);
                // Download under a hidden .part name (which sync skips), so a half-written
                // page is never synced or served; rename once complete
                let partpath = format!("attachments/webpages/.{escaped_filename}.html.part");

                info!("Downloading webpage: {}", url);
                let result = save_page(state.page_saver, url, &partpath)
                    .await
                    .and_then(|()| fs::rename(&partpath, &filepath).map_err(|e| e.to_string()));
                if result.is_ok() {
                    state.changed(); // a new attachment for sync to pick up
                    continue;
                }
                let _ = fs::remove_file(&partpath);
                error!("Failed to download webpage {url}: {}", result.unwrap_err());

                let mut notes = state.notes.lock().unwrap();
                let mut updated = notes.clone();
                // The note may have been deleted while the download ran
                let Some(note) = updated.iter_mut().find(|n| n.id == id) else {
                    continue;
                };
                note.content = note.content.replace(
                    &format!("([local copy](/{}))", filepath),
                    "(local copy failed)",
                );
                note.html = state.list.html(&note.content);
                match write_notes(state.list, &state.notes_file, &updated) {
                    Ok(()) => *notes = updated,
                    Err(e) => error!("could not update notes file: {e}"),
                }
                drop(notes);
                state.changed();
            }
        });
    }

    Ok(())
}

// route POST /upload
async fn upload_file(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Json<String>, StatusCode> {
    // Only the first file field is used
    if let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?
    {
        let name = field
            .file_name()
            .and_then(safe_upload_name)
            .ok_or(StatusCode::BAD_REQUEST)?
            .to_string();
        let data = field.bytes().await.map_err(|_| StatusCode::BAD_REQUEST)?;

        info!("Uploading file: {}", name);

        // A new folder per upload keeps the file's own name and can't collide with an
        // upload made on another device, so sync can treat attachments as never changing.
        let folder = &new_id()[..16];
        let dir = PathBuf::from(sync::ATTACHMENTS).join(folder);
        fs::create_dir_all(&dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let path = dir.join(&name);
        fs::write(&path, data).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

        state.changed();
        info!("File saved as {}", path.display());
        return Ok(Json(format!("/attachments/{folder}/{name}")));
    }

    error!("Error uploading file");
    Err(StatusCode::BAD_REQUEST)
}

// UTILS

/// Keeps only the final path component of a client-supplied filename, so an upload
/// named e.g. `../../.bashrc` can't write outside `attachments/`.
fn safe_upload_name(name: &str) -> Option<&str> {
    // `\` and `:` (Windows drive prefix, e.g. `C:x`) count as separators on every OS
    let base = name.rsplit(['/', '\\', ':']).next()?;
    match base {
        "" | "." | ".." => None,
        _ => Some(base),
    }
}

fn md_to_html(markdown: &str) -> String {
    let mut options = Options::default();
    options.extension.strikethrough = true;
    options.extension.tagfilter = true;
    options.extension.table = true;
    options.extension.autolink = true;
    options.extension.tasklist = true;
    options.extension.superscript = true;
    options.render.unsafe_ = true;
    options.render.hardbreaks = true;
    markdown_to_html(markdown, &options)
}

fn url_to_safe_filename(url: &str) -> String {
    let mut safe_name = String::with_capacity(url.len());

    let stripped_url = url
        .trim()
        .strip_prefix("http://")
        .unwrap_or(url)
        .strip_prefix("https://")
        .unwrap_or(url);

    for c in stripped_url.chars() {
        match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => safe_name.push('_'),
            c if c.is_alphanumeric() || c == '-' || c == '.' || c == '_' => safe_name.push(c),
            _ => safe_name.push('_'),
        }
    }

    safe_name.trim_matches(|c| c == '.' || c == ' ').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_notes_get_ids_and_round_trip() {
        let legacy =
            "2024-01-01 10:00:00\nfirst\n\n---\n\n2024-01-02 11:00:00\nsecond\nline\n\n---\n\n";
        let (notes, assigned) = parse_notes(legacy);
        assert!(assigned);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].timestamp, "2024-01-01 10:00:00");
        assert_eq!(notes[1].content, "second\nline");
        assert_ne!(notes[0].id, notes[1].id);

        let saved: String = notes.iter().map(note_block).collect();
        let (reloaded, assigned) = parse_notes(&saved);
        assert!(!assigned, "ids must survive a reload");
        let ids = |n: &[Note]| n.iter().map(|n| n.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&reloaded), ids(&notes));
        assert_eq!(reloaded[0].timestamp, notes[0].timestamp);
        assert_eq!(reloaded[1].content, notes[1].content);
    }

    #[test]
    fn tasks_round_trip_as_markdown() {
        let by_hand =
            "# Groceries\n- [ ] milk\n\n  * [X] eggs  \n- [x](https://a.b) link\n- [ ]\nlast";
        let (tasks, needs_saving) = parse_tasks(by_hand);
        assert!(needs_saving);
        let contents: Vec<_> = tasks.iter().map(|t| t.content.as_str()).collect();
        assert_eq!(
            contents,
            [
                "[ ] # Groceries",
                "[ ] milk",
                "[x] eggs",
                "[ ] [x](https://a.b) link",
                "[ ] ",
                "[ ] last"
            ]
        );

        let saved: String = tasks.iter().map(|t| List::Tasks.block(t)).collect();
        let (reloaded, needs_saving) = parse_tasks(&saved);
        assert!(!needs_saving);
        assert_eq!(reloaded, tasks);

        // A line copied in an editor, id included, is a new task
        let (copied, needs_saving) = parse_tasks(&format!("{saved}{saved}"));
        assert!(needs_saving);
        let ids: std::collections::HashSet<_> = copied.iter().map(|t| &t.id).collect();
        assert_eq!(ids.len(), 12);
        assert_eq!(copied[6].content, "[ ] # Groceries");

        assert_eq!(
            task_content("two\nlines --- here"),
            "[ ] two lines --- here"
        );
    }

    #[tokio::test]
    async fn post_with_client_id_is_idempotent() {
        let dir = env::temp_dir().join(format!("textpod-test-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        let state = AppState {
            list: List::Notes,
            html: String::new(),
            notes: Arc::new(Mutex::new(Vec::new())),
            notes_file: dir.join("notes.md"),
            changes: Arc::new(watch::channel(0).0),
            stopping: watch::channel(false).1,
            page_saver: PageSaver::Unavailable,
        };
        let note = |id: &str, ts: Option<&str>| {
            Json(NewNote::WithId {
                id: id.into(),
                content: "written offline".into(),
                timestamp: ts.map(Into::into),
            })
        };

        let ts = Some("2026-01-02 03:04:05");
        assert!(save_note(State(state.clone()), note("abc123", ts))
            .await
            .is_ok());
        assert!(save_note(State(state.clone()), note("abc123", ts))
            .await
            .is_ok());
        let (saved, _) = parse_notes(&fs::read_to_string(&state.notes_file).unwrap());
        assert_eq!(saved.len(), 1, "a retried send must not duplicate the note");
        assert_eq!(saved[0].id, "abc123");
        assert_eq!(saved[0].timestamp, "2026-01-02 03:04:05");

        // Nothing can save pages here (PageSaver::Unavailable): a + link stays a plain link
        let plus_link = Json(NewNote::WithId {
            id: "withlink".into(),
            content: "read +https://example.com/a later".into(),
            timestamp: None,
        });
        assert!(save_note(State(state.clone()), plus_link).await.is_ok());
        let (saved, _) = parse_notes(&fs::read_to_string(&state.notes_file).unwrap());
        assert_eq!(saved[1].content, "read https://example.com/a later");

        for (id, ts) in [("../x", None), ("", None), ("ok1", Some("yesterday"))] {
            let result = save_note(State(state.clone()), note(id, ts)).await;
            assert_eq!(result, Err(StatusCode::BAD_REQUEST), "id {id:?} ts {ts:?}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ids_are_unique_hex() {
        let ids: std::collections::HashSet<_> = (0..10_000).map(|_| new_id()).collect();
        assert_eq!(ids.len(), 10_000);
        assert!(ids
            .iter()
            .all(|id| id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit())));
    }

    #[test]
    fn upload_names_cannot_escape_attachments() {
        assert_eq!(safe_upload_name("photo.png"), Some("photo.png"));
        assert_eq!(safe_upload_name("../../.bashrc"), Some(".bashrc"));
        assert_eq!(safe_upload_name("..\\..\\evil.exe"), Some("evil.exe"));
        assert_eq!(safe_upload_name("C:evil.exe"), Some("evil.exe"));
        assert_eq!(safe_upload_name("/etc/passwd"), Some("passwd"));
        assert_eq!(safe_upload_name(".."), None);
        assert_eq!(safe_upload_name("dir/"), None);
        assert_eq!(safe_upload_name(""), None);
    }
}
