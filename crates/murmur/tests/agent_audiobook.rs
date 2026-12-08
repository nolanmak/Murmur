//! nolanmak/murmur-deprecated#123: documents to plain text, and text to one audiobook file. Fake
//! `say`, `textutil` and `afconvert` only; no audio device or network.
use murmur::agent::{audiobook, doc_text, speech::Engine, synth::Run};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).map(|i| &args[i + 1])
}

/// program, args
type Call = (PathBuf, Vec<String>);

/// Fakes the three system programs. `say` writes a 24 kHz mono WAV whose
/// samples are the input text's bytes (padded to even), so the joined book
/// shows chunk order; `afconvert` copies its WAV input to the output path;
/// `textutil` writes `converted`.
#[derive(Default, Clone)]
struct Fakes {
    calls: Arc<Mutex<Vec<Call>>>,
    fail_say_on: Option<usize>,
    fail_convert: bool,
    converted: String,
}
impl Run for Fakes {
    fn run(&self, program: &Path, args: &[String]) -> Result<(), String> {
        let mut calls = self.calls.lock().unwrap();
        calls.push((program.to_path_buf(), args.to_vec()));
        match program.to_str().unwrap() {
            "/usr/bin/say" => {
                let says = calls.iter().filter(|c| c.0.ends_with("say")).count();
                if self.fail_say_on == Some(says) {
                    return Err("Speech synthesis failed".into());
                }
                let mut data = std::fs::read(arg_after(args, "-f").unwrap()).unwrap();
                if data.len() % 2 == 1 {
                    data.push(0);
                }
                std::fs::write(arg_after(args, "-o").unwrap(), wav(&data)).unwrap();
            }
            "/usr/bin/afconvert" => {
                if self.fail_convert {
                    return Err("Speech synthesis failed".into());
                }
                let n = args.len();
                std::fs::copy(&args[n - 2], &args[n - 1]).unwrap();
            }
            "/usr/bin/textutil" => {
                std::fs::write(arg_after(args, "-output").unwrap(), &self.converted).unwrap();
            }
            other => panic!("unexpected program {other}"),
        }
        Ok(())
    }
}

fn wav(data: &[u8]) -> Vec<u8> {
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    for v in [1u16, 1] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&24000u32.to_le_bytes());
    out.extend_from_slice(&48000u32.to_le_bytes());
    for v in [2u16, 16] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    out
}

fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Runtime::new().unwrap().block_on(future)
}

#[test]
fn markdown_is_read_as_plain_prose() {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("paper.md");
    std::fs::write(
        &md,
        "# The Title\n\nSome **bold** and *soft* words with `code` and a [link](https://example.com).\n\n```rust\nfn hidden() {}\n```\n\n- First point\n2. Second point\n> Quoted line\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n![A chart](chart.png)\nsnake_case stays.\n",
    )
    .unwrap();
    let text = doc_text::extract(&md, &Fakes::default()).unwrap();
    assert_eq!(
        text,
        "The Title.\n\nSome bold and soft words with code and a link.\n\nFirst point\nSecond point\nQuoted line\n\na b\n1 2\n\nA chart\nsnake_case stays.\n"
    );
}

#[test]
fn markdown_fences_links_and_symbols_follow_commonmark() {
    use doc_text::markdown;
    // A tilde block containing a backtick line closes only on its own fence.
    assert_eq!(
        markdown("~~~\n```python\ncode\n~~~\nAfter tilde.\n"),
        "After tilde.\n"
    );
    // A longer fence is not closed by a shorter one inside it.
    assert_eq!(
        markdown("````\n```\ninner\n```\n````\nAfter.\n"),
        "After.\n"
    );
    // Backticks in the info string mean inline code, not a fence.
    assert_eq!(
        markdown("```js``` is how you start.\nNext line.\n"),
        "js is how you start.\nNext line.\n"
    );
    // Brackets that are not links stay; parentheses in URLs are balanced.
    assert_eq!(
        markdown("See [1] and [the docs](http://x).\n"),
        "See [1] and the docs.\n"
    );
    assert_eq!(
        markdown("Read [Foo](https://e.org/Foo_(bar)) now.\n"),
        "Read Foo now.\n"
    );
    // Arithmetic and dunder names are prose, not emphasis.
    assert_eq!(
        markdown("2 * 3 = 6, __init__ and **bold** *soft*.\n"),
        "2 * 3 = 6, __init__ and bold soft.\n"
    );
}

#[test]
fn a_document_must_be_a_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder.txt");
    std::fs::create_dir(&folder).unwrap();
    assert!(doc_text::extract(&folder, &Fakes::default()).is_err());
}

#[test]
fn plain_text_is_read_as_is_and_rich_documents_go_through_textutil() {
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("notes.txt");
    std::fs::write(&txt, "Plain *text* stays.").unwrap();
    assert_eq!(
        doc_text::extract(&txt, &Fakes::default()).unwrap(),
        "Plain *text* stays."
    );
    for name in ["report.docx", "page.html", "memo.rtf"] {
        let path = dir.path().join(name);
        std::fs::write(&path, b"binary").unwrap();
        let fakes = Fakes {
            converted: "Converted words.".into(),
            ..Default::default()
        };
        assert_eq!(
            doc_text::extract(&path, &fakes).unwrap(),
            "Converted words."
        );
        let calls = fakes.calls.lock().unwrap();
        assert_eq!(calls[0].0, PathBuf::from("/usr/bin/textutil"));
        assert_eq!(calls[0].1[..3], ["-convert", "txt", "-output"]);
        assert_eq!(calls[0].1.last().unwrap(), &path.to_string_lossy());
        // The converted copy is a temp file, gone afterwards.
        assert!(!Path::new(arg_after(&calls[0].1, "-output").unwrap()).exists());
    }
    for name in ["paper.pdf", "image.png"] {
        let path = dir.path().join(name);
        std::fs::write(&path, b"x").unwrap();
        let error = doc_text::extract(&path, &Fakes::default()).unwrap_err();
        assert!(error.contains("extract"), "{name}: {error}");
    }
}

#[test]
fn chunks_are_joined_in_order_into_one_wav_then_converted_once() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("book.m4a");
    let fakes = Fakes::default();
    let text = "A sentence of the book. ".repeat(400); // several system chunks
    run(audiobook::render(&text, &Engine::System, &fakes, &out)).unwrap();
    let calls = fakes.calls.lock().unwrap();
    let says: Vec<_> = calls.iter().filter(|c| c.0.ends_with("say")).collect();
    assert!(says.len() > 1);
    let converts: Vec<_> = calls
        .iter()
        .filter(|c| c.0.ends_with("afconvert"))
        .collect();
    assert_eq!(converts.len(), 1);
    assert_eq!(converts[0].1[..4], ["-f", "m4af", "-d", "aac"]);
    // The fake converter copied the joined WAV: one header, every chunk's
    // samples in order, data length equal to their sum.
    let book = std::fs::read(&out).unwrap();
    let data = murmur::agent::synth::wav_data(&book).unwrap();
    let expected: Vec<u8> =
        murmur::agent::speech::chunks(text.trim(), murmur::agent::speech::SYSTEM_CHUNK)
            .into_iter()
            .flat_map(|c| {
                let mut b = c.into_bytes();
                if b.len() % 2 == 1 {
                    b.push(0);
                }
                b
            })
            .collect();
    assert_eq!(data, expected.as_slice());
    assert_eq!(
        u32::from_le_bytes(book[4..8].try_into().unwrap()) as usize,
        book.len() - 8
    );
    // Only the finished book is left in the folder.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("book.m4a")]);
}

#[test]
fn a_missing_output_folder_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("Downloads/book.m4a");
    run(audiobook::render(
        "Short book.",
        &Engine::System,
        &Fakes::default(),
        &out,
    ))
    .unwrap();
    assert!(out.exists());
}

#[test]
fn a_failed_render_leaves_nothing_behind() {
    for fakes in [
        Fakes {
            fail_say_on: Some(2),
            ..Default::default()
        },
        Fakes {
            fail_convert: true,
            ..Default::default()
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("book.m4a");
        let text = "A sentence of the book. ".repeat(400);
        assert!(run(audiobook::render(&text, &Engine::System, &fakes, &out)).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[test]
fn the_output_defaults_to_downloads_and_never_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("Downloads");
    std::fs::create_dir(&downloads).unwrap();
    let doc = Path::new("/somewhere/White Paper.md");
    let free = |_: &Path| false;
    let first = audiobook::output_path(doc, None, &downloads, &free);
    assert_eq!(first, downloads.join("White Paper-audiobook.m4a"));
    std::fs::write(&first, b"x").unwrap();
    let second = audiobook::output_path(doc, None, &downloads, &free);
    assert_eq!(second, downloads.join("White Paper-audiobook-1.m4a"));
    std::fs::write(&second, b"x").unwrap();
    assert_eq!(
        audiobook::output_path(doc, None, &downloads, &free),
        downloads.join("White Paper-audiobook-2.m4a")
    );
    let chosen = dir.path().join("mine.m4a");
    assert_eq!(
        audiobook::output_path(doc, Some(&chosen), &downloads, &free),
        chosen
    );
    std::fs::write(&chosen, b"x").unwrap();
    assert_eq!(
        audiobook::output_path(doc, Some(&chosen), &downloads, &free),
        dir.path().join("mine-1.m4a")
    );
    // A path reserved by a render still in progress is skipped too.
    let reserved = downloads.join("White Paper-audiobook-2.m4a");
    assert_eq!(
        audiobook::output_path(doc, None, &downloads, &|p: &Path| p == reserved),
        downloads.join("White Paper-audiobook-3.m4a")
    );
}
