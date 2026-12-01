//! Writing runtime changes back to the source file.
//!
//! With `--persist`, every `assertz`/`retract` a request performs has to be mirrored into the
//! `.pl` file, so that restarting the server does not silently roll the knowledge base back.
//! The mapping between "a fact in the machine" and "a clause in the file" is the delicate part.
//! The source is divided into whole clauses by [`scan`] — never examined line by line, since a
//! rule-body line such as `    f(1).` reads exactly like a fact on its own — and only the facts
//! of a `dynamic` predicate are touched, by their byte spans. Rules, comments and every other
//! clause are left exactly as the author wrote them.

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

/// One clause of a source text, as [`scan`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Clause {
    /// The byte offset of the clause's first character — never whitespace or a comment.
    pub start: usize,
    /// The byte offset just past its terminating `.`.
    pub end: usize,
    /// Its text without the terminating `.`, each comment replaced by a single space. Quoted
    /// text is kept as written, so this can be handed to the term reader.
    pub code: String,
}

/// A source text divided into clauses.
#[derive(Debug, Clone, Default)]
pub(super) struct Scan {
    pub clauses: Vec<Clause>,
    /// The byte offsets just after each newline that lies between clauses — outside every
    /// clause, quoted text and block comment — i.e. the places a new line can be inserted
    /// without landing inside something else.
    pub breaks: Vec<usize>,
}

/// The characters that combine into symbol atoms such as `=..` or `:-`. A `.` following one of
/// them continues the atom rather than ending the clause.
fn is_symbol_char(character: char) -> bool {
    "+-*/\\^<>=~:.?@#&$".contains(character)
}

fn is_atom_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Divides `source` into clauses the way the term reader would: a clause ends at a `.` followed
/// by layout, a `%`, or the end of the text, unless that `.` belongs to a symbol atom such as
/// `=..`. Comments, quoted text (`'…'`, `"…"`, `` `…` ``, with `\` escapes and doubled quotes)
/// and character codes (`0'c`) are read as units, so nothing inside them is mistaken for
/// structure. Text after the last complete clause is ignored.
///
/// This is what tells a fact apart from a rule-body line that happens to look like one: a line
/// is never examined on its own, only the clause it belongs to.
pub(super) fn scan(source: &str) -> Scan {
    let characters: Vec<(usize, char)> = source.char_indices().collect();
    let at = |index: usize| characters.get(index).map(|&(_, character)| character);
    let offset = |index: usize| characters.get(index).map_or(source.len(), |&(at, _)| at);

    let mut scan = Scan::default();
    let mut start: Option<usize> = None;
    let mut code = String::new();
    // Whether the last code character belongs to a symbol atom, so a `.` right after it does
    // not end the clause. Layout and comments separate tokens, so they reset it.
    let mut after_symbol = false;
    let mut index = 0;

    while let Some(character) = at(index) {
        let next = at(index + 1);
        if character == '%' {
            while at(index).is_some_and(|character| character != '\n') {
                index += 1;
            }
            if start.is_some() {
                code.push(' ');
            }
            after_symbol = false;
            continue;
        }
        if character == '/' && next == Some('*') {
            index += 2;
            while at(index).is_some() && !(at(index) == Some('*') && at(index + 1) == Some('/')) {
                index += 1;
            }
            index = (index + 2).min(characters.len());
            if start.is_some() {
                code.push(' ');
            }
            after_symbol = false;
            continue;
        }
        if character.is_whitespace() {
            match start {
                Some(_) => code.push(character),
                None if character == '\n' => scan.breaks.push(offset(index + 1)),
                None => {}
            }
            after_symbol = false;
            index += 1;
            continue;
        }

        let begin = index;
        start.get_or_insert(offset(index));
        let starts_a_token = index == 0 || !at(index - 1).is_some_and(is_atom_char);
        if character == '.'
            && !after_symbol
            && next.is_none_or(|next| next.is_whitespace() || next == '%')
        {
            scan.clauses.push(Clause {
                start: start.take().unwrap_or_default(),
                end: offset(index + 1),
                code: std::mem::take(&mut code),
            });
            index += 1;
            continue;
        }
        if character == '0' && next == Some('\'') && starts_a_token {
            // `0'c`, `0'\n`, `0'''` and `0''`: a character code, not the start of a quoted atom.
            index += 2;
            match (at(index), at(index + 1)) {
                (Some('\\'), Some(_)) => index += 2,
                (Some('\''), Some('\'')) => index += 2,
                (Some(_), _) => index += 1,
                (None, _) => {}
            }
            after_symbol = false;
        } else if matches!(character, '\'' | '"' | '`') {
            index += 1;
            while let Some(inner) = at(index) {
                index += 1;
                if inner == '\\' {
                    index += 1;
                } else if inner == character {
                    if at(index) == Some(character) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            index = index.min(characters.len());
            after_symbol = false;
        } else {
            after_symbol = is_symbol_char(character);
            index += 1;
        }
        code.push_str(&source[offset(begin)..offset(index)]);
    }
    scan
}

/// `code` with every quoted text and character code replaced by `_`s of the same byte length,
/// and every comment by spaces. What remains can be searched for words, commas and brackets
/// without tripping over any of them, and byte offsets into it are offsets into `code`.
fn mask(code: &str) -> String {
    let characters: Vec<(usize, char)> = code.char_indices().collect();
    let at = |index: usize| characters.get(index).map(|&(_, character)| character);
    let offset = |index: usize| characters.get(index).map_or(code.len(), |&(at, _)| at);
    let mut masked = String::with_capacity(code.len());
    let mut index = 0;

    while let Some(character) = at(index) {
        let begin = index;
        let filler;
        if character == '%' {
            while at(index).is_some_and(|character| character != '\n') {
                index += 1;
            }
            filler = ' ';
        } else if character == '/' && at(index + 1) == Some('*') {
            index += 2;
            while at(index).is_some() && !(at(index) == Some('*') && at(index + 1) == Some('/')) {
                index += 1;
            }
            index = (index + 2).min(characters.len());
            filler = ' ';
        } else if character == '0'
            && at(index + 1) == Some('\'')
            && (index == 0 || !at(index - 1).is_some_and(is_atom_char))
        {
            index += 2;
            match (at(index), at(index + 1)) {
                (Some('\\'), Some(_)) | (Some('\''), Some('\'')) => index += 2,
                (Some(_), _) => index += 1,
                (None, _) => {}
            }
            filler = '_';
        } else if matches!(character, '\'' | '"' | '`') {
            index += 1;
            while let Some(inner) = at(index) {
                index += 1;
                if inner == '\\' {
                    index += 1;
                } else if inner == character {
                    if at(index) == Some(character) {
                        index += 1;
                    } else {
                        break;
                    }
                }
            }
            index = index.min(characters.len());
            filler = '_';
        } else {
            masked.push(character);
            index += 1;
            continue;
        }
        let length = offset(index) - offset(begin);
        masked.extend(std::iter::repeat_n(filler, length));
    }
    masked
}

/// Reads an atom name from the start of `text`: either unquoted (a lowercase letter followed by
/// letters, digits and `_`) or quoted, in which case it is unquoted. Returns the name and the
/// rest of `text`. `None` for anything else, including a quoted atom using an escape this does
/// not know — guessing a name would risk matching the wrong predicate.
fn read_atom(text: &str) -> Option<(String, &str)> {
    let Some(quoted) = text.strip_prefix('\'') else {
        let end = text
            .find(|character: char| !is_atom_char(character))
            .unwrap_or(text.len());
        let (name, rest) = text.split_at(end);
        return name
            .starts_with(|first: char| first.is_lowercase())
            .then(|| (name.to_string(), rest));
    };
    let mut name = String::new();
    let mut characters = quoted.char_indices();
    while let Some((index, character)) = characters.next() {
        match character {
            '\'' if quoted[index + 1..].starts_with('\'') => {
                name.push('\'');
                characters.next();
            }
            '\'' => return Some((name, &quoted[index + 1..])),
            '\\' => match characters.next()?.1 {
                escaped @ ('\\' | '\'' | '"' | '`') => name.push(escaped),
                'n' => name.push('\n'),
                't' => name.push('\t'),
                _ => return None,
            },
            '\n' => return None,
            character => name.push(character),
        }
    }
    None
}

/// If the clause `code` (as [`scan`] yields it) is a fact — a head with no body — its functor
/// and arity. The functor may be quoted; it is returned unquoted.
///
/// The arity matters, and getting it wrong loses data: matching `:- dynamic(f/1).` against every
/// clause beginning `f(` would claim a `f(a, b).` belonging to an entirely different `f/2` and
/// then delete it for not being among `f/1`'s live facts.
pub(super) fn fact_indicator(code: &str) -> Option<(String, usize)> {
    let text = code.trim();
    let (name, rest) = read_atom(text)?;
    if rest.trim().is_empty() {
        return Some((name, 0));
    }
    // Anything after the argument list — `:- Body`, an operator, a second term — makes this
    // something other than a fact.
    let masked = mask(rest.strip_prefix('(')?);
    let (arguments, tail) = split_at_closing_paren(&masked)?;
    if !tail.trim().is_empty() {
        return None;
    }
    Some((name, count_arguments(arguments)))
}

/// Whether the clause `code` is a fact of `predicate` — the only shape of dynamic clause
/// [`crate::prolog::KnowledgeBase`] adds to or removes from the source file.
pub(super) fn is_fact_of(code: &str, predicate: &DynamicPredicate) -> bool {
    fact_indicator(code)
        .is_some_and(|(name, arity)| name == predicate.name && arity == predicate.arity)
}

/// Splits masked `text` at the `)` closing a group whose `(` has already been consumed, into
/// the group's contents and whatever follows it.
fn split_at_closing_paren(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (index, character) in text.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' if depth == 0 => return Some((&text[..index], &text[index + 1..])),
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The byte ranges of masked `text` separated by its top-level commas — not the ones nested
/// inside a term, a list or braces.
fn split_top_level(text: &str) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut begin = 0;
    for (index, character) in text.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push((begin, index));
                begin = index + 1;
            }
            _ => {}
        }
    }
    parts.push((begin, text.len()));
    parts
}

/// The number of arguments in an already-delimited, masked argument list.
fn count_arguments(arguments: &str) -> usize {
    match arguments.trim().is_empty() {
        true => 0,
        false => split_top_level(arguments).len(),
    }
}

/// Removes one pair of brackets enclosing all of `code` (`open` … its matching close), using
/// `masked` — `code` masked — to find the match. `None` if `code` is not so enclosed.
fn strip_enclosing<'a>(code: &'a str, masked: &str, open: char, close: char) -> Option<&'a str> {
    let inner = masked.strip_prefix(open)?;
    let mut depth = 0usize;
    for (index, character) in inner.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            character if character == close && depth == 0 => {
                let end = index + open.len_utf8();
                return inner[index + 1..]
                    .trim()
                    .is_empty()
                    .then(|| &code[open.len_utf8()..end]);
            }
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// Finds every `:- dynamic …` directive in a knowledge base's source text and returns every
/// `name/arity` indicator it declares. Accepted: `dynamic(a/1)`, `dynamic(a/1, b/2)`,
/// `dynamic a/1, b/2`, `dynamic([a/1, b/2])`, quoted names, and any of them spread over several
/// lines. A directive inside a comment is not one.
pub(super) fn parse_dynamic_directives(source: &str) -> Vec<DynamicPredicate> {
    let mut predicates = Vec::new();
    for clause in scan(source).clauses {
        let Some(rest) = clause.code.trim().strip_prefix(":-") else {
            continue;
        };
        let Some(arguments) = rest.trim_start().strip_prefix("dynamic") else {
            continue;
        };
        if arguments.starts_with(is_atom_char) {
            continue;
        }
        let mut body = arguments.trim();
        for (open, close) in [('(', ')'), ('[', ']')] {
            if let Some(inner) = strip_enclosing(body, &mask(body), open, close) {
                body = inner.trim();
            }
        }
        let masked = mask(body);
        for (begin, end) in split_top_level(&masked) {
            if let Some(predicate) = parse_indicator(&body[begin..end], &masked[begin..end]) {
                predicates.push(predicate);
            }
        }
    }
    predicates
}

/// Reads one `name/arity` predicate indicator; `masked` is `code` masked.
fn parse_indicator(code: &str, masked: &str) -> Option<DynamicPredicate> {
    let slash = masked.rfind('/')?;
    let arity = code[slash + 1..].trim().parse().ok()?;
    let (name, rest) = read_atom(code[..slash].trim())?;
    rest.is_empty().then_some(DynamicPredicate {
        name,
        arity,
        strings: Vec::new(),
    })
}

/// The predicates (`name`, `arity`) with at least one clause whose body calls a database-changing
/// builtin directly — `assertz`, `asserta`, `retract`, `retractall` or `abolish`.
///
/// Best effort, and deliberately so: it reads the text of each clause, not its meaning. A change
/// made through a helper predicate is attributed to the helper, not to its callers. Comments and
/// quoted text are skipped, so a `retract` mentioned in either does not count.
pub(super) fn direct_writers(source: &str) -> Vec<(String, usize)> {
    const CHANGERS: [&str; 5] = ["assertz", "asserta", "retractall", "retract", "abolish"];
    let mut writers: Vec<(String, usize)> = Vec::new();
    for clause in scan(source).clauses {
        let masked = mask(&clause.code);
        let Some(neck) = masked.find(":-") else {
            continue;
        };
        if masked[..neck].trim().is_empty() {
            continue;
        }
        let body = &masked[neck + 2..];
        if !CHANGERS.iter().any(|changer| contains_word(body, changer)) {
            continue;
        }
        if let Some((name, arity)) = fact_indicator(&clause.code[..neck])
            && !writers
                .iter()
                .any(|(known, n)| *known == name && *n == arity)
        {
            writers.push((name, arity));
        }
    }
    writers
}

/// Whether `word` occurs in `text` as a whole atom rather than as part of a longer one.
fn contains_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let after = text[start + word.len()..].chars().next();
        !before.is_some_and(is_atom_char) && !after.is_some_and(is_atom_char)
    })
}

/// Asks the running `interpreter` for every fact `predicate` currently has, each rendered as
/// source text by [`DynamicPredicate::render_goal`] — the same rendering [`canonicalize`] uses
/// for the facts in the file, so the two are directly comparable.
///
/// Facts only: enumerated with `clause(Goal, true)`, not by calling the goal, so the solutions a
/// rule of the same predicate derives are not mistaken for facts and written into the file.
///
/// `None` when the machine could not answer. That is not "no facts": treating it so would delete
/// every one of them from the file.
pub(super) fn live_facts(
    interpreter: &Interpreter,
    predicate: &DynamicPredicate,
) -> Option<Vec<String>> {
    let goal = predicate.call_goal();
    let render = predicate.render_goal();
    let query = format!("catch(findall(S, (clause({goal}, true), {render}), Facts), _, fail).");

    let answers = interpreter.query(&query).ok()?;
    let Some(Value::Array(items)) = answers.first().and_then(|answer| answer.binding("Facts"))
    else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|item| item.as_str().map(restore_empty_strings))
            .collect(),
    )
}

/// Renders a raw term of source text (a fact clause of `predicate` minus its trailing `.`) the way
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

    /// Each clause's source text, from its first character through its `.`.
    fn spans(source: &str) -> Vec<&str> {
        scan(source)
            .clauses
            .iter()
            .map(|clause| &source[clause.start..clause.end])
            .collect()
    }

    fn fact(name: &str, arity: usize) -> Option<(String, usize)> {
        Some((name.to_string(), arity))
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
    fn a_directive_spread_over_lines_is_still_one() {
        // Not recognising it meant no write to `f/1` was ever saved, without a word.
        assert_eq!(
            parse_dynamic_directives(":- dynamic(\n    f/1,\n    g/2\n).\n"),
            vec![predicate("f", 1), predicate("g", 2)]
        );
    }

    #[test]
    fn the_list_form_and_quoted_names_are_directives_too() {
        assert_eq!(
            parse_dynamic_directives(":- dynamic([a/1, 'b c'/2]).\n:- dynamic(['it''s'/0]).\n"),
            vec![predicate("a", 1), predicate("b c", 2), predicate("it's", 0)]
        );
    }

    #[test]
    fn a_directive_inside_a_block_comment_is_not_one() {
        assert_eq!(
            parse_dynamic_directives("/*\n:- dynamic(f/1).\n*/\n:- dynamically(g/1).\n"),
            vec![]
        );
    }

    #[test]
    fn fact_detection() {
        let example = predicate("example", 1);
        assert!(is_fact_of("example(a)", &example));
        assert!(is_fact_of("  example(\"a\")  ", &example));
        assert!(!is_fact_of("example(X) :- foo(X)", &example));
        assert!(!is_fact_of("other(a)", &example));
        assert!(!is_fact_of("", &example));
    }

    #[test]
    fn arity_is_part_of_the_match() {
        // Arity is part of the match: `:- dynamic(f/1).` must not claim `f(a, b).` — a clause of
        // the unrelated `f/2` — and then delete it for not being one of `f/1`'s live facts.
        assert!(!is_fact_of("example(a, b)", &predicate("example", 1)));
        assert!(is_fact_of("example(a, b)", &predicate("example", 2)));
        assert!(is_fact_of("ready", &predicate("ready", 0)));
        assert!(!is_fact_of("ready", &predicate("ready", 1)));
        assert!(!is_fact_of("readymade", &predicate("ready", 0)));
    }

    #[test]
    fn commas_inside_a_term_do_not_inflate_the_arity() {
        assert_eq!(fact_indicator("f(g(a, b)) "), fact("f", 1));
        assert_eq!(fact_indicator("f([a, b], c)"), fact("f", 2));
        assert_eq!(fact_indicator("f('a, b')"), fact("f", 1));
        assert_eq!(fact_indicator(r"f('it\'s, fine')"), fact("f", 1));
        assert_eq!(fact_indicator("f('it''s, (fine')"), fact("f", 1));
        assert_eq!(fact_indicator("f(\"a, b\", c)"), fact("f", 2));
        assert_eq!(fact_indicator("f(0'), 0',)"), fact("f", 2));
        assert_eq!(fact_indicator("f(\n  a,\n  b\n)"), fact("f", 2));
    }

    #[test]
    fn a_quoted_functor_is_read_unquoted() {
        assert_eq!(fact_indicator("'f'(1)"), fact("f", 1));
        assert_eq!(fact_indicator("'my fact'(1, 2)"), fact("my fact", 2));
        assert_eq!(fact_indicator("'it''s'"), fact("it's", 0));
        assert_eq!(fact_indicator("'f'(1) :- true"), None);
        assert_eq!(fact_indicator("X = f(1)"), None);
        assert_eq!(fact_indicator("f(1), g"), None);
    }

    #[test]
    fn a_rule_body_line_is_part_of_its_rule() {
        // The bug report's case: `    f(1).` on its own reads as a fact. It is the end of `r`.
        assert_eq!(
            spans(":- dynamic(f/1).\nr :-\n    f(1).\nf(1).\n"),
            vec![":- dynamic(f/1).", "r :-\n    f(1).", "f(1)."]
        );
    }

    #[test]
    fn comments_and_quoted_text_hide_no_clauses() {
        let source = "/*\nf(9).\n*/\nf(1). % f(2).\ns('a. f(3). b').\nt(\"x. y\").\nu(0'.).\nv(0'').\nw('').\n";
        assert_eq!(
            spans(source),
            vec![
                "f(1).",
                "s('a. f(3). b').",
                "t(\"x. y\").",
                "u(0'.).",
                "v(0'').",
                "w('')."
            ]
        );
        let codes: Vec<String> = scan(source).clauses.into_iter().map(|c| c.code).collect();
        assert_eq!(codes[0], "f(1)");
    }

    #[test]
    fn a_dot_inside_a_symbol_atom_does_not_end_the_clause() {
        assert_eq!(
            spans("p(T, L) :- T =.. L.\nq(X) :- X = '.'.\nr :- X = - .\n"),
            vec!["p(T, L) :- T =.. L.", "q(X) :- X = '.'.", "r :- X = - ."]
        );
        assert_eq!(spans("f(1) /* c */.\ng."), vec!["f(1) /* c */.", "g."]);
    }

    #[test]
    fn breaks_are_only_the_newlines_between_clauses() {
        let source = "a.\nr :-\n  b.\n/*\n*/\nc. % x\n";
        let breaks = scan(source).breaks;
        let lines: Vec<&str> = breaks.iter().map(|&at| &source[at..]).collect();
        assert_eq!(
            lines,
            vec![
                "r :-\n  b.\n/*\n*/\nc. % x\n",
                "/*\n*/\nc. % x\n",
                "c. % x\n",
                ""
            ]
        );
    }

    #[test]
    fn an_unfinished_clause_at_the_end_is_ignored() {
        assert_eq!(spans("a.\nf(a"), vec!["a."]);
        assert_eq!(spans("a. 'unterminated"), vec!["a."]);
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
            again(X) :- abolish(seen/1), X = \"done.\".\n\
            'quoted head'(X) :- T =.. [seen, X], assertz(T).\n";
        assert_eq!(
            direct_writers(source),
            vec![
                ("remember".to_string(), 1),
                ("forget".to_string(), 2),
                ("clear".to_string(), 0),
                ("again".to_string(), 1),
                ("quoted head".to_string(), 1),
            ]
        );
    }

    #[test]
    fn several_clauses_on_one_line_are_several_clauses() {
        assert_eq!(spans("f(a). g(b)."), vec!["f(a).", "g(b)."]);
        assert_eq!(fact_indicator("f(a"), None);
    }
}
