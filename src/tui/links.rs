use std::{env, io, ops::Range, sync::LazyLock};

use ratatui::{
    backend::{Backend, CrosstermBackend},
    buffer::{Buffer, Cell, CellDiffOption},
};
use unicode_width::UnicodeWidthStr;

const LONGEST: usize = 2_048;

// Terminal.app is taken not to open an OSC 8 link: what it makes clickable is an
// address it can read on screen, so there a link keeps its address written out.
static IGNORES_HYPERLINKS: LazyLock<bool> =
    LazyLock::new(|| env::var("TERM_PROGRAM").is_ok_and(|program| program == "Apple_Terminal"));

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    url: String,
}

impl Link {
    pub fn parse(url: &str) -> Option<Self> {
        if url.len() > LONGEST || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return None;
        }
        let (scheme, rest) = url.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let host = rest.split(['/', '?', '#']).next()?;
        (!host.is_empty()).then(|| Self {
            url: url.to_owned(),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

// A link's address is written after its words only where clicking them will not
// open it, and never when the words already are the address.
pub fn wants_written_target(url: &str, words: &str, is_clickable: bool) -> bool {
    target_needs_writing(url, words, is_clickable && !*IGNORES_HYPERLINKS)
}

fn target_needs_writing(url: &str, words: &str, opens_on_click: bool) -> bool {
    !url.is_empty() && !opens_on_click && words.trim() != url
}

// A link's cells as a frame drew them: written again once that frame is on screen,
// this time inside an OSC 8 hyperlink.
pub struct ShownLink {
    pub x: u16,
    pub y: u16,
    pub cells: Vec<Cell>,
    pub link: Link,
}

// The cells stay plain text, so nothing that draws over them — a modal, the dimming,
// an effect, a leaving modal's copy — has to know about escape sequences. These bytes
// write the same symbols in the same style over them once the frame is on screen,
// only where the finished frame still holds exactly what the link drew, so the next
// diff finds the screen as ratatui left it.
pub fn hyperlinks(frame: &Buffer, shown: &[ShownLink]) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for link in shown {
        let still_drawn = |offset: usize| {
            u16::try_from(offset)
                .ok()
                .and_then(|offset| frame.cell((link.x.checked_add(offset)?, link.y)))
                .is_some_and(|cell| *cell == link.cells[offset])
        };
        let mut start = 0;
        while start < link.cells.len() {
            if !still_drawn(start) {
                start += 1;
                continue;
            }
            let mut end = start + 1;
            while end < link.cells.len() && still_drawn(end) {
                end += 1;
            }
            write_hyperlink(&mut bytes, link, start..end)?;
            start = end;
        }
    }
    if bytes.is_empty() {
        return Ok(bytes);
    }
    // The cursor is put back where the frame left it: the composer shows it.
    let mut saved = b"\x1b7".to_vec();
    saved.append(&mut bytes);
    saved.extend_from_slice(b"\x1b8");
    Ok(saved)
}

fn write_hyperlink(bytes: &mut Vec<u8>, link: &ShownLink, run: Range<usize>) -> io::Result<()> {
    // The cells a wide glyph covers after its first are not written, the way ratatui
    // skips them, and neither is a cell something else draws over.
    let mut covered = 0;
    let mut cells = Vec::new();
    for offset in run {
        let cell = &link.cells[offset];
        if covered > 0 {
            covered -= 1;
            continue;
        }
        if cell.diff_option == CellDiffOption::Skip {
            continue;
        }
        covered = cell.symbol().width().saturating_sub(1);
        let x = link
            .x
            .saturating_add(u16::try_from(offset).unwrap_or(u16::MAX));
        cells.push((x, link.y, cell));
    }
    bytes.extend_from_slice(format!("\x1b]8;;{}\x1b\\", link.link.url()).as_bytes());
    CrosstermBackend::new(&mut *bytes).draw(cells.into_iter())?;
    bytes.extend_from_slice(b"\x1b]8;;\x1b\\");
    Ok(())
}
