//! `textpod --sync <url>`: keeps this instance's notes.md, and its task list, in step with
//! another textpod server. Tasks sync exactly as notes do; below, "note" means either.
//!
//! Each round compares three versions of every note, by id: the state after the last sync
//! (kept in a hidden file next to notes.md), the local notes.md, and the server. A side that
//! changed since the last sync wins; when both changed, neither edit is dropped. notes.md is
//! read from disk, so edits made to it by hand sync the same way as edits made in the page.
//! Attachments sync first, so a note never arrives before the files it links to. They
//! are files that never change once written (each upload gets its own folder), so a file one
//! side lacks is simply copied over. Nothing deletes attachments, so neither does sync.

use crate::{new_id, write_notes, AppState, Note, TIMESTAMP_FORMAT};
use axum::{
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
    Json,
};
use futures_util::Stream;
use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    fs,
    io::{self, BufRead, BufReader, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::Notify;
use tracing::{debug, error, info, warn};

pub const ATTACHMENTS: &str = "attachments";

/// Rounds normally start the moment something changes (see `run`); this is the fallback
/// for when the event stream is down.
const INTERVAL: Duration = Duration::from_secs(60);

type Error = Box<dyn std::error::Error + Send + Sync>;

pub async fn run(state: AppState, tasks: AppState, remote: String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    info!("Syncing with {remote}");
    let remote_changed = Arc::new(Notify::new());
    listen_for_remote_changes(remote.clone(), remote_changed.clone());
    let mut local_changes = state.changes.subscribe();
    loop {
        let (st, ta, rem, ag) = (state.clone(), tasks.clone(), remote.clone(), agent.clone());
        // ureq is blocking, and the notes lock is a std Mutex: run the whole round off the async threads
        let round = tokio::task::spawn_blocking(move || -> Result<(), Error> {
            let copied = sync_attachments(&ag, &rem)?;
            if copied > 0 {
                st.changed();
                info!("Synced: copied {copied} attachment(s)");
            }
            for list in [&st, &ta] {
                if let Some(summary) = sync_once(list, &ag, &rem)? {
                    info!("Synced {}: {summary}", list.list.path());
                }
            }
            Ok(())
        });
        match round.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("Sync failed, will retry: {e}"),
            Err(e) => warn!("Sync round panicked: {e}"),
        }

        // Notify, then pull: wait for any sign of a change, then run the same round again.
        // What the round itself changed doesn't count.
        local_changes.borrow_and_update();
        let seen = file_stamp(&state.notes_file);
        let seen_tasks = file_stamp(&tasks.notes_file);
        tokio::select! {
            _ = remote_changed.notified() => {}
            _ = local_changes.changed() => {}
            _ = edited_by_hand(&state.notes_file, seen) => {}
            _ = edited_by_hand(&tasks.notes_file, seen_tasks) => {}
            _ = tokio::time::sleep(INTERVAL) => {}
        }
    }
}

/// Size and modified time of a file, to notice edits made outside textpod
fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Returns once the file looks different from `seen`. Checking once a second is cheaper and
/// more reliable than a file watcher: many editors save by replacing the file.
async fn edited_by_hand(path: &Path, seen: Option<(SystemTime, u64)>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if file_stamp(path) != seen {
            return;
        }
    }
}

/// Follows the server's /sync/events on a background thread and wakes the sync loop
/// whenever the server's change counter moves. Reconnects forever.
fn listen_for_remote_changes(remote: String, wake: Arc<Notify>) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        // The server sends a keep-alive every 15s; silence for longer means the connection died
        .timeout_per_read(Some(Duration::from_secs(45)))
        .build()
        .into();
    std::thread::spawn(move || {
        let mut last_version: Option<String> = None;
        loop {
            let mut follow = || -> Result<(), Error> {
                let response = agent.get(format!("{remote}/sync/events")).call()?;
                for line in BufReader::new(response.into_body().into_reader()).lines() {
                    let line = line?;
                    let Some(version) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let version = version.trim().to_string();
                    // The first version after (re)connecting differs if anything changed meanwhile
                    if last_version.as_ref().is_some_and(|last| *last != version) {
                        wake.notify_one();
                    }
                    last_version = Some(version);
                }
                Ok(())
            };
            if let Err(e) = follow() {
                debug!("Change stream from {remote} dropped: {e}");
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

// GET /sync/events: the change counter now and after every change, as server-sent events
pub async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let start = (state.changes.subscribe(), state.stopping.clone(), true);
    let stream =
        futures_util::stream::unfold(start, |(mut changes, mut stopping, first)| async move {
            if !first {
                tokio::select! {
                    changed = changes.changed() => changed.ok()?,
                    _ = stopping.wait_for(|stop| *stop) => return None,
                }
            }
            let version = *changes.borrow_and_update();
            let event = Event::default().data(version.to_string());
            Some((Ok(event), (changes, stopping, false)))
        });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// `notes.md` -> `.notes.md.synced`, next to it
fn base_path(notes_file: &Path) -> PathBuf {
    let name = notes_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "notes.md".into());
    notes_file.with_file_name(format!(".{name}.synced"))
}

/// One round for one list. Returns a summary when anything changed.
fn sync_once(state: &AppState, agent: &ureq::Agent, remote: &str) -> Result<Option<String>, Error> {
    let list = state.list;
    let base_file = &base_path(&state.notes_file);
    let url = &format!("{remote}{}", list.path());

    let local_text = {
        let mut notes = state.notes.lock().unwrap();
        let text = fs::read_to_string(&state.notes_file).unwrap_or_default();
        let (local, assigned_ids) = list.parse(&text);
        if assigned_ids {
            // Save ids given to hand-written notes before sending them, so a retry reuses them
            write_notes(list, &state.notes_file, &local)?;
            *notes = local;
            fs::read_to_string(&state.notes_file)?
        } else {
            text
        }
    };
    let (local, _) = list.parse(&local_text);
    let base = fs::read_to_string(base_file)
        .map(|text| list.parse(&text).0)
        .unwrap_or_default();
    let remote_notes: Vec<Note> = agent.get(url).call()?.body_mut().read_json()?;

    let plan = merge(&base, &local, &remote_notes);
    // Sending is idempotent (ids), so a round that fails halfway is simply redone next time
    for change in &plan.push {
        send(agent, url, change)?;
    }

    let mut notes = state.notes.lock().unwrap();
    if fs::read_to_string(&state.notes_file).unwrap_or_default() != local_text {
        // notes.md changed during this round; the next round picks that up
        return Ok(None);
    }
    // Write only what changed: every write counts as a local change and wakes the loop
    let pulled = !same_notes(&plan.merged, &local);
    if pulled {
        write_notes(list, &state.notes_file, &plan.merged)?;
    }
    if !same_notes(&plan.merged, &base) {
        write_notes(list, base_file, &plan.merged)?;
    }
    // Memory can trail notes.md after a hand edit, even when nothing was pulled
    let memory_changed = *notes != plan.merged;
    if memory_changed {
        *notes = plan.merged;
    }
    drop(notes);
    if memory_changed {
        state.changed();
    }

    Ok((pulled || !plan.push.is_empty()).then(|| {
        format!(
            "sent {} change(s){}{}",
            plan.push.len(),
            if pulled {
                ", updated the local copy"
            } else {
                ""
            },
            if plan.conflicts > 0 {
                format!(", kept {} conflicting edit(s) separately", plan.conflicts)
            } else {
                String::new()
            }
        )
    }))
}

fn same_notes(a: &[Note], b: &[Note]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.id == b.id && a.content == b.content)
}

/// Copies attachments each side lacks to the other. Returns how many were copied.
fn sync_attachments(agent: &ureq::Agent, remote: &str) -> Result<usize, Error> {
    let theirs: HashSet<String> = agent
        .get(format!("{remote}/sync/attachments"))
        .call()?
        .body_mut()
        .read_json::<Vec<String>>()?
        .into_iter()
        .collect();
    let ours: HashSet<String> = list_attachments()?.into_iter().collect();

    let mut copied = 0;
    for rel in theirs.difference(&ours) {
        let Some(path) = attachment_path(rel) else {
            warn!("Skipping attachment with an unsafe path from the server: {rel:?}");
            continue;
        };
        let response = agent
            .get(format!("{remote}/attachments/{}", encode_path(rel)))
            .call()?;
        let mut body = response.into_body().into_reader();
        write_new_file(&path, |file| io::copy(&mut body, file).map(|_| ()))?;
        copied += 1;
    }
    for rel in ours.difference(&theirs) {
        let path = attachment_path(rel).ok_or("unsafe local attachment path")?;
        agent
            .put(format!("{remote}/sync/attachments/{}", encode_path(rel)))
            .send(fs::File::open(path)?)?;
        copied += 1;
    }
    Ok(copied)
}

// GET /sync/attachments: every attachment's path, relative to attachments/
pub async fn list_attachments_handler() -> Result<Json<Vec<String>>, StatusCode> {
    list_attachments().map(Json).map_err(|e| {
        error!("could not list attachments: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

// PUT /sync/attachments/*path: stores a file another textpod has; never replaces one
pub async fn put_attachment(
    State(state): State<AppState>,
    UrlPath(rel): UrlPath<String>,
    body: Bytes,
) -> StatusCode {
    let Some(path) = attachment_path(&rel) else {
        return StatusCode::BAD_REQUEST;
    };
    if path.exists() {
        return StatusCode::OK; // same path, same file: already here
    }
    match write_new_file(&path, |file| file.write_all(&body)) {
        Ok(()) => {
            state.changed();
            StatusCode::CREATED
        }
        Err(e) => {
            error!("could not save attachment {rel}: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// Paths of all files under attachments/, `/`-separated. Skips unfinished writes and symlinks.
fn list_attachments() -> io::Result<Vec<String>> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue; // not UTF-8: can't be named in a URL reliably
            };
            let kind = entry.file_type()?;
            if kind.is_symlink() || (name.starts_with('.') && name.ends_with(".part")) {
                continue;
            }
            let rel = format!("{prefix}{name}");
            if kind.is_dir() {
                walk(&entry.path(), &format!("{rel}/"), out)?;
            } else {
                out.push(rel);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    match walk(Path::new(ATTACHMENTS), "", &mut out) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(out),
    }
}

/// attachments/<rel>, or None if `rel` could point anywhere else (`..`, absolute, `C:`).
/// Paths come from the network, in both directions.
fn attachment_path(rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    let only_names = rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    // `\` and `:` are separators or drive prefixes on Windows, even if this machine isn't
    (only_names && !rel.is_empty() && !rel.contains(['\\', ':']))
        .then(|| Path::new(ATTACHMENTS).join(rel_path))
}

/// Writes via a temp file + rename, so a half-copied attachment is never listed or served.
fn write_new_file(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.part", &new_id()[..8]));
    let mut file = fs::File::create(&tmp)?;
    if let Err(e) = write(&mut file).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, path)
}

/// Percent-encodes a `/`-separated path for a URL
fn encode_path(rel: &str) -> String {
    rel.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Debug, PartialEq)]
enum Change {
    Create(Note),
    Update(Note),
    Delete(String),
}

#[derive(Debug)]
struct Plan {
    /// The notes both sides should end up with
    merged: Vec<Note>,
    /// What to send the server to get it there
    push: Vec<Change>,
    conflicts: usize,
}

fn merge(base: &[Note], local: &[Note], remote: &[Note]) -> Plan {
    let by_id = |notes: &[Note]| -> HashMap<String, Note> {
        notes.iter().map(|n| (n.id.clone(), n.clone())).collect()
    };
    let (b, l, r) = (by_id(base), by_id(local), by_id(remote));
    let mut plan = Plan {
        merged: Vec::new(),
        push: Vec::new(),
        conflicts: 0,
    };
    // Conflict copies are new notes, so the server appends them: keep them last here too
    let mut copies = Vec::new();

    // Server order first, then notes only this side has: that's the server's order after pushing
    let mut seen = HashSet::new();
    for note in remote.iter().chain(local).chain(base) {
        let id = note.id.as_str();
        if !seen.insert(id) {
            continue;
        }
        let (bn, ln, rn) = (b.get(id), l.get(id), r.get(id));
        let content = |n: Option<&Note>| n.map(|n| n.content.clone());
        let (bc, lc, rc) = (content(bn), content(ln), content(rn));

        if lc == rc || lc == bc {
            // Already the same, or only the server changed: take the server's version
            plan.merged.extend(rn.cloned());
        } else if rc == bc {
            // Only this side changed: send it
            match (ln, rn) {
                (Some(l), Some(_)) => {
                    plan.push.push(Change::Update(l.clone()));
                    plan.merged.push(l.clone());
                }
                (Some(l), None) => {
                    plan.push.push(Change::Create(l.clone()));
                    plan.merged.push(l.clone());
                }
                (None, _) => plan.push.push(Change::Delete(id.to_string())),
            }
        } else {
            // Both sides changed it differently. Never drop an edit.
            match (ln, rn) {
                // deleted here, edited there: keep the edit
                (None, Some(r)) => plan.merged.push(r.clone()),
                // edited here, deleted there: bring it back
                (Some(l), None) => {
                    plan.push.push(Change::Create(l.clone()));
                    plan.merged.push(l.clone());
                }
                // edited on both: keep the server's, and this side's as a new note
                (Some(l), Some(r)) => {
                    let copy = Note {
                        id: new_id(),
                        ..l.clone()
                    };
                    plan.merged.push(r.clone());
                    copies.push(copy);
                    plan.conflicts += 1;
                }
                (None, None) => unreachable!("lc == rc was handled above"),
            }
        }
    }
    for copy in copies {
        plan.push.push(Change::Create(copy.clone()));
        plan.merged.push(copy);
    }
    plan
}

fn send(agent: &ureq::Agent, url: &str, change: &Change) -> Result<(), ureq::Error> {
    match change {
        Change::Create(note) => {
            // A hand-written header may not be a valid timestamp; let the server stamp it then
            let valid_ts =
                chrono::NaiveDateTime::parse_from_str(&note.timestamp, TIMESTAMP_FORMAT).is_ok();
            agent.post(url).send_json(serde_json::json!({
                "id": note.id,
                "content": note.content,
                "timestamp": valid_ts.then_some(&note.timestamp),
            }))?;
        }
        Change::Update(note) => {
            agent
                .put(format!("{url}/{}", note.id))
                .send_json(&note.content)?;
        }
        Change::Delete(id) => match agent.delete(format!("{url}/{id}")).call() {
            Ok(_) | Err(ureq::Error::StatusCode(404)) => {} // already gone
            Err(e) => return Err(e),
        },
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str, content: &str) -> Note {
        Note {
            id: id.into(),
            timestamp: "2026-01-01 00:00:00".into(),
            content: content.into(),
            html: String::new(),
        }
    }

    fn contents(notes: &[Note]) -> Vec<(&str, &str)> {
        notes
            .iter()
            .map(|n| (n.id.as_str(), n.content.as_str()))
            .collect()
    }

    #[test]
    fn one_sided_changes_flow_the_right_way() {
        let base = [n("a", "a"), n("b", "b"), n("c", "c"), n("d", "d")];
        // local: edited a, deleted b, added x. remote: edited c, deleted d, added y.
        let local = [n("a", "a2"), n("c", "c"), n("d", "d"), n("x", "x")];
        let remote = [n("a", "a"), n("b", "b"), n("c", "c2"), n("y", "y")];

        let plan = merge(&base, &local, &remote);
        assert_eq!(
            contents(&plan.merged),
            [("a", "a2"), ("c", "c2"), ("y", "y"), ("x", "x")]
        );
        assert_eq!(
            plan.push,
            [
                Change::Update(n("a", "a2")),
                Change::Delete("b".into()),
                Change::Create(n("x", "x")),
            ]
        );
        assert_eq!(plan.conflicts, 0);
    }

    #[test]
    fn first_sync_unions_both_sides() {
        let plan = merge(
            &[],
            &[n("same", "s"), n("l", "l")],
            &[n("same", "s"), n("r", "r")],
        );
        assert_eq!(
            contents(&plan.merged),
            [("same", "s"), ("r", "r"), ("l", "l")]
        );
        assert_eq!(plan.push, [Change::Create(n("l", "l"))]);
    }

    #[test]
    fn conflicting_edits_are_never_dropped() {
        let base = [n("both", "v1"), n("del-here", "v1"), n("del-there", "v1")];
        let local = [n("both", "mine"), n("del-there", "edited here")];
        let remote = [n("both", "theirs"), n("del-here", "edited there")];

        let plan = merge(&base, &local, &remote);
        let merged = contents(&plan.merged);
        assert_eq!(merged[0], ("both", "theirs"));
        assert_eq!(merged[1], ("del-here", "edited there"));
        assert_eq!(merged[2], ("del-there", "edited here"));
        // the local side of the double edit survives under a new id, last, as the server appends it
        assert_eq!(merged[3].1, "mine");
        assert_ne!(merged[3].0, "both");
        assert_eq!(plan.conflicts, 1);
        assert_eq!(plan.push.len(), 2); // recreate del-there, create the conflict copy
    }

    #[test]
    fn attachment_paths_stay_inside_attachments() {
        assert_eq!(
            attachment_path("ab12/photo.png"),
            Some(PathBuf::from("attachments/ab12/photo.png"))
        );
        for bad in [
            "",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a\\..\\x",
            "C:x",
            "a//b/./c/..",
        ] {
            assert_eq!(attachment_path(bad), None, "{bad:?}");
        }
        assert_eq!(
            encode_path("ab12/my photo#1.png"),
            "ab12/my%20photo%231.png"
        );
    }

    #[test]
    fn nothing_changed_means_nothing_sent() {
        let notes = [n("a", "a"), n("b", "b")];
        let plan = merge(&notes, &notes, &notes);
        assert!(plan.push.is_empty());
        assert_eq!(contents(&plan.merged), contents(&notes));
    }
}
