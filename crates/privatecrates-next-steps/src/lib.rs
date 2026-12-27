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

/// Checks an error type's messages against [`next_step`]: every name in `variants` has an example, every example not
/// in `exempt` names a next step, every exempt name is still a variant, and no example has a `source()`: its message
/// holds its cause's text, so a reader walking the chain would show that cause twice.
/// [`error_variants!`](crate::error_variants) gives `variants` and `variant`. Panics naming each variant that fails,
/// with its text.
pub fn assert_next_steps<E: std::error::Error>(
    variants: &[&str],
    variant: fn(&E) -> &'static str,
    examples: &[E],
    exempt: &[(&str, &str)],
) {
    let mut failures = Vec::new();
    for example in examples {
        if example.source().is_some() {
            failures.push(format!(
                "{}: it has a source() besides a message that holds its cause, so the cause shows twice; keep the \
                 cause in the message alone, in a field not named `source` and without #[source]",
                variant(example)
            ));
        }
    }
    let examples: Vec<_> = examples
        .iter()
        .map(|e| (variant(e), e.to_string()))
        .collect();
    for name in variants {
        if !examples.iter().any(|(example, _)| example == name) {
            failures.push(format!("{name}: no example; add one to examples()"));
        }
    }
    for (name, _) in exempt {
        if !variants.contains(name) {
            failures.push(format!(
                "{name} is exempt but is not a variant; remove it from EXEMPT"
            ));
        }
    }
    for (name, text) in &examples {
        if exempt.iter().any(|(exempt, _)| exempt == name) {
            continue;
        }
        if let Err(why) = next_step(text) {
            failures.push(format!("{name}: {why}: \"{text}\""));
        }
    }
    assert!(
        failures.is_empty(),
        "these errors do not say what to do next:\n{}",
        failures.join("\n")
    );
}

/// Defines `VARIANTS`, the names of an error enum's variants, and `fn variant(&Enum) -> &'static str`, by a match with
/// no wildcard arm: a new variant does not compile until it is named here, and [`assert_next_steps`] then wants an
/// example of it.
///
/// ```ignore
/// privatecrates_next_steps::error_variants!(Error; Declined, Refused);
/// ```
#[macro_export]
macro_rules! error_variants {
    ($enum:ident; $($variant:ident),+ $(,)?) => {
        const VARIANTS: &[&str] = &[$(stringify!($variant)),+];

        fn variant(error: &$enum) -> &'static str {
            match error {
                $($enum::$variant { .. } => stringify!($variant),)+
            }
        }
    };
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

    #[derive(Debug)]
    enum Sample {
        Told { caused: bool },
        Untold(&'static str),
    }

    const TOLD: Sample = Sample::Told { caused: false };

    static CAUSE: std::fmt::Error = std::fmt::Error;

    impl std::fmt::Display for Sample {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Sample::Told { .. } => f.write_str("it failed; run it again"),
                Sample::Untold(text) => f.write_str(text),
            }
        }
    }

    impl std::error::Error for Sample {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Sample::Told { caused: true } => Some(&CAUSE),
                _ => None,
            }
        }
    }

    crate::error_variants!(Sample; Told, Untold);

    fn checked(examples: Vec<Sample>, exempt: &[(&str, &str)]) -> Result<(), String> {
        std::panic::catch_unwind(|| assert_next_steps(VARIANTS, variant, &examples, exempt))
            .map_err(|panic| panic.downcast_ref::<String>().cloned().unwrap_or_default())
    }

    #[test]
    fn every_variant_needs_an_example_with_a_next_step() {
        assert_eq!(
            checked(vec![TOLD, Sample::Untold("it failed; check it")], &[]),
            Ok(())
        );
        let missing = checked(vec![TOLD], &[]).unwrap_err();
        assert!(missing.contains("Untold: no example"), "{missing}");
        let untold = checked(vec![TOLD, Sample::Untold("it failed")], &[]).unwrap_err();
        assert!(untold.contains("Untold: it has no clause"), "{untold}");
        assert!(untold.contains("\"it failed\""), "{untold}");
        assert_eq!(
            checked(
                vec![TOLD, Sample::Untold("it failed")],
                &[("Untold", "its text comes from elsewhere")]
            ),
            Ok(())
        );
        let stale = checked(vec![TOLD, Sample::Untold("x; see y")], &[("Gone", "")]).unwrap_err();
        assert!(
            stale.contains("Gone is exempt but is not a variant"),
            "{stale}"
        );
    }

    #[test]
    fn an_error_whose_message_holds_its_cause_has_no_source() {
        let caused = checked(
            vec![
                Sample::Told { caused: true },
                Sample::Untold("it failed; check it"),
            ],
            &[],
        )
        .unwrap_err();
        assert!(caused.contains("Told: it has a source()"), "{caused}");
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
