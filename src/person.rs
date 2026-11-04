//! Telling apart the people named on bookings.
//!
//! Vendors write the same traveller many ways: `Ada Example` on a
//! hotel, `EXAMPLE ADA` on an airline ticket, `ms Ada Example`
//! on booking.com. Two names are taken as the same person when they
//! hold the same words once case, order and a title are set aside. An
//! email address is compared whole, ignoring case. Names themselves
//! are never rewritten: a person is listed by one of the spellings the
//! bookings used.
//!
//! TODO: Consider the human_name crate (`Name::consistent_with`) as a
//! second check, for initials and middle names this rule doesn't
//! match. It reads `EXAMPLE ADA` as given name first and errs towards
//! false positives, so the word match above should stay.

/// Titles vendors put in front of a name. Compared without a trailing
/// full stop and ignoring case.
const TITLES: &[&str] = &[
    "mr", "mrs", "ms", "miss", "mx", "dr", "mstr", "master", "dhr", "mevr", "herr", "frau", "mme",
    "mlle",
];

fn is_title(word: &str) -> bool {
    let bare = word.trim_end_matches('.').to_lowercase();
    TITLES.contains(&bare.as_str())
}

fn all_words(name: &str) -> Vec<&str> {
    name.split(|c: char| c.is_whitespace() || c == ',' || c == '/')
        .filter(|w| !w.is_empty())
        .collect()
}

/// A name's words without its title: one in front (`ms Ada
/// Example`), or at the end of an airline's `EXAMPLE/ADA MS`. A
/// two-word name keeps both, so a surname that spells a title stays.
fn name_words(name: &str) -> Vec<&str> {
    let mut words = all_words(name);
    if words.len() > 1 && is_title(words[0]) {
        words.remove(0);
    }
    if words.len() > 2 && words.last().is_some_and(|w| is_title(w)) {
        words.pop();
    }
    words
}

/// What two spellings of one person have in common: an address
/// lowercased, or a name's words lowercased and sorted, its title
/// dropped.
pub fn key(name: &str) -> String {
    let name = name.trim();
    if name.contains('@') {
        return name.to_lowercase();
    }
    let mut parts: Vec<String> = name_words(name).iter().map(|w| w.to_lowercase()).collect();
    parts.sort();
    parts.join(" ")
}

/// Whether two names on bookings are the same person.
pub fn same_person(a: &str, b: &str) -> bool {
    let k = key(a);
    !k.is_empty() && k == key(b)
}

/// Whether every letter in `name` is a capital.
fn shouting(name: &str) -> bool {
    let mut letters = name.chars().filter(|c| c.is_alphabetic()).peekable();
    letters.peek().is_some() && letters.all(char::is_uppercase)
}

/// How well a spelling reads, lower being better: one in capitals
/// reads worse than one that isn't, and one with a title worse than
/// one without.
fn rank(name: &str) -> (bool, bool) {
    let has_title = name_words(name).len() < all_words(name).len();
    (shouting(name), has_title)
}

/// The distinct people among `names`, in order of first appearance.
///
/// Each person is listed by one of the spellings the bookings used,
/// unchanged: the best-reading one by [`rank`], else the first seen.
pub fn distinct<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut people: Vec<(String, &'a str)> = Vec::new();
    for name in names {
        let name = name.trim();
        let k = key(name);
        if k.is_empty() {
            continue;
        }
        match people.iter_mut().find(|(seen, _)| *seen == k) {
            Some((_, best)) if rank(name) < rank(best) => *best = name,
            Some(_) => {}
            None => people.push((k, name)),
        }
    }
    people
        .into_iter()
        .map(|(_, name)| name.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_of_one_person_share_a_key() {
        assert_eq!(key("Ada Example"), key("EXAMPLE ADA"));
        assert_eq!(key("Ada Example"), key("ms Ada Example"));
        assert_eq!(key("Ada Example"), key("Example, Ada"));
        assert_eq!(key("Ada Example"), key("EXAMPLE/ADA MS"));
        assert_ne!(key("Ada Example"), key("Ada Sample"));
    }

    #[test]
    fn a_title_is_dropped_from_either_end() {
        assert_eq!(key("Mr. Sam Traveller"), key("Sam Traveller"));
        assert_eq!(key("TRAVELLER/SAM MR"), key("Sam Traveller"));
        // A two-word name keeps both words, even one that spells a title.
        assert_ne!(key("Anna Dr"), key("Anna"));
    }

    #[test]
    fn addresses_compare_whole() {
        assert!(same_person(
            "TRAVELLER@EXAMPLE.COM",
            "traveller@example.com"
        ));
        assert!(!same_person("traveller@example.com", "Traveller"));
    }

    #[test]
    fn distinct_lists_each_person_once_as_a_booking_spelled_them() {
        assert_eq!(
            distinct(["EXAMPLE ADA", "ms Ada Example", "Ada Example", "JOHN SMITH"]),
            vec!["Ada Example".to_string(), "JOHN SMITH".to_string()]
        );
    }

    #[test]
    fn a_name_seen_once_is_left_as_written() {
        assert_eq!(
            distinct(["ms Ada Example", "BOB SAMPLE"]),
            vec!["ms Ada Example".to_string(), "BOB SAMPLE".to_string()]
        );
    }
}
