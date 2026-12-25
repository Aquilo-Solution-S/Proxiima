//! Whole sentences of a stored conversation turn.
//!
//! A quote is a run of whole units, so nobody can store "Make it 15." out of
//! "Don't make it 15.". The rule is `Proxiima.Decisions.endsUnit`. Every
//! doubt joins two sentences, none cuts one
//! (`Proxiima.Decisions.doubt_only_joins`,
//! `Proxiima.Decisions.a_list_stays_with_its_introduction`).

use std::ops::Range;

const SHORT_FORMS: &str = crate::ledger!(Proxiima.Decisions.shortForms);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordBefore {
    Plain,
    InnerStop,
    OneCharacter,
    ShortNumber,
    ShortForm,
}

impl WordBefore {
    fn of(word: &str) -> Self {
        let length = word.chars().count();
        if word.contains('.') {
            Self::InnerStop
        } else if length <= 1 {
            Self::OneCharacter
        } else if length <= 3 && word.bytes().all(|byte| byte.is_ascii_digit()) {
            Self::ShortNumber
        } else if SHORT_FORMS
            .split(' ')
            .any(|form| form == word.to_lowercase())
        {
            Self::ShortForm
        } else {
            Self::Plain
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndMark {
    Sure,
    FullStop(WordBefore),
}

impl EndMark {
    /// The mark at the end of `before`, seen through closing quotes and
    /// brackets.
    fn of(before: &str) -> Option<Self> {
        let before = before.trim_end_matches(['"', '\'', ')', '”', '’', '“', ']']);
        if before.ends_with(['!', '?', '…']) {
            return Some(Self::Sure);
        }
        let word = before.strip_suffix('.')?;
        let start = word
            .rfind(|c: char| c.is_whitespace() || c == '(')
            .map_or(0, |at| {
                at + word[at..].chars().next().map_or(0, char::len_utf8)
            });
        Some(Self::FullStop(WordBefore::of(&word[start..])))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextAfter {
    NoSpace,
    Nothing,
    Lowercase,
    Digit,
    ListItem,
    Other,
}

impl TextAfter {
    fn of(rest: &str) -> Self {
        if !rest.starts_with(char::is_whitespace) {
            return Self::NoSpace;
        }
        let rest = rest.trim_start();
        match rest.chars().next() {
            None => Self::Nothing,
            Some(_) if starts_item(rest) => Self::ListItem,
            Some(next) if next.is_lowercase() => Self::Lowercase,
            Some(next) if next.is_numeric() => Self::Digit,
            Some(_) => Self::Other,
        }
    }
}

/// Whether `text` starts as a list item: with a sign, or with a counter as
/// "2.", "1:", "b)" or "(3)".
// `Causa.Decisions.startsItem`.
fn starts_item(text: &str) -> bool {
    let inner = text.strip_prefix('(').unwrap_or(text);
    let after = inner.trim_start_matches(char::is_alphanumeric);
    let counter = &inner[..inner.len() - after.len()];
    let counts = match after.chars().next() {
        Some(')') => !counter.is_empty(),
        Some('.' | ':') => {
            counter.chars().count() == 1
                || (!counter.is_empty() && counter.chars().all(char::is_numeric))
        }
        _ => false,
    };
    counts || text.starts_with(['-', '*', '•', '·', '‣', '+', '–', '—'])
}

// `Proxiima.Decisions.endsUnit`.
const fn ends_unit(mark: EndMark, after: TextAfter) -> bool {
    match (mark, after) {
        (_, TextAfter::Nothing)
        | (EndMark::Sure, TextAfter::Digit)
        | (EndMark::Sure | EndMark::FullStop(WordBefore::Plain), TextAfter::Other) => true,
        (_, TextAfter::NoSpace | TextAfter::Lowercase | TextAfter::ListItem)
        | (EndMark::FullStop(_), TextAfter::Digit)
        | (
            EndMark::FullStop(
                WordBefore::InnerStop
                | WordBefore::OneCharacter
                | WordBefore::ShortNumber
                | WordBefore::ShortForm,
            ),
            TextAfter::Other,
        ) => false,
    }
}

/// `text` cut into its units: their ranges touch and cover all of it.
fn units(text: &str) -> Vec<Range<usize>> {
    let mut units = Vec::new();
    let mut start = 0;
    for (at, space) in text.char_indices() {
        // A unit ends only before white space, so nothing else is looked at.
        if space.is_whitespace()
            && EndMark::of(&text[start..at])
                .is_some_and(|mark| ends_unit(mark, TextAfter::of(&text[at..])))
        {
            units.push(start..at);
            start = at;
        }
    }
    if start < text.len() {
        units.push(start..text.len());
    }
    units
}

/// White space compares as one space, wherever the words stand.
pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why an anchor names no quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnchorRefusal {
    NotFound,
    /// The anchor stands in the message more than once.
    Ambiguous,
}

/// The smallest run of whole units of `message` around the one place where
/// `anchor` stands, as the message has it.
pub(crate) fn around_anchor<'a>(message: &'a str, anchor: &str) -> Result<&'a str, AnchorRefusal> {
    let anchor = normalized(anchor);
    let mut words = String::new();
    // Where each byte of the normalized message stands in the message.
    let mut places = Vec::new();
    for word in message.split_whitespace() {
        let place = word.as_ptr() as usize - message.as_ptr() as usize;
        if !words.is_empty() {
            words.push(' ');
            places.push(place - 1);
        }
        words.push_str(word);
        places.extend(place..place + word.len());
    }
    if anchor.is_empty() {
        return Err(AnchorRefusal::NotFound);
    }
    let first = words.find(&anchor).ok_or(AnchorRefusal::NotFound)?;
    if words.rfind(&anchor) != Some(first) {
        return Err(AnchorRefusal::Ambiguous);
    }
    let (from, to) = (places[first], places[first + anchor.len() - 1]);
    let units = units(message);
    let covering = |place: usize| {
        units
            .iter()
            .find(|unit| unit.contains(&place))
            .expect("units cover the message")
    };
    Ok(message[covering(from).start..covering(to).end].trim())
}

/// `words` as they stand in `message`, when they are a run of its whole
/// units.
pub(crate) fn as_whole_units<'a>(message: &'a str, words: &str) -> Option<&'a str> {
    let words = normalized(words);
    let units = units(message);
    units.iter().enumerate().find_map(|(first, unit)| {
        units[first..]
            .iter()
            .map(|last| message[unit.start..last.end].trim())
            .take_while(|run| normalized(run).len() <= words.len())
            .find(|run| !words.is_empty() && normalized(run) == words)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(text: &str) -> Vec<&str> {
        let units = units(text);
        assert_eq!(
            units
                .iter()
                .map(|unit| &text[unit.clone()])
                .collect::<String>(),
            text,
            "nothing is lost"
        );
        units.into_iter().map(|unit| text[unit].trim()).collect()
    }

    #[test]
    fn decision_units_match_ledger_vectors() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/ledger_vectors.json")).unwrap();
        let rows = vectors["Proxiima.Decisions.endsUnit"].as_array().unwrap();
        assert_eq!(rows.len(), 36);
        for row in rows {
            let before = match row["in"][0].as_str() {
                Some("sure") => "Stop!",
                None => match row["in"][0]["fullStop"][0].as_str().unwrap() {
                    "plain" => "Stop here.",
                    "innerStop" => "Around 9 a.m.",
                    "oneCharacter" => "Ask Mr X.",
                    "shortNumber" => "On the 24.",
                    "shortForm" => "Ask Dr.",
                    other => panic!("unknown word {other}"),
                },
                Some(other) => panic!("unknown mark {other}"),
            };
            let after = match row["in"][1].as_str().unwrap() {
                "noSpace" => "X",
                "nothing" => " ",
                "lowercase" => " and",
                "digit" => " 9",
                "listItem" => "\n- Close early",
                "other" => " We",
                other => panic!("unknown text {other}"),
            };
            assert_eq!(
                ends_unit(EndMark::of(before).unwrap(), TextAfter::of(after)),
                row["out"].as_bool().unwrap(),
                "{row}"
            );
        }
    }

    #[test]
    fn decision_quote_never_cuts_a_sentence_in_two() {
        for whole in [
            "Whatever happens, don't go for approx. 15 minutes.",
            "Auf keinen Fall ca. 15 Minuten.",
            "Das macht nicht Fr. Weber.",
            "Wir liefern nicht am 24. Dezember.",
            "We never open before 9 a.m. Saturdays stay closed.",
            "We will not do any of these:\n- change the slots.\n- Close early.",
            "We will not:\n\nmake it 15",
            "Please do none of these!\n1. Make it 15.\n2. Close early.",
            "Please do none of these!\n1) Make it 15.",
            "Please do none of these!\n(1) Make it 15.",
            "Please do none of these!\nA) Make it 15.\nB) Close early.",
            "Please do none of these!\n+ Make it 15.",
            "Please do none of these.\n– Make it 15.",
            "Please do none of these.\n— Make it 15.",
            "Please do none of these!\n100. Make it 15.",
            "Please do none of these!\n1: Make it 15.",
            "Please do none of these!\n· Make it 15.",
            "Please do none of these!\n‣ Make it 15.",
            "Don't make it 15.",
        ] {
            assert_eq!(cut(whole), [whole]);
        }
        assert_eq!(cut("Stop! Make it 15."), ["Stop!", "Make it 15."]);
        assert_eq!(
            cut("Not by 18:00 today. Draft a note (soon.) Then rest"),
            ["Not by 18:00 today.", "Draft a note (soon.)", "Then rest"]
        );
    }

    #[test]
    fn decision_anchor_takes_the_whole_sentence_around_it() {
        let message =
            "Don't make  it fifteen. At nine there were\nforty people outside! It was cold.";
        assert_eq!(
            around_anchor(message, "make it fifteen"),
            Ok("Don't make  it fifteen.")
        );
        assert_eq!(
            around_anchor(message, "fifteen. At nine"),
            Ok("Don't make  it fifteen. At nine there were\nforty people outside!")
        );
        assert_eq!(
            around_anchor(message, "make it 20"),
            Err(AnchorRefusal::NotFound)
        );
        assert_eq!(around_anchor(message, " \n"), Err(AnchorRefusal::NotFound));
        assert_eq!(around_anchor(message, "e"), Err(AnchorRefusal::Ambiguous));
        assert_eq!(around_anchor("aaa", "aa"), Err(AnchorRefusal::Ambiguous));
    }

    #[test]
    fn decision_words_stand_only_as_whole_units() {
        let message = "Don't make it fifteen.  Make it\n20! We open at nine";
        assert_eq!(as_whole_units(message, "Make it 20!"), Some("Make it\n20!"));
        assert_eq!(
            as_whole_units(message, "Make it 20! We open at nine"),
            Some("Make it\n20! We open at nine")
        );
        assert_eq!(as_whole_units(message, "make it fifteen."), None);
        assert_eq!(as_whole_units(message, ""), None);
    }
}
