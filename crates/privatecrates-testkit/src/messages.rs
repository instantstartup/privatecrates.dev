//! The rule every error message a person reads is held to: after what happened, what to do next.

/// Imperatives a next step holds as a word.
const NEXT_STEPS: &[&str] = &[
    "accept",
    "add",
    "ask",
    "authorise",
    "build",
    "check",
    "choose",
    "delete",
    "enable",
    "exchange",
    "fix",
    "install",
    "manage",
    "move",
    "open",
    "publish",
    "re-run",
    "remove",
    "rename",
    "renew",
    "report",
    "request",
    "run",
    "see",
    "send",
    "set",
    "sign",
    "start",
    "subscribe",
    "trigger",
    "trim",
    "try",
    "use",
    "wait",
];

/// Phrases that tell the reader no step is needed, the one next step there is.
const NO_STEP_NEEDED: &[&str] = &["nothing to do", "nothing to pay"];

/// Whether an error message names a next step after saying what happened: some clause after the first (clauses end
/// at `; ` and `. `, and a trailing ` (see …)` is one) holds one of a fixed list of imperatives as a word, or says
/// there is nothing to do. The `Err` says which part is missing.
///
/// A lint, not a proof: it finds a message with no instruction after what happened, and the reviewer still reads
/// whether the instruction is one the reader can carry out.
pub fn next_step(message: &str) -> Result<(), &'static str> {
    // A piece after ` (see ` is a pointer, a next step by itself: the split takes the word `see` with it.
    let mut clauses = message
        .split("; ")
        .flat_map(|clause| clause.split(". "))
        .flat_map(|clause| {
            clause
                .split(" (see ")
                .enumerate()
                .map(|(i, piece)| (i > 0, piece))
        })
        .skip(1)
        .peekable();
    if clauses.peek().is_none() {
        return Err(
            "it has no clause after what happened: add \"; <what to do>\" or \" (see <where>)\"",
        );
    }
    if clauses.any(|(pointer, clause)| pointer || names_a_step(clause)) {
        Ok(())
    } else {
        Err(
            "no clause after what happened says what to do: give an instruction such as \"run …\" or \"check …\"",
        )
    }
}

fn names_a_step(clause: &str) -> bool {
    let clause = clause.to_lowercase();
    NO_STEP_NEEDED.iter().any(|phrase| clause.contains(phrase))
        || clause
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
            .any(|word| NEXT_STEPS.contains(&word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_step_accepts_an_instruction_and_refuses_a_bare_fact() {
        for (message, expected) in [
            ("not found; check the name", true),
            ("the limit is 10. Trim the package", true),
            ("please try again", false),
            ("the publish request body is truncated", false),
            ("{reason}", false),
            ("it was published; there is nothing to do", true),
            ("it is free; nothing to pay", true),
            ("it failed; nothing can be done", false),
            ("listed in publish_bots; nobody acts", false),
            ("could not reach X: e", false),
            ("could not reach X: e; run the command again", true),
            ("the job failed; re-run it", true),
            ("it is a bug; report it to contact@privatecrates.dev", true),
            (
                "refused (see https://acme.privatecrates.dev/login#ci)",
                true,
            ),
            ("refused (status 500)", false),
            ("it failed; running it again", false),
        ] {
            assert_eq!(next_step(message).is_ok(), expected, "{message}");
        }
    }

    #[test]
    fn the_refusal_names_the_missing_part() {
        assert!(
            next_step("could not reach X: e")
                .unwrap_err()
                .starts_with("it has no clause after what happened")
        );
        assert!(
            next_step("could not reach X: e; it is down")
                .unwrap_err()
                .starts_with("no clause after what happened says what to do")
        );
    }
}
