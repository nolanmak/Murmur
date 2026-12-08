//! A document's readable text for an audiobook (nolanmak/murmur-deprecated#123). Plain text is read
//! as is, Markdown loses its syntax, and rich formats go through macOS
//! `textutil`. Everything else, PDF included, is refused.
use super::{speech, synth::Run};
use std::path::Path;

const UNSUPPORTED: &str = "extract its text to a .txt or .md file first";

pub fn extract(path: &Path, run: &dyn Run) -> Result<String, String> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "txt" | "text" => read(path),
        "md" | "markdown" => read(path).map(|text| markdown(&text)),
        "html" | "htm" | "rtf" | "rtfd" | "doc" | "docx" | "odt" | "webarchive" => {
            textutil(path, run)
        }
        "pdf" => Err(format!("PDF is not supported yet: {UNSUPPORTED}")),
        _ => Err(format!("Unsupported document type: {UNSUPPORTED}")),
    }
}

fn read(path: &Path) -> Result<String, String> {
    // Not a folder, FIFO or device: those would fail or block forever.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Err("The document is not a readable file".into());
    }
    let bytes = std::fs::read(path).map_err(|_| "Cannot read the document")?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn textutil(path: &Path, run: &dyn Run) -> Result<String, String> {
    let output = speech::private_file(&[], "txt")?;
    run.run(
        Path::new("/usr/bin/textutil"),
        &[
            "-convert".into(),
            "txt".into(),
            "-output".into(),
            speech::path_arg(output.path()),
            speech::path_arg(path),
        ],
    )
    .map_err(|_| "Cannot convert the document to text")?;
    read(output.path())
}

/// Markdown to prose: headings end in a pause, code blocks, rules and
/// table separators are dropped, list/quote markers, emphasis and link
/// targets are removed. Runs of blank lines become one.
pub fn markdown(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    // The open code fence's character and length, if inside one.
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        match fence {
            Some(open) => {
                if closes(trimmed, open) {
                    fence = None;
                }
                continue;
            }
            None => {
                if let Some(open) = opens(trimmed) {
                    fence = Some(open);
                    continue;
                }
            }
        }
        if is_rule(trimmed) {
            continue;
        }
        let prose = if let Some(heading) = trimmed.strip_prefix('#') {
            let heading = inline(heading.trim_start_matches('#').trim());
            if heading.ends_with(['.', '!', '?', ':', ';']) || heading.is_empty() {
                heading
            } else {
                format!("{heading}.")
            }
        } else if trimmed.starts_with('|') {
            trimmed
                .split('|')
                .map(|cell| inline(cell.trim()))
                .filter(|cell| !cell.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            inline(strip_marker(trimmed))
        };
        if prose.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(prose);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.iter().map(|l| format!("{l}\n")).collect()
}

/// A CommonMark code fence opener: 3+ backticks or tildes; a backtick
/// fence's info string may not contain a backtick.
fn opens(line: &str) -> Option<(char, usize)> {
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = line.chars().take_while(|c| *c == mark).count();
    let info = &line[run..];
    (run >= 3 && !(mark == '`' && info.contains('`'))).then_some((mark, run))
}

/// Closes only on the same character, at least as long, and nothing else.
fn closes(line: &str, (mark, length): (char, usize)) -> bool {
    let run = line.chars().take_while(|c| *c == mark).count();
    run >= length && line[run..].trim().is_empty()
}

/// `---`, `***`, `___` and table separators such as `|---|:--:|`.
fn is_rule(line: &str) -> bool {
    let marks = line.chars().filter(|c| !c.is_whitespace()).count();
    (marks >= 3 && line.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')))
        || (line.contains('-') && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')))
}

/// Quote and list markers: `> `, `- `, `* `, `+ `, `1. `, `1) `.
fn strip_marker(mut line: &str) -> &str {
    while let Some(rest) = line.strip_prefix('>') {
        line = rest.trim_start();
    }
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return rest.trim_start();
        }
    }
    line
}

/// Links and images keep their text, other brackets stay as written;
/// emphasis and code marks go. A `*` between spaces (arithmetic) and `_`
/// (snake_case, __init__) stay.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        match link(&rest[open..]) {
            Some((label, used)) => {
                out.push_str(rest[..open].strip_suffix('!').unwrap_or(&rest[..open]));
                out.push_str(label);
                rest = &rest[open + used..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = &rest[open + 1..];
            }
        }
    }
    out.push_str(rest);
    let chars: Vec<char> = out.chars().collect();
    chars
        .iter()
        .enumerate()
        .filter(|&(i, &c)| match c {
            '`' => false,
            '*' => {
                let spaced = |j: Option<usize>| {
                    j.and_then(|j| chars.get(j))
                        .is_none_or(|c| c.is_whitespace())
                };
                spaced(i.checked_sub(1)) && spaced(Some(i + 1)) && i > 0 && i + 1 < chars.len()
            }
            _ => true,
        })
        .map(|(_, c)| c)
        .collect()
}

/// `[label](target)` at the start of `text`: the label and the bytes used.
/// The label ends at the first `]`; the target's parentheses must balance.
fn link(text: &str) -> Option<(&str, usize)> {
    let close = text.find(']')?;
    let target = text[close + 1..].strip_prefix('(')?;
    let mut depth = 1;
    for (i, c) in target.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some((&text[1..close], close + 2 + i + 1));
        }
    }
    None
}
