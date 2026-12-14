//! `textpod --sync <url>`: keeps this instance's notes.md in step with another textpod server.
//!
//! Each round compares three versions of every note, by id: the state after the last sync
//! (kept in a hidden file next to notes.md), the local notes.md, and the server. A side that
//! changed since the last sync wins; when both changed, neither edit is dropped. notes.md is
//! read from disk, so edits made to it by hand sync the same way as edits made in the page.
//! The server needs nothing beyond its normal API.

use crate::{new_id, parse_notes, write_notes, AppState, Note, TIMESTAMP_FORMAT};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tracing::{info, warn};

const INTERVAL: Duration = Duration::from_secs(15);

type Error = Box<dyn std::error::Error + Send + Sync>;

pub async fn run(state: AppState, remote: String) {
    let base_file = base_path(&state.notes_file);
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    info!("Syncing with {remote} every {}s", INTERVAL.as_secs());
    loop {
        let (state, remote, base_file, agent) = (
            state.clone(),
            remote.clone(),
            base_file.clone(),
            agent.clone(),
        );
        // ureq is blocking, and the notes lock is a std Mutex: run the whole round off the async threads
        let round =
            tokio::task::spawn_blocking(move || sync_once(&state, &agent, &remote, &base_file));
        match round.await {
            Ok(Ok(Some(summary))) => info!("Synced: {summary}"),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => warn!("Sync failed, retrying in {}s: {e}", INTERVAL.as_secs()),
            Err(e) => warn!("Sync round panicked: {e}"),
        }
        tokio::time::sleep(INTERVAL).await;
    }
}

/// `notes.md` -> `.notes.md.synced`, next to it
fn base_path(notes_file: &Path) -> PathBuf {
    let name = notes_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "notes.md".into());
    notes_file.with_file_name(format!(".{name}.synced"))
}

/// One round. Returns a summary when anything changed.
fn sync_once(
    state: &AppState,
    agent: &ureq::Agent,
    remote: &str,
    base_file: &Path,
) -> Result<Option<String>, Error> {
    let local_text = {
        let mut notes = state.notes.lock().unwrap();
        let text = fs::read_to_string(&state.notes_file).unwrap_or_default();
        let (local, assigned_ids) = parse_notes(&text);
        if assigned_ids {
            // Save ids given to hand-written notes before sending them, so a retry reuses them
            write_notes(&state.notes_file, &local)?;
            *notes = local;
            fs::read_to_string(&state.notes_file)?
        } else {
            text
        }
    };
    let (local, _) = parse_notes(&local_text);
    let base = fs::read_to_string(base_file)
        .map(|text| parse_notes(&text).0)
        .unwrap_or_default();
    let remote_notes: Vec<Note> = agent
        .get(format!("{remote}/notes"))
        .call()?
        .body_mut()
        .read_json()?;

    let plan = merge(&base, &local, &remote_notes);
    // Sending is idempotent (ids), so a round that fails halfway is simply redone next time
    for change in &plan.push {
        send(agent, remote, change)?;
    }

    let mut notes = state.notes.lock().unwrap();
    if fs::read_to_string(&state.notes_file).unwrap_or_default() != local_text {
        return Ok(None); // notes.md changed during this round; the next round picks that up
    }
    let pulled = plan.merged.len() != local.len()
        || plan
            .merged
            .iter()
            .zip(&local)
            .any(|(m, l)| m.id != l.id || m.content != l.content);
    write_notes(&state.notes_file, &plan.merged)?;
    write_notes(base_file, &plan.merged)?;
    *notes = plan.merged;

    Ok((pulled || !plan.push.is_empty()).then(|| {
        format!(
            "sent {} change(s){}{}",
            plan.push.len(),
            if pulled { ", updated local notes" } else { "" },
            if plan.conflicts > 0 {
                format!(
                    ", kept {} conflicting edit(s) as separate notes",
                    plan.conflicts
                )
            } else {
                String::new()
            }
        )
    }))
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

fn send(agent: &ureq::Agent, remote: &str, change: &Change) -> Result<(), ureq::Error> {
    match change {
        Change::Create(note) => {
            // A hand-written header may not be a valid timestamp; let the server stamp it then
            let valid_ts =
                chrono::NaiveDateTime::parse_from_str(&note.timestamp, TIMESTAMP_FORMAT).is_ok();
            agent
                .post(format!("{remote}/notes"))
                .send_json(serde_json::json!({
                    "id": note.id,
                    "content": note.content,
                    "timestamp": valid_ts.then_some(&note.timestamp),
                }))?;
        }
        Change::Update(note) => {
            agent
                .put(format!("{remote}/notes/{}", note.id))
                .send_json(&note.content)?;
        }
        Change::Delete(id) => match agent.delete(format!("{remote}/notes/{id}")).call() {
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
    fn nothing_changed_means_nothing_sent() {
        let notes = [n("a", "a"), n("b", "b")];
        let plan = merge(&notes, &notes, &notes);
        assert!(plan.push.is_empty());
        assert_eq!(contents(&plan.merged), contents(&notes));
    }
}
