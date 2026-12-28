pub const MOUNTAIN: &str = "⛰";
pub const MOUNTAIN_CHAR: char = '⛰';

pub const TITLE: &str = "⛰  altitude";

pub fn mark(text: impl AsRef<str>) -> String {
    let text = text.as_ref().trim_start();
    if text.starts_with(MOUNTAIN) {
        text.to_owned()
    } else {
        format!("{MOUNTAIN} {text}")
    }
}
