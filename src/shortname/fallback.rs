//! Opt-in mechanical shortening of ordinary words.
//!
//! Only original, unprotected, purely ASCII-alphabetic words longer than three
//! letters qualify. Dictionary outputs, directions, numbers, identifiers,
//! short words, and other scripts are never touched. Each step removes one
//! letter and never goes below three.

use super::policy::FallbackMode;

/// Minimum letters a word keeps; also the cutoff below which a word is not eligible at all.
const FLOOR: usize = 3;

fn is_vowel(c: char) -> bool {
    matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u')
}

/// The word after one mechanical step, or `None` at the floor or when the
/// mode is off. `word` must be ASCII letters (one byte per grapheme).
pub fn next_step(word: &str, mode: FallbackMode) -> Option<(String, &'static str)> {
    if word.len() <= FLOOR || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let clip = || (word[..word.len() - 1].to_string(), "mechanical.prefix");
    match mode {
        FallbackMode::Off => None,
        FallbackMode::Prefix => Some(clip()),
        FallbackMode::InternalVowelsThenPrefix => {
            // After the first two letters and before the last one. `y` is not
            // treated as a vowel.
            let interior = 2..word.len() - 1;
            let vowel = interior
                .rev()
                .find(|&index| is_vowel(char::from(word.as_bytes()[index])));
            Some(match vowel {
                Some(index) => (
                    format!("{}{}", &word[..index], &word[index + 1..]),
                    "mechanical.vowel",
                ),
                None => clip(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(word: &str, mode: FallbackMode) -> Vec<String> {
        let mut steps = vec![word.to_string()];
        while let Some((next, _)) = next_step(steps.last().unwrap(), mode) {
            assert_eq!(next.len() + 1, steps.last().unwrap().len());
            steps.push(next);
        }
        steps
    }

    #[test]
    fn prefix_clips_one_letter_at_a_time_to_three() {
        assert_eq!(run("Cedar", FallbackMode::Prefix), ["Cedar", "Ceda", "Ced"]);
    }

    #[test]
    fn vowels_go_rightmost_first_then_the_word_is_clipped() {
        assert_eq!(
            run("Olympia", FallbackMode::InternalVowelsThenPrefix),
            ["Olympia", "Olympa", "Olymp", "Olym", "Oly"]
        );
        // The first two letters and the last letter keep their vowels.
        assert_eq!(
            run("Aurea", FallbackMode::InternalVowelsThenPrefix),
            ["Aurea", "Aura", "Aur"]
        );
    }

    #[test]
    fn short_non_ascii_and_off_are_left_alone() {
        assert_eq!(next_step("Oak", FallbackMode::Prefix), None);
        assert_eq!(next_step("Café", FallbackMode::Prefix), None);
        assert_eq!(next_step("Cedar", FallbackMode::Off), None);
    }
}
