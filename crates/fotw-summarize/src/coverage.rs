//! Citation coverage for Call A (spec 8.6).
//!
//! `coverage = cited_claims / total_claims` over substantive claims, with a
//! banner below 0.7 and a dashed left border on the uncited paragraphs.
//!
//! **Two rules here are about restraint, and both are easy to "improve" into
//! something worse.**
//!
//! *Do not delete uncited claims.* The tempting move is to strip anything
//! without a citation and report 1.0. What that deletes is the connective
//! tissue — "this is the third week the same blocker has come up", an
//! observation no single segment supports and no participant said out loud.
//! That is often the most valuable sentence in the summary. Spec 8.6 says
//! render it with a dashed border and let the reader judge. So
//! [`CoverageReport`] returns the blocks **unmodified** and reports which
//! claims are uncited alongside them.
//!
//! *Call it grounding, never accuracy.* A model can cite a real segment while
//! mischaracterizing what it says; the citation is then honest about its source
//! and wrong about its content, and coverage still reads 1.0. [`METRIC_LABEL`]
//! exists so that the string lives in one place and cannot drift into
//! "accuracy" in a UI three layers up.

use crate::adapter::AnnotatedBlock;
use crate::document::TranscriptDocument;

/// Below this, the banner shows (spec 8.6).
pub const LOW_GROUNDING_THRESHOLD: f64 = 0.7;

/// The metric's name. **Never "accuracy"** — see the module docs.
pub const METRIC_LABEL: &str = "transcript grounding";

/// The banner text spec 8.6 specifies.
pub const LOW_GROUNDING_BANNER: &str =
    "This summary has low transcript grounding — review before sharing.";

/// A claim is substantive above this many words (spec 8.6).
pub const MIN_CLAIM_WORDS: usize = 12;

/// What counts as a claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageConfig {
    /// Words a sentence needs to be substantive. Spec 8.6 says "> 12".
    pub min_words: usize,
    /// Whether the text of a list item can be a claim.
    ///
    /// Spec 8.6 excludes "a bullet marker", which is ambiguous between *the
    /// marker* and *the whole bullet*. Defaulting to `true` — strip the marker,
    /// judge the content — because meeting notes put most of their substance in
    /// bullets, and excluding them entirely would make coverage a measurement
    /// of the prose around the notes rather than of the notes. Set to `false`
    /// for the literal reading.
    pub include_list_items: bool,
}

impl Default for CoverageConfig {
    fn default() -> Self {
        Self {
            min_words: MIN_CLAIM_WORDS,
            include_list_items: true,
        }
    }
}

/// One substantive claim found in the generated document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// Index of the response block the claim appeared in.
    pub block_index: usize,
    /// The sentence.
    pub text: String,
    /// Its word count, after markdown markers are stripped.
    pub word_count: usize,
    /// Whether the block carrying it had at least one citation.
    pub cited: bool,
}

/// The result of measuring one generated document.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverageReport {
    /// Every substantive claim, cited and uncited alike.
    pub claims: Vec<Claim>,
    /// Substantive claims with at least one citation.
    pub cited_claims: usize,
    /// Substantive claims in total.
    pub total_claims: usize,
}

impl CoverageReport {
    /// `cited / total`, or 1.0 for a document with no substantive claims.
    ///
    /// An empty document is vacuously grounded. Returning 0.0 would banner
    /// every short meeting as ungrounded, training the user to ignore the
    /// banner — which costs more than the edge case is worth.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.total_claims == 0 {
            return 1.0;
        }
        self.cited_claims as f64 / self.total_claims as f64
    }

    /// Whether the banner shows (spec 8.6: below 0.7).
    #[must_use]
    pub fn is_low_grounding(&self) -> bool {
        self.coverage() < LOW_GROUNDING_THRESHOLD
    }

    /// The banner, or `None` when grounding is adequate.
    #[must_use]
    pub fn banner(&self) -> Option<&'static str> {
        self.is_low_grounding().then_some(LOW_GROUNDING_BANNER)
    }

    /// Claims to render with a dashed left border (spec 8.6).
    #[must_use]
    pub fn uncited_claims(&self) -> Vec<&Claim> {
        self.claims.iter().filter(|claim| !claim.cited).collect()
    }
}

/// Measure citation coverage over a generated document.
///
/// Citations attach to response *blocks*: with the Citations API on, the model
/// emits a separate text block for each cited span, so block granularity is
/// close to claim granularity in practice. Every substantive sentence in a
/// block inherits that block's cited/uncited status.
#[must_use]
pub fn measure(blocks: &[AnnotatedBlock], config: &CoverageConfig) -> CoverageReport {
    let mut claims = Vec::new();

    for (block_index, block) in blocks.iter().enumerate() {
        let cited = !block.citations.is_empty();
        for line in block.text.lines() {
            let Some(content) = claim_text(line, config) else {
                continue;
            };
            for sentence in split_sentences(content) {
                let word_count = sentence.split_whitespace().count();
                if word_count > config.min_words {
                    claims.push(Claim {
                        block_index,
                        text: sentence.to_string(),
                        word_count,
                        cited,
                    });
                }
            }
        }
    }

    let cited_claims = claims.iter().filter(|claim| claim.cited).count();
    let total_claims = claims.len();
    CoverageReport {
        claims,
        cited_claims,
        total_claims,
    }
}

/// The claim-bearing text of a line, or `None` if the line is structure.
fn claim_text<'a>(line: &'a str, config: &CoverageConfig) -> Option<&'a str> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Headings are structure: "Decisions and open questions from the weekly
    // planning sync" is twelve words and no kind of claim.
    if trimmed.starts_with('#') {
        return None;
    }
    // A horizontal rule or a table separator is not prose either.
    if trimmed
        .chars()
        .all(|c| matches!(c, '-' | '=' | '*' | '_' | '|' | ' ' | ':'))
    {
        return None;
    }

    if let Some(rest) = strip_list_marker(trimmed) {
        return config.include_list_items.then_some(rest);
    }
    Some(trimmed)
}

/// Strip `-`, `*`, `+` or `1.` from the front of a list item.
fn strip_list_marker(line: &str) -> Option<&str> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some(rest.trim_start());
        }
    }
    // Ordered list: digits, then `.` or `)`, then a space.
    let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
    if !digits.is_empty() {
        let rest = &line[digits.len()..];
        for marker in [". ", ") "] {
            if let Some(rest) = rest.strip_prefix(marker) {
                return Some(rest.trim_start());
            }
        }
    }
    None
}

/// Split a line into sentences on `.`, `!` and `?`.
///
/// Naive on purpose. A real sentence splitter would need an abbreviation list,
/// and the cost of a wrong split here is one claim counted as two — which moves
/// a ratio slightly, not a decision.
fn split_sentences(text: &str) -> Vec<&str> {
    let mut sentences = Vec::new();
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let end = index + ch.len_utf8();
            let sentence = text[start..end].trim();
            if !sentence.is_empty() {
                sentences.push(sentence);
            }
            start = end;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        sentences.push(tail);
    }
    sentences
}

/// One line of a generated document and the transcript segments behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSource {
    /// Index into the document's lines, split on `\n`.
    pub line: usize,
    /// `TranscriptSegment::id`s, in transcript order. Empty for a substantive
    /// line nothing was cited for.
    pub segment_ids: Vec<String>,
}

/// What the reader can check: every cited line with its segments, and every
/// line holding a substantive claim that cites nothing.
///
/// Per line because that is what a reader sees as one statement. The API
/// returns a sentence as several blocks, the cited span between uncited
/// connecting words, so a block's text on its own is not something to mark.
/// A citation of a segment the document does not have is dropped, which can
/// leave a line uncited; it is never shown as a source.
#[must_use]
pub fn line_sources(
    blocks: &[AnnotatedBlock],
    document: &TranscriptDocument,
    config: &CoverageConfig,
) -> Vec<LineSource> {
    let mut lines: Vec<(String, std::collections::BTreeSet<usize>)> = vec![Default::default()];
    for block in blocks {
        let cited = || {
            block
                .citations
                .iter()
                .flat_map(crate::adapter::Citation::segment_indices)
                .filter(|index| document.segment(*index).is_some())
        };
        for (n, part) in block.text.split('\n').enumerate() {
            if n > 0 {
                lines.push(Default::default());
            }
            let (text, sources) = lines.last_mut().expect("starts with a line");
            text.push_str(part);
            if !part.trim().is_empty() {
                sources.extend(cited());
            }
        }
    }
    lines
        .into_iter()
        .enumerate()
        .filter(|(_, (text, sources))| {
            claim_text(text, config).is_some_and(|content| {
                !sources.is_empty()
                    || split_sentences(content)
                        .iter()
                        .any(|s| s.split_whitespace().count() > config.min_words)
            })
        })
        .map(|(line, (_, sources))| LineSource {
            line,
            segment_ids: sources
                .into_iter()
                .filter_map(|index| Some(document.segment(index)?.segment_id.clone()))
                .collect(),
        })
        .collect()
}

/// How many leading words of `line` are the user's own, given the notes they
/// typed.
///
/// Compared, not asked: a model that reports which text is the user's can be
/// wrong about it, and then its own words would be shown as theirs. A line is
/// the user's when it is one of their note lines, or opens with one that is set
/// off by a colon or a dash ("Pricing: moved to Friday"). Case, punctuation and
/// markdown do not count. Anything reworded counts as the model's.
#[must_use]
pub fn user_words(line: &str, notes: &str) -> usize {
    let words: Vec<&str> = content(line).split_whitespace().collect();
    // What is left of each word to compare; nothing, for a dash or "**".
    let bare: Vec<String> = words.iter().map(|word| bare(word)).collect();
    let spoken = |from: usize| bare[from..].iter().any(|word| !word.is_empty());

    let mut best = 0;
    for note in notes.lines() {
        let mut wanted = content(note)
            .split_whitespace()
            .map(self::bare)
            .filter(|word| !word.is_empty())
            .peekable();
        if wanted.peek().is_none() {
            continue;
        }
        let mut end = 0;
        while let Some(want) = wanted.peek() {
            match bare.get(end) {
                Some(word) if word.is_empty() => {}
                Some(word) if word == want => {
                    wanted.next();
                }
                _ => break,
            }
            end += 1;
        }
        if wanted.peek().is_some() {
            continue;
        }
        if !spoken(end) {
            return words.len();
        }
        let ended = words[end - 1].trim_end_matches(['*', '_']).ends_with(':');
        if ended || bare[end].is_empty() {
            best = best.max(end);
        }
    }
    best
}

/// A line without the one marker the reader does not see: a bullet, a quote or
/// a heading, whichever it is. The number of an ordered item stays, because it
/// is shown. This has to follow `renderMarkdown` in the dashboard's `app.js`,
/// which counts the same words.
fn content(line: &str) -> &str {
    let line = line.trim_end();
    let bullet = line.trim_start();
    if let Some(rest) = bullet.strip_prefix(['-', '*', '+'])
        && rest.starts_with(char::is_whitespace)
    {
        return rest;
    }
    if let Some(rest) = line.strip_prefix('>') {
        return rest;
    }
    let rest = line.trim_start_matches('#');
    let level = line.len() - rest.len();
    if (1..=6).contains(&level) && rest.starts_with(char::is_whitespace) {
        return rest;
    }
    line
}

fn bare(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_the_users_only_where_their_own_words_were_kept() {
        let notes = "# Launch\n- pricing??\n- Ship it on Friday\n\n---\nbudget - who owns it";
        for (line, words) in [
            ("## Launch", 1),
            ("- **Pricing**", 1),
            ("* ship it on Friday.", 4),
            // The note opens the line and the model goes on after it.
            ("- Pricing: moved to $20 a seat", 1),
            ("- **Ship it on Friday** — unless the tests fail", 4),
            ("Budget - who owns it: Dana, from March", 5),
            // Counted as the words are shown: one marker comes off, not two.
            ("## - Pricing: moved", 2),
            ("-\tPricing: moved to Friday", 1),
            ("> Pricing: moved to Friday", 1),
            // Only starts with the same word.
            ("- Pricing moved to $20 a seat", 0),
            ("- Ship it on Friday if the tests pass", 0),
            // Reworded, unrelated, or nothing to compare.
            ("- We ship on Friday", 0),
            ("Dana will ask legal.", 0),
            ("---", 0),
            ("", 0),
        ] {
            assert_eq!(user_words(line, notes), words, "{line:?}");
        }
        assert_eq!(user_words("Pricing", ""), 0);
    }

    fn spoken(ids: &[&str]) -> TranscriptDocument {
        let segments: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(n, id)| {
                let mut s = fotw_stt::TranscriptSegment::new(
                    "session",
                    fotw_stt::Source::System,
                    "fixture",
                    "fixture",
                );
                s.id = (*id).into();
                s.text = format!("line {n}");
                s.start_ms = n as u64 * 1_000;
                s.end_ms = s.start_ms + 900;
                s.is_final = true;
                s
            })
            .collect();
        TranscriptDocument::from_segments(&segments)
    }

    fn cites(text: &str, ranges: &[(usize, usize)]) -> AnnotatedBlock {
        AnnotatedBlock {
            text: text.into(),
            citations: ranges
                .iter()
                .map(|(from, to)| crate::adapter::Citation {
                    start_block_index: *from,
                    end_block_index: *to,
                    cited_text: String::new(),
                    document_index: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn a_line_gets_the_segments_of_every_cited_span_in_it() {
        let document = spoken(&["a", "b", "c", "d"]);
        let blocks = [
            cites("## Decisions\n- The team ", &[]),
            cites("will ship on Friday", &[(2, 3)]),
            cites(" and ", &[]),
            cites("tell support", &[(0, 2), (2, 3)]),
            cites(".\n- Short aside.\n", &[]),
            cites(
                "This is the third week in a row that the very same blocker has come up again.",
                &[],
            ),
        ];
        let source = |line, ids: &[&str]| LineSource {
            line,
            segment_ids: ids.iter().map(|id| (*id).to_string()).collect(),
        };
        assert_eq!(
            line_sources(&blocks, &document, &CoverageConfig::default()),
            [source(1, &["a", "b", "c"]), source(3, &[])],
            "a heading and a short aside make no claim"
        );
    }

    #[test]
    fn a_citation_of_a_segment_that_does_not_exist_is_not_a_source() {
        let document = spoken(&["a"]);
        let long =
            "The budget was approved by everyone on the call without any further changes at all.";
        assert_eq!(
            line_sources(
                &[cites(long, &[(7, 9)])],
                &document,
                &CoverageConfig::default()
            ),
            [LineSource {
                line: 0,
                segment_ids: vec![]
            }]
        );
        assert_eq!(
            line_sources(
                &[cites(long, &[(0, 9)])],
                &document,
                &CoverageConfig::default()
            ),
            [LineSource {
                line: 0,
                segment_ids: vec!["a".into()]
            }]
        );
    }
    use crate::adapter::Citation;

    fn citation(block: usize) -> Citation {
        Citation {
            start_block_index: block,
            end_block_index: block + 1,
            cited_text: "something that was said".to_string(),
            document_index: 0,
        }
    }

    fn cited(text: &str) -> AnnotatedBlock {
        AnnotatedBlock {
            text: text.to_string(),
            citations: vec![citation(0)],
        }
    }

    fn uncited(text: &str) -> AnnotatedBlock {
        AnnotatedBlock {
            text: text.to_string(),
            citations: Vec::new(),
        }
    }

    const LONG: &str =
        "The team agreed to move the storage layer to SQLite before the beta ships next month.";
    const SHORT: &str = "We shipped it.";

    #[test]
    fn coverage_is_cited_over_total_substantive_claims() {
        let report = measure(
            &[cited(LONG), cited(LONG), uncited(LONG), uncited(LONG)],
            &CoverageConfig::default(),
        );
        assert_eq!(report.total_claims, 4);
        assert_eq!(report.cited_claims, 2);
        assert!((report.coverage() - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn a_short_sentence_is_not_a_substantive_claim() {
        // Spec 8.6: "> 12 words". A twelve-word sentence is not one; thirteen
        // is. Getting the boundary wrong shifts every ratio in the product.
        let twelve = "one two three four five six seven eight nine ten eleven twelve";
        let thirteen = format!("{twelve} thirteen");
        assert_eq!(twelve.split_whitespace().count(), 12);

        let report = measure(
            &[uncited(twelve), uncited(&thirteen), uncited(SHORT)],
            &CoverageConfig::default(),
        );
        assert_eq!(report.total_claims, 1);
        assert_eq!(report.claims[0].word_count, 13);
    }

    #[test]
    fn headings_are_never_claims_however_long() {
        let heading = "## Decisions and open questions from the weekly planning sync with the team";
        assert!(heading.split_whitespace().count() > MIN_CLAIM_WORDS);
        let report = measure(&[uncited(heading)], &CoverageConfig::default());
        assert_eq!(report.total_claims, 0);
    }

    #[test]
    fn horizontal_rules_and_table_separators_are_not_claims() {
        let report = measure(
            &[uncited("---"), uncited("| --- | --- |"), uncited("***")],
            &CoverageConfig::default(),
        );
        assert_eq!(report.total_claims, 0);
    }

    #[test]
    fn a_bullets_content_is_judged_without_its_marker() {
        // The default reading: the marker is structure, the sentence after it
        // is the claim. Meeting notes live in bullets.
        for line in [
            format!("- {LONG}"),
            format!("* {LONG}"),
            format!("+ {LONG}"),
            format!("1. {LONG}"),
            format!("2) {LONG}"),
        ] {
            let report = measure(&[uncited(&line)], &CoverageConfig::default());
            assert_eq!(report.total_claims, 1, "{line:?} was not counted");
            assert!(!report.claims[0].text.starts_with(['-', '*', '+']));
        }
    }

    #[test]
    fn the_literal_reading_of_spec_8_6_is_available_as_config() {
        let config = CoverageConfig {
            include_list_items: false,
            ..CoverageConfig::default()
        };
        let report = measure(&[uncited(&format!("- {LONG}"))], &config);
        assert_eq!(report.total_claims, 0);
    }

    #[test]
    fn several_sentences_in_one_block_are_separate_claims() {
        let block = format!("{LONG} {LONG}");
        let report = measure(&[cited(&block)], &CoverageConfig::default());
        assert_eq!(report.total_claims, 2);
        assert_eq!(report.cited_claims, 2);
    }

    #[test]
    fn low_grounding_fires_below_zero_point_seven_and_not_at_it() {
        // 7 of 10 is exactly the threshold and must NOT banner; 6 of 10 must.
        let mut blocks: Vec<AnnotatedBlock> = (0..7).map(|_| cited(LONG)).collect();
        blocks.extend((0..3).map(|_| uncited(LONG)));
        let at_threshold = measure(&blocks, &CoverageConfig::default());
        assert!((at_threshold.coverage() - 0.7).abs() < 1e-9);
        assert!(!at_threshold.is_low_grounding());
        assert!(at_threshold.banner().is_none());

        let mut blocks: Vec<AnnotatedBlock> = (0..6).map(|_| cited(LONG)).collect();
        blocks.extend((0..4).map(|_| uncited(LONG)));
        let below = measure(&blocks, &CoverageConfig::default());
        assert!(below.is_low_grounding());
        assert_eq!(below.banner(), Some(LOW_GROUNDING_BANNER));
    }

    #[test]
    fn uncited_claims_are_reported_never_deleted() {
        // Spec 8.6 is explicit: do not silently delete them. Deletion loses
        // genuinely-inferred connective tissue, which is often the only
        // sentence in the summary the reader could not have written themselves.
        let inference =
            "This is the third meeting in a row where the same migration blocker has come up.";
        let blocks = vec![cited(LONG), uncited(inference)];
        let report = measure(&blocks, &CoverageConfig::default());

        assert_eq!(report.total_claims, 2);
        let uncited_claims = report.uncited_claims();
        assert_eq!(uncited_claims.len(), 1);
        assert_eq!(uncited_claims[0].text, inference);
        // And the caller's blocks are untouched -- `measure` takes a slice and
        // returns a report, so there is no path by which it could edit them.
        assert_eq!(blocks[1].text, inference);
    }

    #[test]
    fn a_claim_points_back_at_the_block_it_came_from() {
        // The UI needs this to draw the dashed border in the right place.
        let report = measure(
            &[cited(LONG), uncited(LONG), cited(LONG)],
            &CoverageConfig::default(),
        );
        assert_eq!(report.uncited_claims()[0].block_index, 1);
    }

    #[test]
    fn a_document_with_no_substantive_claims_is_vacuously_grounded() {
        let report = measure(
            &[uncited(SHORT), uncited("# Notes")],
            &CoverageConfig::default(),
        );
        assert_eq!(report.total_claims, 0);
        assert!((report.coverage() - 1.0).abs() < f64::EPSILON);
        assert!(!report.is_low_grounding());
    }

    #[test]
    fn the_metric_is_called_grounding_and_not_accuracy() {
        // Spec 8.6 is emphatic: a model can cite a real segment while
        // mischaracterizing it, so coverage of 1.0 does not mean zero
        // hallucination. The name is the only thing stopping a reader from
        // concluding otherwise, and it lives here so a UI cannot rename it.
        assert_eq!(METRIC_LABEL, "transcript grounding");
        assert!(!METRIC_LABEL.contains("accur"));
        assert!(LOW_GROUNDING_BANNER.contains("transcript grounding"));
        assert!(!LOW_GROUNDING_BANNER.contains("accur"));
    }
}
