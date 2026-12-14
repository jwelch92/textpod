//! `textpod list|show|add|edit|delete`: use a textpod server from the command line.
//!
//! Everything goes through the server's HTTP API, so it works the same against a server on
//! the tailnet or a local synced copy, and never disagrees with what a running server holds.

use crate::{new_id, Note};
use clap::Subcommand;
use serde_json::json;
use std::{
    env, fs,
    io::{self, IsTerminal, Read},
    process,
    time::Duration,
};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Characters of a note's id shown by `list`; any unique prefix works as an id
const SHORT_ID: usize = 8;

#[derive(Subcommand)]
pub enum Command {
    /// List notes, newest first: short id, time, first line
    List {
        /// Only notes containing this text (case-insensitive)
        query: Option<String>,
    },
    /// Print a note's text
    Show {
        /// The note's id, or any unique start of it
        id: String,
    },
    /// Add a note: the arguments are its text; with none, read piped input or open $EDITOR
    Add { text: Vec<String> },
    /// Edit a note in $EDITOR, or replace its text with piped input
    Edit {
        /// The note's id, or any unique start of it
        id: String,
    },
    /// Delete a note
    Delete {
        /// The note's id, or any unique start of it
        id: String,
    },
}

pub fn run(command: Command, server: &str) -> Result<(), Error> {
    let server = server.trim_end_matches('/');
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // Fail fast when the server is unreachable; allow longer for big responses
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let fetch_notes = || -> Result<Vec<Note>, Error> {
        let mut response = agent
            .get(format!("{server}/notes"))
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(code) => {
                    format!("{server} answered {code}: is it a textpod server?")
                }
                e => format!("could not reach the textpod server at {server}: {e}"),
            })?;
        Ok(response.body_mut().read_json()?)
    };

    match command {
        Command::List { query } => {
            let query = query.map(|q| q.to_lowercase());
            for note in fetch_notes()?.iter().rev() {
                if query
                    .as_ref()
                    .is_none_or(|q| note.content.to_lowercase().contains(q))
                {
                    println!(
                        "{}  {}  {}",
                        short_id(&note.id),
                        note.timestamp,
                        first_line(&note.content, 72)
                    );
                }
            }
        }
        Command::Show { id } => {
            let notes = fetch_notes()?;
            println!("{}", find(&notes, &id)?.content);
        }
        Command::Add { text } => {
            let content = if !text.is_empty() {
                text.join(" ")
            } else if io::stdin().is_terminal() {
                edit_in_editor("")?
            } else {
                read_stdin()?
            };
            if content.trim().is_empty() {
                return Err("nothing to add: the note is empty".into());
            }
            let id = new_id();
            agent
                .post(format!("{server}/notes"))
                .send_json(json!({ "id": id, "content": content }))?;
            println!("Added {}", short_id(&id));
        }
        Command::Edit { id } => {
            let notes = fetch_notes()?;
            let note = find(&notes, &id)?;
            let content = if io::stdin().is_terminal() {
                edit_in_editor(&note.content)?
            } else {
                read_stdin()?
            };
            if content.trim() == note.content.trim() {
                println!("No changes");
                return Ok(());
            }
            if content.trim().is_empty() {
                return Err("the note would be empty; use `textpod delete` to remove it".into());
            }
            agent
                .put(format!("{server}/notes/{}", note.id))
                .send_json(&content)?;
            println!("Updated {}", short_id(&note.id));
        }
        Command::Delete { id } => {
            let notes = fetch_notes()?;
            let note = find(&notes, &id)?;
            agent.delete(format!("{server}/notes/{}", note.id)).call()?;
            println!("Deleted {}", short_id(&note.id));
        }
    }
    Ok(())
}

fn short_id(id: &str) -> &str {
    &id[..id.len().min(SHORT_ID)]
}

/// The note whose id starts with `prefix`, if exactly one does
fn find<'a>(notes: &'a [Note], prefix: &str) -> Result<&'a Note, Error> {
    if prefix.is_empty() {
        return Err("give a note id (see `textpod list`)".into());
    }
    let matches: Vec<&Note> = notes.iter().filter(|n| n.id.starts_with(prefix)).collect();
    match matches.as_slice() {
        [note] => Ok(note),
        [] => Err(format!("no note has an id starting with {prefix:?}").into()),
        _ => Err(format!(
            "{prefix:?} matches {} notes; give more of the id: {}",
            matches.len(),
            matches
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
    }
}

/// First non-blank line, cut to `max` characters
fn first_line(content: &str, max: usize) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max - 1).collect::<String>())
    } else {
        line.to_string()
    }
}

fn read_stdin() -> Result<String, Error> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

/// Opens `text` in $VISUAL / $EDITOR and returns what was saved
fn edit_in_editor(text: &str) -> Result<String, Error> {
    let path = env::temp_dir().join(format!("textpod-{}.md", new_id()));
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600); // notes are private
        options.open(&path)?.write_all(text.as_bytes())?;
    }
    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .unwrap_or_else(|_| if cfg!(windows) { "notepad" } else { "vi" }.into());
    // $EDITOR may carry arguments, e.g. "code --wait"
    let mut words = editor.split_whitespace();
    let program = words.next().ok_or("$EDITOR is empty")?;
    let result = match process::Command::new(program)
        .args(words)
        .arg(&path)
        .status()
    {
        Ok(status) if status.success() => fs::read_to_string(&path).map_err(Error::from),
        Ok(_) => Err("the editor exited with an error; nothing was saved".into()),
        Err(e) => Err(format!("could not start editor {program:?}: {e}").into()),
    };
    let _ = fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str) -> Note {
        Note {
            id: id.into(),
            timestamp: String::new(),
            content: String::new(),
            html: String::new(),
        }
    }

    #[test]
    fn ids_resolve_by_unique_prefix() {
        let notes = [n("3f2a9c1e00"), n("3f2b000000"), n("abc")];
        assert_eq!(find(&notes, "3f2a").unwrap().id, "3f2a9c1e00");
        assert_eq!(find(&notes, "abc").unwrap().id, "abc");
        assert!(find(&notes, "3f2")
            .unwrap_err()
            .to_string()
            .contains("matches 2"));
        assert!(find(&notes, "zz").is_err());
        assert!(find(&notes, "").is_err());
    }

    #[test]
    fn first_line_skips_blanks_and_truncates() {
        assert_eq!(first_line("\n\n  hello  \nworld", 72), "hello");
        assert_eq!(first_line("ééééé", 3), "éé…");
        assert_eq!(first_line("", 72), "");
    }
}
