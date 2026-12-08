use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

// A picture in a thread body is named by the digest of its bytes, so the body means
// the same picture on every machine that holds them. This module is the only place
// that knows that: the interface draws them, the tool layer stores them, a remote
// fetches them, and a tracker uploads them — all through these calls.
pub const PREFIX: &str = "altitude-image:";

// A picture is read whole into memory, so there is a ceiling: a thread is not a way to
// move a video.
pub const LARGEST: u64 = 8 * 1024 * 1024;

// A digest is the whole name, so nothing else may appear in one: this is also what
// keeps a request from naming a file outside the store.
pub fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub struct Picture {
    pub id: String,
    pub alt: String,
}

// The pictures a body names, and the body with them taken out. The alt text stays
// with the picture: it is the only name a digest has.
pub fn take(body: &str) -> (String, Vec<Picture>) {
    let mut pictures = Vec::new();
    let text = substitute(body, |picture| {
        pictures.push(picture);
        String::new()
    });
    (text, pictures)
}

// The body with each picture it names replaced, where it stands, by what `by` makes of
// it. Where a picture sits is part of what the message says: "before" and "after" are
// next to the words that introduce them, not in a pile at the end.
pub fn substitute(body: &str, mut by: impl FnMut(Picture) -> String) -> String {
    let mut text = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(start) = rest.find("![") {
        let after = &rest[start..];
        let Some(close) = after.find("](") else {
            break;
        };
        let Some(end) = after[close..].find(')').map(|at| close + at) else {
            break;
        };
        let target = &after[close + 2..end];
        text.push_str(&rest[..start]);
        match target.strip_prefix(PREFIX) {
            Some(id) => text.push_str(&by(Picture {
                id: id.to_owned(),
                alt: after[2..close].trim().to_owned(),
            })),
            None => text.push_str(&after[..=end]),
        }
        rest = &after[end + 1..];
    }
    text.push_str(rest);
    text
}

// Content addressed: storing the same bytes twice is one file, and the digest is the
// whole reference, so nothing else has to be recorded about it.
pub fn store(directory: &Path, bytes: &[u8]) -> io::Result<String> {
    let id = blake3::hash(bytes).to_hex().to_string();
    if directory.join(&id).is_file() {
        return Ok(id);
    }
    fs::create_dir_all(directory)?;
    let staging = directory.join(format!(".{id}.staged"));
    fs::write(&staging, bytes)?;
    fs::rename(&staging, id_path(directory, &id))?;
    Ok(id)
}

// The same, for a picture that is already a file on this machine: it is hashed where
// it lies and moved into place, so a screenshot out of a sandbox is written once.
pub fn adopt(directory: &Path, staged: &Path) -> io::Result<String> {
    let id = blake3::hash(&fs::read(staged)?).to_hex().to_string();
    if directory.join(&id).is_file() {
        // These bytes are held already, and nothing will ever name the copy read out of
        // the sandbox: left where it is, it would sit in the store for good.
        let _ = fs::remove_file(staged);
        return Ok(id);
    }
    fs::create_dir_all(directory)?;
    fs::rename(staged, id_path(directory, &id))?;
    Ok(id)
}

fn id_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(id)
}

// What a picture is, from the bytes themselves. The answer doubles as the test for
// whether something is a picture at all, so the set of formats is written once.
pub fn mime(bytes: &[u8]) -> Option<&'static str> {
    const TYPES: [(&[u8], &str); 3] = [
        (b"\x89PNG", "image/png"),
        (&[0xFF, 0xD8], "image/jpeg"),
        (b"GIF8", "image/gif"),
    ];
    if let Some((_, kind)) = TYPES.iter().find(|(magic, _)| bytes.starts_with(magic)) {
        return Some(kind);
    }
    if bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    bytes.starts_with(b"BM").then_some("image/bmp")
}

pub fn path(directory: &Path, id: &str) -> PathBuf {
    id_path(directory, id)
}

pub fn read(directory: &Path, id: &str) -> io::Result<Vec<u8>> {
    fs::read(path(directory, id))
}

// Every picture nothing names any more. A store that only grows is a leak with a
// friendly name, and content addressing makes the question cheap to ask: what is here
// minus what is named.
pub fn sweep(directory: &Path, keep: &HashSet<String>) -> io::Result<usize> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Ok(0);
    };
    let mut swept = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        // A staging file is a picture on its way in, not one on its way out.
        if !is_id(name) || keep.contains(name) {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            swept += 1;
        }
    }
    Ok(swept)
}

// What a picture weighs, which is all a reader needs to know about one it cannot see.
pub fn bytes(directory: &Path, id: &str) -> Option<u64> {
    fs::metadata(path(directory, id))
        .ok()
        .map(|entry| entry.len())
}
