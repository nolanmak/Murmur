//! A document's readable text for an audiobook (#123). Plain text is read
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
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || is_rule(trimmed) {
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

/// Links and images keep their text; emphasis and code marks go. A single
/// `_` stays, so snake_case words survive.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let label_end = rest[open..].find("](").map(|i| open + i);
        let target_end = label_end.and_then(|l| rest[l..].find(')').map(|i| l + i));
        match (label_end, target_end) {
            (Some(label_end), Some(target_end)) => {
                out.push_str(rest[..open].trim_end_matches('!'));
                out.push_str(&rest[open + 1..label_end]);
                rest = &rest[target_end + 1..];
            }
            _ => break,
        }
    }
    out.push_str(rest);
    out.replace("**", "")
        .replace("__", "")
        .replace(['*', '`'], "")
}
