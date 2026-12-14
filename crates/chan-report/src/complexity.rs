// Language-aware keyword counter.
//
// Cheap, deterministic, comparable within a language and roughly
// across closely-related languages. Not cyclomatic complexity;
// callers must treat the score as a heuristic, not a defect
// signal. Documented as such in design.md section 7.

/// Count whole ASCII words in one pass. Operators keep their
/// non-overlapping substring semantics even in a run such as &&&.
pub(crate) fn score(_language: &str, content: &str) -> u64 {
    let words = content
        .as_bytes()
        .split(|b| !b.is_ascii_alphanumeric() && *b != b'_');
    let branches = words
        .filter(|word| {
            matches!(
                *word,
                b"if"
                    | b"else"
                    | b"elsif"
                    | b"elif"
                    | b"for"
                    | b"while"
                    | b"switch"
                    | b"case"
                    | b"match"
                    | b"do"
                    | b"goto"
                    | b"continue"
                    | b"break"
                    | b"try"
                    | b"catch"
                    | b"except"
                    | b"and"
                    | b"or"
            )
        })
        .count();
    (branches + content.matches("&&").count() + content.matches("||").count()) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_branches() {
        // 2 ifs, 1 else, 1 for, 1 while, 1 &&, 1 || = 7
        let s = "if a { } else { } if b { } for x in y { } while z { } && || ";
        assert_eq!(score("Rust", s), 7);
    }

    #[test]
    fn ignores_substrings_inside_identifiers() {
        // `notify`, `forgive`, `withered` should not contribute.
        let s = "notify forgive withered";
        assert_eq!(score("Rust", s), 0);
    }

    #[test]
    fn keeps_ascii_boundaries_and_non_overlapping_operators() {
        assert_eq!(
            score("Rust", "if1 elseif _case or_ xwhile IF éifé &&& ||||"),
            4
        );
    }

    #[test]
    fn empty_content() {
        assert_eq!(score("Rust", ""), 0);
    }
}
