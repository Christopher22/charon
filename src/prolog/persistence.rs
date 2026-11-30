//! Writing runtime changes back to the source file.
//!
//! With `--persist`, every `assertz`/`retract` a request performs has to be mirrored into the
//! `.pl` file, so that restarting the server does not silently roll the knowledge base back.
//! The mapping between "a fact in the machine" and "a line in the file" is the delicate part,
//! and it is deliberately narrow: only single-line ground facts of a `dynamic` predicate are
//! recognised. Anything else — a rule, a fact spanning two lines, a clause with a trailing
//! comment — is left exactly as the author wrote it.

use regex::Regex;
use serde_json::Value;

use super::Interpreter;
use super::term::quote_atom;

/// A predicate declared `dynamic` in a knowledge base's source (`:- dynamic(name/arity).`),
/// i.e. one whose facts can change at runtime and is a candidate for being written back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicPredicate {
    pub name: String,
    pub arity: usize,
    /// The argument positions its PlDoc line declares `string`. In scryer `""` *is* `[]`, so a
    /// fact holding an empty string would otherwise be written back as `[]`; at these positions
    /// it is written as `""`.
    pub strings: Vec<usize>,
}

impl DynamicPredicate {
    /// A callable goal for this predicate applied to fresh variables `V0`..`V{arity-1}`, e.g.
    /// `example(V0)`. Reused verbatim within a single query so repeated occurrences of the same
    /// variable name refer to the same binding.
    fn call_goal(&self) -> String {
        let name = quote_atom(&self.name);
        if self.arity == 0 {
            return name;
        }
        let variables: Vec<String> = (0..self.arity).map(|index| format!("V{index}")).collect();
        format!("{name}({})", variables.join(","))
    }

    /// Goals that render the fact bound to [`Self::call_goal`]'s variables as source text in `S`:
    /// quoted, `double_quotes(true)`, and with `""` rather than `[]` at a `string` position.
    ///
    /// Shared by [`live_facts`] and [`canonicalize`], so a fact in the machine and the same fact
    /// in the file always render identically.
    fn render_goal(&self) -> String {
        let name = quote_atom(&self.name);
        let rendered = match self.arity {
            0 => name,
            arity => {
                let arguments: Vec<String> = (0..arity)
                    .map(|index| match self.strings.contains(&index) {
                        true => format!("W{index}"),
                        false => format!("V{index}"),
                    })
                    .collect();
                format!("{name}({})", arguments.join(","))
            }
        };
        let empties: String = self
            .strings
            .iter()
            .map(|index| {
                format!("( V{index} == [] -> W{index} = {EMPTY_STRING} ; W{index} = V{index} ), ")
            })
            .collect();
        format!(
            "{empties}charsio:write_term_to_chars({rendered}, [quoted(true), double_quotes(true)], S)"
        )
    }
}

/// Stands in for an empty string while a fact is rendered, and is replaced by `""` afterwards:
/// `write_term` has no way to print `[]` as `""` at one argument and not at another.
const EMPTY_STRING: &str = "'$charon_empty_string'";

fn restore_empty_strings(rendered: &str) -> String {
    rendered.replace(EMPTY_STRING, "\"\"")
}

/// Scans a knowledge base's source text for `:- dynamic(...).` directives (also accepting the
/// unparenthesised `:- dynamic name/arity.` form, and comma-separated lists of indicators in
/// either form) and returns every `name/arity` indicator they declare. Only single-line
/// directives are recognised.
pub(super) fn parse_dynamic_directives(source: &str) -> Vec<DynamicPredicate> {
    let directive = Regex::new(r"^\s*:-\s*dynamic\b\s*(.*)\.\s*$").expect("static pattern");
    let indicator = Regex::new(r"^([a-z][a-zA-Z0-9_]*)\s*/\s*(\d+)$").expect("static pattern");

    let mut predicates = Vec::new();
    for line in source.lines() {
        let Some(captured) = directive.captures(line) else {
            continue;
        };
        let body = captured[1].trim();
        let body = body
            .strip_prefix('(')
            .and_then(|inner| inner.strip_suffix(')'))
            .unwrap_or(body);

        for part in body.split(',') {
            if let Some(captured) = indicator.captures(part.trim())
                && let Ok(arity) = captured[2].parse()
            {
                predicates.push(DynamicPredicate {
                    name: captured[1].to_string(),
                    arity,
                    strings: Vec::new(),
                });
            }
        }
    }
    predicates
}

/// If `line` holds exactly one ground fact clause, its functor and arity.
///
/// The arity matters, and getting it wrong loses data: matching `:- dynamic(f/1).` against every
/// line beginning `f(` would claim a `f(a, b).` belonging to an entirely different `f/2` and then
/// delete it for not being among `f/1`'s live facts.
pub(super) fn fact_line_indicator(line: &str) -> Option<(&str, usize)> {
    let text = line.trim().strip_suffix('.')?.trim_end();

    // An unquoted-atom functor only. A quoted one would need the term reader to settle where it
    // ends, and a dynamic predicate whose name needs quoting is rare enough not to guess at.
    let name_end = text
        .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(name_end);
    if !name.starts_with(|first: char| first.is_ascii_lowercase()) {
        return None;
    }
    if rest.is_empty() {
        return Some((name, 0));
    }

    // Everything after the argument list — `:- Body`, a trailing comment, a second clause — puts
    // this line outside what can be rewritten safely.
    let (arguments, tail) = split_at_closing_paren(rest.strip_prefix('(')?)?;
    if !tail.trim().is_empty() {
        return None;
    }
    Some((name, count_arguments(arguments)))
}

/// Whether `line` is a ground fact clause of `predicate` — the only shape of dynamic clause
/// [`crate::prolog::KnowledgeBase`] knows how to add to or remove from the source file.
pub(super) fn is_fact_line(line: &str, predicate: &DynamicPredicate) -> bool {
    fact_line_indicator(line) == Some((predicate.name.as_str(), predicate.arity))
}

/// Splits `text` at the `)` closing a group whose `(` has already been consumed, into the group's
/// contents and whatever follows it. Quoted text is skipped, so a `)` inside `'a)b'` does not
/// end the group.
fn split_at_closing_paren(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for (index, character) in text.char_indices() {
        if let Some(open_quote) = quote {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                character if character == open_quote => quote = None,
                _ => {}
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' => depth += 1,
            ')' if depth == 0 => return Some((&text[..index], &text[index + 1..])),
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The number of arguments in an already-delimited argument list, counting only the commas that
/// separate them rather than the ones nested inside a term or a quoted atom.
fn count_arguments(arguments: &str) -> usize {
    if arguments.trim().is_empty() {
        return 0;
    }
    let mut count = 1;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for character in arguments.chars() {
        if let Some(open_quote) = quote {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                character if character == open_quote => quote = None,
                _ => {}
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

/// The predicates (`name`, `arity`) with at least one clause whose body calls a database-changing
/// builtin directly — `assertz`, `asserta`, `retract`, `retractall` or `abolish`.
///
/// Best effort, and deliberately so: it reads the text of each clause, not its meaning. A change
/// made through a helper predicate is attributed to the helper, not to its callers. Comments and
/// quoted text are skipped, so a `retract` mentioned in either does not count. A clause head
/// whose functor needs quoting is not recognised.
pub(super) fn direct_writers(source: &str) -> Vec<(String, usize)> {
    const CHANGERS: [&str; 5] = ["assertz", "asserta", "retractall", "retract", "abolish"];
    let mut writers: Vec<(String, usize)> = Vec::new();
    for clause in clauses(source) {
        let Some((head, body)) = split_neck(&clause) else {
            continue;
        };
        let calls_a_changer = CHANGERS.iter().any(|changer| contains_word(body, changer));
        if !calls_a_changer {
            continue;
        }
        if let Some((name, arity)) = fact_line_indicator(&format!("{}.", head.trim()))
            && !writers
                .iter()
                .any(|(known, n)| known == name && *n == arity)
        {
            writers.push((name.to_string(), arity));
        }
    }
    writers
}

/// Splits `source` into clause texts, each without its terminating `.`, with comments removed
/// and the contents of quoted text blanked out (the quotes themselves are kept), so that what
/// remains can be searched for words and structure without tripping over either.
fn clauses(source: &str) -> Vec<String> {
    let characters: Vec<char> = source.chars().collect();
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let next = characters.get(index + 1).copied();
        match character {
            '%' => {
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            '/' if next == Some('*') => {
                index += 2;
                while index < characters.len()
                    && !(characters[index] == '*' && characters.get(index + 1) == Some(&'/'))
                {
                    index += 1;
                }
                index += 2;
                continue;
            }
            // `0'c` is a character code, not the start of a quoted atom.
            '0' if next == Some('\'') => {
                current.push_str("0'_");
                index += 3;
                continue;
            }
            '\'' | '"' | '`' => {
                current.push(character);
                index += 1;
                let mut escaped = false;
                while index < characters.len() {
                    let inner = characters[index];
                    index += 1;
                    match inner {
                        _ if escaped => escaped = false,
                        '\\' => escaped = true,
                        // A doubled quote is an escaped quote, not the end.
                        _ if inner == character && characters.get(index) == Some(&character) => {
                            index += 1;
                        }
                        _ if inner == character => break,
                        _ => {}
                    }
                }
                current.push(character);
                continue;
            }
            '.' if next.is_none_or(|next| next.is_whitespace() || next == '%') => {
                clauses.push(std::mem::take(&mut current));
                index += 1;
                continue;
            }
            _ => current.push(character),
        }
        index += 1;
    }
    clauses
}

/// A rule's head and body, split at its `:-`. `None` for a fact or a directive.
fn split_neck(clause: &str) -> Option<(&str, &str)> {
    let (head, body) = clause.split_once(":-")?;
    (!head.trim().is_empty()).then_some((head, body))
}

/// Whether `word` occurs in `text` as a whole atom rather than as part of a longer one.
fn contains_word(text: &str, word: &str) -> bool {
    let is_atom_character = |character: char| character.is_alphanumeric() || character == '_';
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_atom_character) && !after.is_some_and(is_atom_character)
    })
}

/// Asks the running `interpreter` for every fact currently satisfying `predicate`, each rendered
/// as source text by [`DynamicPredicate::render_goal`] — the same rendering [`canonicalize`] uses
/// for existing source lines, so the two are directly comparable.
pub(super) fn live_facts(interpreter: &Interpreter, predicate: &DynamicPredicate) -> Vec<String> {
    let goal = predicate.call_goal();
    let render = predicate.render_goal();
    let query = format!("findall(S, ({goal}, {render}), Facts).");

    let Ok(answers) = interpreter.query(&query) else {
        return Vec::new();
    };
    let Some(Value::Array(items)) = answers.first().and_then(|answer| answer.binding("Facts"))
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_str().map(restore_empty_strings))
        .collect()
}

/// Renders a raw term of source text (a fact line of `predicate` minus its trailing `.`) the way
/// [`live_facts`] renders currently-true facts, so the two can be compared by string equality
/// regardless of how the original source spelled it. `None` if `term_text` is not parseable
/// Prolog, or not a fact of `predicate`.
pub(super) fn canonicalize(
    interpreter: &Interpreter,
    predicate: &DynamicPredicate,
    term_text: &str,
) -> Option<String> {
    let goal = predicate.call_goal();
    let render = predicate.render_goal();
    let query = format!("{goal} = ({term_text}), {render}.");
    let answers = interpreter.query(&query).ok()?;
    answers
        .first()
        .and_then(|answer| answer.binding("S"))
        .and_then(Value::as_str)
        .map(restore_empty_strings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn predicate(name: &str, arity: usize) -> DynamicPredicate {
        DynamicPredicate {
            name: name.to_string(),
            arity,
            strings: Vec::new(),
        }
    }

    #[test]
    fn parses_parenthesized_single_directive() {
        assert_eq!(
            parse_dynamic_directives(":- dynamic(role/1).\n"),
            vec![predicate("role", 1)]
        );
    }

    #[test]
    fn parses_parenthesized_list() {
        assert_eq!(
            parse_dynamic_directives(":- dynamic(a/1, b/2).\n"),
            vec![predicate("a", 1), predicate("b", 2)]
        );
    }

    #[test]
    fn parses_unparenthesized_form() {
        assert_eq!(
            parse_dynamic_directives(":- dynamic a/1, b/2.\n"),
            vec![predicate("a", 1), predicate("b", 2)]
        );
    }

    #[test]
    fn parses_zero_arity_and_ignores_malformed_indicators() {
        assert_eq!(
            parse_dynamic_directives(":- dynamic(ready/0, Bad/1, also/2).\n"),
            vec![predicate("ready", 0), predicate("also", 2)]
        );
    }

    #[test]
    fn ignores_non_directive_lines() {
        assert_eq!(
            parse_dynamic_directives("example(a).\n% :- dynamic(role/1).\n"),
            vec![]
        );
    }

    #[test]
    fn fact_line_detection() {
        let example = predicate("example", 1);
        assert!(is_fact_line("example(a).", &example));
        assert!(is_fact_line("  example(\"a\").  ", &example));
        assert!(!is_fact_line("example(X) :- foo(X).", &example));
        assert!(!is_fact_line("other(a).", &example));
        assert!(!is_fact_line("% example(a).", &example));
        assert!(!is_fact_line("", &example));
    }

    #[test]
    fn arity_is_part_of_the_match() {
        // Arity is part of the match: `:- dynamic(f/1).` must not claim `f(a, b).` — a clause of
        // the unrelated `f/2` — and then delete it for not being one of `f/1`'s live facts.
        assert!(!is_fact_line("example(a, b).", &predicate("example", 1)));
        assert!(is_fact_line("example(a, b).", &predicate("example", 2)));
        assert!(is_fact_line("ready.", &predicate("ready", 0)));
        assert!(!is_fact_line("ready.", &predicate("ready", 1)));
        assert!(!is_fact_line("readymade.", &predicate("ready", 0)));
    }

    #[test]
    fn commas_inside_a_term_do_not_inflate_the_arity() {
        assert_eq!(fact_line_indicator("f(g(a, b)) ."), Some(("f", 1)));
        assert_eq!(fact_line_indicator("f([a, b], c)."), Some(("f", 2)));
        assert_eq!(fact_line_indicator("f('a, b')."), Some(("f", 1)));
        assert_eq!(fact_line_indicator(r"f('it\'s, fine')."), Some(("f", 1)));
        assert_eq!(fact_line_indicator("f(\"a, b\", c)."), Some(("f", 2)));
    }

    #[test]
    fn direct_writers_are_the_rules_that_call_a_changer_in_their_body() {
        let source = "\
            :- dynamic(seen/1).\n\
            % remember(X) :- assertz(seen(X)).\n\
            remember(X) :-\n    assertz(seen(X)).\n\
            forget(X, Y) :- retract(seen(X)), Y = 0'., true.\n\
            clear :- retractall(seen(_)).\n\
            quoted(X) :- X = 'assertz(seen(x))'.\n\
            commented(X) :- /* retract(seen(X)) */ seen(X).\n\
            longer(X) :- my_assertz_helper(X).\n\
            helper_caller(X) :- remember(X).\n\
            fact_mentioning(assertz).\n\
            :- initialization(assertz(seen(boot))).\n\
            again(X) :- seen(X), asserta(seen(X)).\n\
            again(X) :- abolish(seen/1), X = \"done.\".\n";
        assert_eq!(
            direct_writers(source),
            vec![
                ("remember".to_string(), 1),
                ("forget".to_string(), 2),
                ("clear".to_string(), 0),
                ("again".to_string(), 1),
            ]
        );
    }

    #[test]
    fn a_line_carrying_more_than_one_clause_is_not_rewritable() {
        // Two facts on one line, or a fact plus a comment, cannot be edited line-by-line
        // without risking the part that was not meant to change.
        assert_eq!(fact_line_indicator("f(a). g(b)."), None);
        assert_eq!(fact_line_indicator("f(a). % a note"), None);
        assert_eq!(fact_line_indicator("f(a"), None);
    }
}
