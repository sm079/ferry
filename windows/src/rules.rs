//! The sync rules: what moves where, given both sides' files and the record of the last sync.
//!
//! Per file (matched by relative path), against the version both sides had at the last sync:
//!   same on both sides                         -> nothing to do
//!   changed on one side only                   -> that version replaces the other
//!   changed on both (or differs, never synced) -> both kept; the iPhone's copy becomes "name (iPhone).ext"
//!   on one side only, never synced             -> copied to the other side
//!   on one side only, synced before, unchanged -> it was deleted on the other side: deleted here too
//!   on one side only, synced before, changed   -> copied again (edits beat deletes)
//!
//! A phone folder with no files at all is more likely unreadable or swapped than emptied on
//! purpose, so its deletions aren't passed on. The PC's are: the record of the last sync lives
//! inside the PC folder, so an empty stand-in for it has no record and can't delete anything.
//!
//! Moves are found too: a synced file that vanished from one place while a file of the same size
//! and time appeared elsewhere on the same side was moved, and the move is repeated on the other.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Relative path -> (size, modification time in ns).
pub type Files = BTreeMap<String, (i64, i64)>;

pub const MTIME_SLACK_NS: i64 = 2_000_000_000;

/// One step of a plan, in the shape the iPhone app expects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub op: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<i64>,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prune: Option<bool>,
}

impl Action {
    pub fn new(op: &str, path: &str, label: &str) -> Self {
        Action { op: op.into(), path: path.into(), to: None, size: None, mtime: None, label: label.into(), prune: None }
    }

    pub fn moving(op: &str, path: &str, to: &str, label: &str) -> Self {
        Action { to: Some(to.into()), ..Action::new(op, path, label) }
    }

    fn download(path: &str, file: (i64, i64), label: &str) -> Self {
        Action { size: Some(file.0), mtime: Some(file.1), ..Action::new("download", path, label) }
    }
}

// ---------------------------------------------------------------------------- paths

/// Names the sync leaves alone: hidden ones (like .ferry) and unfinished copies.
pub fn skip_name(name: &str) -> bool {
    name.starts_with('.') || name.ends_with(".part")
}

fn bad_part(part: &str) -> bool {
    const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    part.is_empty()
        || part == "."
        || part == ".."
        || skip_name(part)
        || part != part.trim_end_matches(['.', ' '])
        || part.chars().any(|c| "<>:\"\\|?*".contains(c) || (c as u32) < 32)
        || reserved
}

/// Checks a relative path from the phone: nothing that leaves the folder, nothing hidden, and
/// nothing Windows can't store.
pub fn clean_rel(rel: &str) -> Result<&str, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.len() > 1000 || rel.split('/').any(bad_part) {
        return Err(format!("bad path: {rel:?}"));
    }
    Ok(rel)
}

/// (parent with trailing slash, stem, suffix) the way Python's PurePosixPath splits a name.
fn split_name(rel: &str) -> (&str, &str, &str) {
    let (parent, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => (parent, &name[..i], &name[i..]),
        _ => (parent, name, ""),
    }
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

pub fn same(a: Option<&(i64, i64)>, b: Option<&(i64, i64)>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.0 == b.0 && (a.1 - b.1).abs() <= MTIME_SLACK_NS,
        _ => false,
    }
}

/// "dir/notes.txt" -> "dir/notes (iPhone).txt", or "(iPhone 2)" and so on if taken.
pub fn conflict_name(rel: &str, taken: &BTreeSet<String>) -> String {
    let (parent, stem, suffix) = split_name(rel);
    (1..)
        .map(|n| {
            let label = if n == 1 { "iPhone".to_string() } else { format!("iPhone {n}") };
            format!("{parent}{stem} ({label}){suffix}")
        })
        .find(|c| !taken.contains(c))
        .unwrap()
}

/// "dir/a.txt" -> "dir/a 2.txt" and so on until the name isn't taken.
pub fn free_name(rel: &str, taken: &BTreeSet<String>) -> String {
    if !taken.contains(rel) {
        return rel.to_string();
    }
    let (parent, stem, suffix) = split_name(rel);
    (2..).map(|n| format!("{parent}{stem} {n}{suffix}")).find(|c| !taken.contains(c)).unwrap()
}

// ---------------------------------------------------------------------------- the plan

/// Decides what moves where. Returns the actions and the new record of the last sync.
///
/// Actions: upload (phone -> PC), download (PC -> phone), rename (the phone renames its copy
/// first; always followed by an upload of `to`), delete (the phone deletes its copy) and
/// delete_on_pc (the PC deletes its copy). Labels: to_pc, to_phone, updated, conflict, deleted.
pub fn make_plan(pc: &Files, phone: &Files, state: &Files) -> (Vec<Action>, Files) {
    let mut actions = Vec::new();
    let mut new_state = state.clone();
    let mut taken: BTreeSet<String> = pc.keys().chain(phone.keys()).cloned().collect();
    let pc_can_delete = true;
    let phone_can_delete = !phone.is_empty() || state.is_empty();
    let all: BTreeSet<&String> = pc.keys().chain(phone.keys()).chain(state.keys()).collect();
    for rel in all {
        let (l, r, s) = (pc.get(rel), phone.get(rel), state.get(rel));
        match (l, r) {
            (Some(l), Some(r)) => {
                if same(Some(l), Some(r)) {
                    new_state.insert(rel.clone(), *l);
                } else if same(Some(l), s) {
                    actions.push(Action::new("upload", rel, "updated"));
                } else if same(Some(r), s) {
                    actions.push(Action::download(rel, *l, "updated"));
                } else {
                    let to = conflict_name(rel, &taken);
                    taken.insert(to.clone());
                    actions.push(Action::moving("rename", rel, &to, "conflict"));
                    actions.push(Action::new("upload", &to, "conflict"));
                    actions.push(Action::download(rel, *l, "conflict"));
                    new_state.remove(rel);
                }
            }
            (Some(l), None) => {
                if !same(Some(l), s) {
                    actions.push(Action::download(rel, *l, "to_phone"));
                } else if phone_can_delete {
                    actions.push(Action::new("delete_on_pc", rel, "deleted"));
                    new_state.remove(rel);
                }
            }
            (None, Some(r)) => {
                if !same(Some(r), s) {
                    actions.push(Action::new("upload", rel, "to_pc"));
                } else if pc_can_delete {
                    actions.push(Action::new("delete", rel, "deleted"));
                    new_state.remove(rel);
                }
            }
            (None, None) => {
                new_state.remove(rel);
            }
        }
    }
    (actions, new_state)
}

/// Pairs vanished paths with new ones of the same size and time. A vanished file only matches
/// when exactly one new file fits (or, among several, exactly one with the same name), and each
/// new file is used once.
fn match_moves(gone: &[String], new: &[String], before: &Files, after: &Files) -> Vec<(String, String)> {
    let mut used = BTreeSet::new();
    let mut moves = Vec::new();
    let mut gone = gone.to_vec();
    gone.sort();
    let mut new = new.to_vec();
    new.sort();
    for old in gone {
        let mut fits: Vec<&String> =
            new.iter().filter(|n| !used.contains(*n) && same(before.get(&old), after.get(*n))).collect();
        if fits.len() > 1 {
            fits.retain(|n| file_name(n) == file_name(&old));
        }
        if fits.len() == 1 {
            used.insert(fits[0].clone());
            moves.push((old, fits[0].clone()));
        }
    }
    moves
}

/// Files moved or renamed on one side since the last sync: (moved on the PC, moved on the phone),
/// each a list of (old, new) for the other side to repeat.
pub fn detect_moves(pc: &Files, phone: &Files, state: &Files) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let pc_gone: Vec<String> =
        state.iter().filter(|(p, s)| !pc.contains_key(*p) && same(phone.get(*p), Some(s))).map(|(p, _)| p.clone()).collect();
    let pc_new: Vec<String> =
        pc.keys().filter(|p| !state.contains_key(*p) && !phone.contains_key(*p)).cloned().collect();
    let phone_gone: Vec<String> =
        state.iter().filter(|(p, s)| !phone.contains_key(*p) && same(pc.get(*p), Some(s))).map(|(p, _)| p.clone()).collect();
    let phone_new: Vec<String> =
        phone.keys().filter(|p| !state.contains_key(*p) && !pc.contains_key(*p)).cloned().collect();
    (match_moves(&pc_gone, &pc_new, state, pc), match_moves(&phone_gone, &phone_new, state, phone))
}

// ---------------------------------------------------------------------------- tidy root

const PHOTOS: &[&str] = &[
    "jpg", "jpeg", "png", "heic", "heif", "gif", "webp", "tif", "tiff", "bmp", "dng", "raw", "cr2", "cr3", "nef", "arw",
    "svg", "mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp", "mts", "mp3", "m4a", "wav", "aac", "flac", "aiff", "ogg",
];
const DOCUMENTS: &[&str] = &[
    "pdf", "txt", "md", "rtf", "doc", "docx", "pages", "numbers", "key", "xls", "xlsx", "csv", "ppt", "pptx", "epub",
    "json", "xml", "html", "htm", "log", "odt", "ods", "odp",
];
const APPS: &[&str] = &["ipa", "apk", "exe", "msi", "dmg", "appx", "msix"];

/// The folder a loose file of this name belongs in.
pub fn tidy_folder(name: &str) -> &'static str {
    let (_, _, suffix) = split_name(name);
    let ext = suffix.trim_start_matches('.').to_lowercase();
    if PHOTOS.contains(&ext.as_str()) {
        "Photos & Videos"
    } else if DOCUMENTS.contains(&ext.as_str()) {
        "Documents"
    } else if APPS.contains(&ext.as_str()) {
        "Apps"
    } else {
        "Other"
    }
}

/// Moves that put every file sitting directly in the root into its type folder.
pub fn tidy_moves(pc: &Files, phone: &Files) -> Vec<(String, String)> {
    let mut taken: BTreeSet<String> = pc.keys().chain(phone.keys()).cloned().collect();
    let all: BTreeSet<&String> = pc.keys().chain(phone.keys()).collect();
    let mut moves = Vec::new();
    for rel in all {
        if rel.contains('/') {
            continue;
        }
        let target = free_name(&format!("{}/{}", tidy_folder(rel), rel), &taken);
        taken.insert(target.clone());
        moves.push((rel.clone(), target));
    }
    moves
}

// ---------------------------------------------------------------------------- summaries

pub type Summary = BTreeMap<String, i64>;

/// Counts for a sync's history entry and notification, from its actions.
pub fn summarize(actions: &[Action], failed: i64) -> Summary {
    let mut counts: Summary =
        ["to_phone", "to_pc", "updated", "conflicts", "moved", "deleted"].iter().map(|k| (k.to_string(), 0)).collect();
    for a in actions {
        if a.label == "conflict" {
            if a.op == "rename" {
                *counts.get_mut("conflicts").unwrap() += 1;
            }
        } else if let Some(n) = counts.get_mut(&a.label) {
            *n += 1;
        }
    }
    counts.insert("failed".into(), failed);
    counts
}

/// "2 to iPhone, 1 deleted" from a sync's counts; empty when nothing happened.
pub fn describe(summary: &Summary) -> String {
    let mut parts = Vec::new();
    for (key, label) in [
        ("to_phone", "to iPhone"),
        ("to_pc", "to PC"),
        ("updated", "updated"),
        ("conflicts", "kept both"),
        ("moved", "moved"),
        ("deleted", "deleted"),
        ("failed", "failed"),
    ] {
        if let Some(n) = summary.get(key).filter(|n| **n != 0) {
            parts.push(format!("{n} {label}"));
        }
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    fn files(items: &[(&str, (i64, i64))]) -> Files {
        items.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn ops(actions: &[Action]) -> Vec<(String, String)> {
        actions.iter().map(|a| (a.op.clone(), a.path.clone())).collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn identical_files_need_nothing_and_are_recorded() {
        let (actions, state) = make_plan(&files(&[("a", (1, 10 * S))]), &files(&[("a", (1, 11 * S))]), &Files::new());
        assert!(actions.is_empty());
        assert_eq!(state, files(&[("a", (1, 10 * S))]));
    }

    #[test]
    fn new_files_copy_both_ways() {
        let (actions, _) = make_plan(&files(&[("pc.txt", (1, S))]), &files(&[("phone.txt", (2, S))]), &Files::new());
        assert_eq!(actions, vec![Action::download("pc.txt", (1, S), "to_phone"), Action::new("upload", "phone.txt", "to_pc")]);
        let json = serde_json::to_value(&actions[0]).unwrap();
        assert_eq!(json, serde_json::json!({"op": "download", "path": "pc.txt", "size": 1, "mtime": S, "label": "to_phone"}));
    }

    #[test]
    fn change_on_one_side_replaces_the_other() {
        let old = (1, 10 * S);
        let (a, _) = make_plan(&files(&[("a", old)]), &files(&[("a", (5, 50 * S))]), &files(&[("a", old)]));
        assert_eq!(a, vec![Action::new("upload", "a", "updated")]);
        let (a, _) = make_plan(&files(&[("a", (5, 50 * S))]), &files(&[("a", old)]), &files(&[("a", old)]));
        assert_eq!(a, vec![Action::download("a", (5, 50 * S), "updated")]);
    }

    #[test]
    fn change_on_both_sides_keeps_both() {
        let (a, state) = make_plan(
            &files(&[("d/notes.txt", (2, 20 * S))]),
            &files(&[("d/notes.txt", (3, 30 * S))]),
            &files(&[("d/notes.txt", (1, 10 * S))]),
        );
        assert_eq!(
            a,
            vec![
                Action::moving("rename", "d/notes.txt", "d/notes (iPhone).txt", "conflict"),
                Action::new("upload", "d/notes (iPhone).txt", "conflict"),
                Action::download("d/notes.txt", (2, 20 * S), "conflict"),
            ]
        );
        assert!(!state.contains_key("d/notes.txt"));
    }

    #[test]
    fn differing_files_never_synced_are_a_conflict() {
        let (a, _) = make_plan(&files(&[("a.txt", (1, S))]), &files(&[("a.txt", (2, 9 * S))]), &Files::new());
        assert_eq!(a[0].to.as_deref(), Some("a (iPhone).txt"));
    }

    #[test]
    fn conflict_name_avoids_existing_names() {
        let taken: BTreeSet<String> = ["a (iPhone).txt", "a (iPhone 2).txt"].iter().map(|s| s.to_string()).collect();
        assert_eq!(conflict_name("a.txt", &taken), "a (iPhone 3).txt");
        assert_eq!(conflict_name("README", &BTreeSet::new()), "README (iPhone)");
        assert_eq!(conflict_name("x/b.tar.gz", &BTreeSet::new()), "x/b.tar (iPhone).gz");
    }

    #[test]
    fn deleted_on_one_side_is_deleted_on_the_other() {
        let s = files(&[("a", (1, S)), ("b", (2, S))]);
        let (a, state) = make_plan(&s, &files(&[("b", (2, S))]), &s);
        assert_eq!(a, vec![Action::new("delete_on_pc", "a", "deleted")]);
        assert_eq!(state, files(&[("b", (2, S))]));
        let (a, _) = make_plan(&files(&[("b", (2, S))]), &s, &s);
        assert_eq!(a, vec![Action::new("delete", "a", "deleted")]);
    }

    #[test]
    fn an_empty_phone_deletes_nothing() {
        let s = files(&[("a", (1, S)), ("b", (2, S))]);
        assert!(make_plan(&s, &Files::new(), &s).0.is_empty());
    }

    #[test]
    fn emptying_the_pc_folder_is_passed_on() {
        let s = files(&[("a", (1, S)), ("b", (2, S))]);
        assert_eq!(ops(&make_plan(&Files::new(), &s, &s).0), vec![pair("delete", "a"), pair("delete", "b")]);
    }

    #[test]
    fn deleted_on_one_side_but_changed_on_other_is_copied_again() {
        let s = files(&[("a", (1, S))]);
        assert_eq!(make_plan(&files(&[("a", (2, 5 * S))]), &Files::new(), &s).0[0].op, "download");
        assert_eq!(make_plan(&Files::new(), &files(&[("a", (2, 5 * S))]), &s).0[0].op, "upload");
    }

    #[test]
    fn gone_from_both_sides_is_forgotten() {
        assert!(make_plan(&Files::new(), &Files::new(), &files(&[("a", (1, S))])).1.is_empty());
    }

    #[test]
    fn moves_are_found_on_either_side() {
        let f = (3, 5 * S);
        let (on_pc, on_phone) = detect_moves(&files(&[("new/a.txt", f)]), &files(&[("a.txt", f)]), &files(&[("a.txt", f)]));
        assert_eq!((on_pc, on_phone), (vec![pair("a.txt", "new/a.txt")], vec![]));
        let (on_pc, on_phone) = detect_moves(&files(&[("a.txt", f)]), &files(&[("b.txt", f)]), &files(&[("a.txt", f)]));
        assert_eq!((on_pc, on_phone), (vec![], vec![pair("a.txt", "b.txt")]));
    }

    #[test]
    fn different_or_changed_files_are_not_moves() {
        let f = (3, 5 * S);
        let (on_pc, on_phone) = detect_moves(&files(&[("b.txt", (4, 5 * S))]), &files(&[("a.txt", f)]), &files(&[("a.txt", f)]));
        assert!(on_pc.is_empty() && on_phone.is_empty());
        let (on_pc, _) = detect_moves(&files(&[("new/a.txt", f)]), &files(&[("a.txt", (9, 9 * S))]), &files(&[("a.txt", f)]));
        assert!(on_pc.is_empty());
    }

    #[test]
    fn ambiguous_moves_prefer_same_name_or_give_up() {
        let f = (3, 5 * S);
        let state = files(&[("a.txt", f)]);
        let (on_pc, _) = detect_moves(&files(&[("x/a.txt", f), ("x/b.txt", f)]), &state, &state);
        assert_eq!(on_pc, vec![pair("a.txt", "x/a.txt")]);
        let (on_pc, _) = detect_moves(&files(&[("x/c.txt", f), ("x/d.txt", f)]), &state, &state);
        assert!(on_pc.is_empty());
    }

    #[test]
    fn loose_files_go_to_their_type_folder() {
        let moves = tidy_moves(
            &files(&[("IMG_1.HEIC", (1, S)), ("Docs/x.pdf", (1, S))]),
            &files(&[("a.ipa", (1, S)), ("m.ckpt", (1, S))]),
        );
        assert_eq!(
            moves,
            vec![pair("IMG_1.HEIC", "Photos & Videos/IMG_1.HEIC"), pair("a.ipa", "Apps/a.ipa"), pair("m.ckpt", "Other/m.ckpt")]
        );
        let moves = tidy_moves(&files(&[("notes.txt", (1, S)), ("Documents/notes.txt", (2, S))]), &Files::new());
        assert_eq!(moves, vec![pair("notes.txt", "Documents/notes 2.txt")]);
    }

    #[test]
    fn paths_are_checked() {
        for rel in ["a.txt", "dir/sub/a b (1).jpg", "ünïcode.pdf"] {
            assert_eq!(clean_rel(rel), Ok(rel));
        }
        for rel in [
            "", "/abs", "../x", "a/../b", "a//b", "a\\b", ".hidden", "d/.git/x", "a.part", "a:b", "what?", "CON",
            "con.txt", "COM1.log", "trailing.", "space ",
        ] {
            assert!(clean_rel(rel).is_err(), "{rel:?} should be refused");
        }
        assert!(clean_rel("COMMON.txt").is_ok());
    }

    #[test]
    fn summaries_read_like_the_notifications() {
        let actions = vec![
            Action::moving("rename", "a", "a (iPhone)", "conflict"),
            Action::new("upload", "a (iPhone)", "conflict"),
            Action::download("b", (1, 1), "to_phone"),
            Action::new("delete", "c", "deleted"),
        ];
        let s = summarize(&actions, 1);
        assert_eq!(describe(&s), "1 to iPhone, 1 kept both, 1 deleted, 1 failed");
        assert_eq!(describe(&summarize(&[], 0)), "");
    }
}
