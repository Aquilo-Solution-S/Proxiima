//! How a text is cut for embedding: one vector for each passage, so that one
//! matter of a long text is found as well as a text of its own.

use std::ops::Range;

/// The most characters of one passage (`Proxiima.Embeddings.passageChars`).
pub const PASSAGE_CHARS: usize = crate::ledger!(Proxiima.Embeddings.passageChars);

/// The passages of `text` in order, each its bytes in it: as many whole
/// sentences as [`PASSAGE_CHARS`] hold, a longer sentence cut between words and
/// a longer word anywhere. White space between two passages is in neither. A
/// text of nothing else is one passage, so every text has at least one.
///
/// Who changes the cut has every text embedded again: a migration clears
/// `embedding_heads.passages_version`, which says a head's vectors are of these.
#[must_use]
pub fn passages(text: &str) -> Vec<Range<usize>> {
    let mut cut = Vec::new();
    let mut from = text.len() - text.trim_start().len();
    while from < text.len() {
        let end = from + passage_end(&text[from..]);
        cut.push(from..from + text[from..end].trim_end().len());
        from = end + (text.len() - end - text[end..].trim_start().len());
    }
    if cut.is_empty() {
        cut.push(0..passage_end(text));
    }
    cut
}

/// Where the first passage of `rest` ends, after its last character.
fn passage_end(rest: &str) -> usize {
    let Some((limit, next)) = rest.char_indices().nth(PASSAGE_CHARS) else {
        return rest.len();
    };
    let mut sentence = None;
    let mut word = next.is_whitespace().then_some(limit);
    let mut before = None;
    for (at, this) in rest[..limit].char_indices() {
        if this.is_whitespace() {
            word = word.max(Some(at));
            if this == '\n' || matches!(before, Some('.' | '!' | '?')) {
                sentence = Some(at);
            }
        }
        before = Some(this);
    }
    if next == '\n' || next.is_whitespace() && matches!(before, Some('.' | '!' | '?')) {
        sentence = Some(limit);
    }
    sentence.or(word).unwrap_or(limit)
}

/// A question as it was asked by meaning in one embedding space, and of whom.
#[derive(Debug, Clone, PartialEq)]
pub struct AskedVector {
    pub owners: Vec<crate::OwnerId>,
    pub vector: super::SpaceVector,
}

/// The passage of a memory's or a Goal's embedded text that lies nearest to a
/// question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearestPassage {
    pub entity_id: uuid::Uuid,
    text: String,
    at: Range<usize>,
}

impl NearestPassage {
    /// Passage `ordinal` of `text` under the current cut, or `None` where the
    /// text has fewer.
    #[must_use]
    pub fn of(entity_id: uuid::Uuid, text: String, ordinal: usize) -> Option<Self> {
        let at = passages(&text).into_iter().nth(ordinal)?;
        Some(Self {
            entity_id,
            text,
            at,
        })
    }

    /// The passage as it is embedded.
    #[must_use]
    pub fn words(&self) -> &str {
        &self.text[self.at.clone()]
    }

    /// The bytes of `body` this passage is: the embedded text can hold `title`
    /// before it and tags after it. `None` where the passage lies outside of
    /// `body` or is of another text.
    #[must_use]
    pub fn within(&self, title: &str, body: &str) -> Option<Range<usize>> {
        // A title before the body, or tags after it, can repeat words of it. A
        // title that is only shown, cut from the body, is not in the text.
        let text = self.text.as_str();
        let titled = text.strip_prefix(title).map_or("", str::trim_start);
        let start = if titled.starts_with(body) {
            text.len() - titled.len()
        } else {
            text.find(body)?
        };
        let from = self.at.start.saturating_sub(start);
        let to = self.at.end.checked_sub(start)?.min(body.len());
        (from < to).then_some(from..to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_passage_shows_what_of_the_body_it_is() {
        let sentence = |of: char| format!("{}.", String::from(of).repeat(PASSAGE_CHARS - 1));
        let [a, b, c] = ['a', 'b', 'c'].map(sentence);
        let body = format!("{a} {b} {c}");
        let text = format!("Title {body} tag");
        let within = |body: &str, ordinal| {
            let passage = NearestPassage::of(uuid::Uuid::nil(), text.clone(), ordinal);
            passage.and_then(|passage| passage.within("Title", body))
        };
        // The title is one character too long with the first sentence.
        assert_eq!(within(&body, 0), None);
        assert_eq!(within(&body, 1), Some(0..300));
        assert_eq!(within(&body, 2), Some(301..601));
        assert_eq!(within(&body, 3), Some(602..902));
        assert_eq!(within(&body, 4), None, "the tag");
        assert_eq!(within(&body, 5), None);
        assert_eq!(within("another text", 2), None);

        let of = |[title, body, tag]: [&str; 3], ordinal| {
            let text = format!("{title} {body} {tag}");
            NearestPassage::of(uuid::Uuid::nil(), text.trim().to_owned(), ordinal)?
                .within(title, body)
        };
        let short = "It opens at nine. Bring wood.";
        assert_eq!(of(["Hut", short, "hut lake"], 0), Some(0..short.len()));
        let a = |times: usize| "a".repeat(times);
        let body = format!("{} {}", a(199), a(190));
        let twice = of([&a(199), &body, ""], 2);
        assert_eq!(
            twice,
            Some(200..390),
            "a title that begins as the body does"
        );
        let body = ["red"; 74].join(" ");
        assert_eq!(of(["T", &body, "red"], 0), Some(0..body.len()));
        assert_eq!(of(["T", &body, "red"], 1), None, "a tag the body holds");
        let decision = NearestPassage::of(uuid::Uuid::nil(), text.clone(), 2).unwrap();
        let cut = decision.within(&text[..240], &text);
        assert_eq!(cut, Some(307..607), "a title cut from the body");
    }

    fn cut(text: &str) -> Vec<&str> {
        passages(text).into_iter().map(|at| &text[at]).collect()
    }

    #[test]
    fn a_passage_is_as_many_whole_sentences_as_fit() {
        let sentence = |of: char| format!("{}.", String::from(of).repeat(PASSAGE_CHARS / 2 - 1));
        let [a, b, c] = ['a', 'b', 'c'].map(sentence);
        // Two sentences and the space between them are one character too many.
        assert_eq!(cut(&format!("{a} {b}\n\n{c}\n")), [&a, &b, &c]);
        let short = b.replacen('b', "", 1);
        assert_eq!(
            cut(&format!("{a} {short} {c}")),
            [format!("{a} {short}"), c.clone()]
        );
        // A line ends a sentence that has no mark.
        let line = "l".repeat(PASSAGE_CHARS / 2);
        assert_eq!(cut(&format!("{line}\n{a} {b}")), [&line, &a, &b]);
        assert_eq!(cut(&format!("{line}\n{a}")), [&line, &a]);
    }

    #[test]
    fn a_long_sentence_is_cut_between_words_and_a_long_word_anywhere() {
        let half = "w".repeat(PASSAGE_CHARS / 2);
        assert_eq!(
            cut(&format!("{half} {half} 3.5")),
            [&half[..], &format!("{half} 3.5")]
        );
        let whole = "é".repeat(PASSAGE_CHARS);
        assert_eq!(cut(&format!("{whole}{half}")), [&whole, &half]);
        assert_eq!(cut(&format!("{whole} {half}")), [&whole, &half]);
    }

    #[test]
    fn a_short_text_is_one_passage_and_no_word_is_lost() {
        assert_eq!(
            cut("The hut opens in May. Bring wood."),
            ["The hut opens in May. Bring wood."]
        );
        assert_eq!(cut(" \n"), [" \n"]);
        assert_eq!(cut(&" ".repeat(PASSAGE_CHARS * 2))[0].len(), PASSAGE_CHARS);
        assert_eq!(cut(""), [""]);
        let text = "Ein Satz über den Zaun, der 12.5 m lang ist! Und? Noch einer.\n".repeat(40);
        let passages = cut(&text);
        assert!(
            passages
                .iter()
                .all(|passage| passage.chars().count() <= PASSAGE_CHARS)
        );
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            passages
                .iter()
                .flat_map(|passage| words(passage))
                .collect::<Vec<_>>(),
            words(&text)
        );
    }
}
