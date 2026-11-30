//! The engine underneath both interfaces: how many machines answer, and what a term can carry.

mod common;

use std::sync::Arc;

use charon::prolog::KnowledgeBase;
use charon::service::{Config, Service};
use common::{Persisting, Scratch, http_server};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// Several machines, but only where several machines can agree
// ---------------------------------------------------------------------------------------------

const PURE: &str = "%! double(+X:int, -Y:int) is det.\ndouble(X, Y) :- Y is X * 2.\n";
const SELF_MODIFYING: &str = ":- dynamic(seen/1).\n\
     %! get_seen(-X:atom) is nondet.\nget_seen(X) :- seen(X).\n\
     %! note_it(+X:atom) is det.\nnote_it(X) :- assertz(seen(X)).\n";

#[test]
fn a_knowledge_base_that_cannot_change_answers_from_several_machines() {
    // A machine is a mutex, so with one of them two callers asking unrelated questions of a
    // large rule base wait for each other for no reason at all.
    let scratch = Scratch::new("pool_pure", PURE);
    let service = Service::open(
        &scratch.0,
        Config {
            interpreters: 4,
            ..Config::default()
        },
    )
    .expect("should start");

    assert_eq!(service.catalog().width(), 4);
}

#[test]
fn a_knowledge_base_that_modifies_itself_keeps_one_machine() {
    // `assertz` commits to the machine that ran it and the others never hear about it, so a pool
    // here would mean two callers disagreeing about what is true. Decided from the source rather
    // than from a flag, so it is not something anyone can switch on incorrectly.
    let scratch = Scratch::new("pool_dynamic", SELF_MODIFYING);
    let service = Service::open(
        &scratch.0,
        Config {
            interpreters: 4,
            ..Config::default()
        },
    )
    .expect("should start");

    assert_eq!(service.catalog().width(), 1);
    assert!(KnowledgeBase::load(&scratch.0).unwrap().is_self_modifying());
    assert!(
        !KnowledgeBase::load(&Scratch::new("pool_pure_probe", PURE).0)
            .unwrap()
            .is_self_modifying()
    );
}

#[test]
fn persistence_forces_a_single_machine() {
    // Even for a knowledge base that looks pure: `--persist` mirrors one machine's facts to the
    // file, and there would be no answer to which machine that should be.
    let scratch = Scratch::new("pool_persist", PURE);
    let service = Service::open(
        &scratch.0,
        Config {
            interpreters: 4,
            persist: true,
            ..Config::default()
        },
    )
    .expect("should start");

    assert_eq!(service.catalog().width(), 1);
}

#[tokio::test]
async fn a_pool_answers_the_same_thing_every_machine_would() {
    // Every machine is consulted from the same source, so which one answers must not be
    // observable. Enough concurrent calls to be sure more than one was used.
    let scratch = Scratch::new("pool_answers", PURE);
    let service = Arc::new(
        Service::open(
            &scratch.0,
            Config {
                interpreters: 4,
                ..Config::default()
            },
        )
        .expect("should start"),
    );
    let catalog = service.catalog();

    let mut calls = Vec::new();
    for value in 0..32 {
        let arguments = json!({ "X": value }).as_object().unwrap().clone();
        calls.push(Arc::clone(&service).call(
            Arc::clone(&catalog),
            "double".to_string(),
            arguments,
        ));
    }

    for (value, outcome) in futures_join(calls).await.into_iter().enumerate() {
        assert_eq!(
            outcome.expect("each call should answer").value,
            json!(value * 2)
        );
    }
}

/// Awaits every future in order. A tiny local `join_all`, so the test needs no new dependency.
async fn futures_join<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut results = Vec::with_capacity(futures.len());
    for future in futures {
        results.push(future.await);
    }
    results
}

// ---------------------------------------------------------------------------------------------
// Compound terms
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_compound_output_keeps_its_structure() {
    // Before this, every output was a scalar or a list of scalars, so a rule with something
    // structured to say had to flatten itself into parallel arguments.
    let server = http_server("api_test.pl");
    let response = server
        .get("/prescribe")
        .add_query_param("Drug", "aspirin")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!({ "functor": "dose", "args": [100, "mg"] }));
}

#[tokio::test]
async fn a_compound_argument_round_trips() {
    // The encoding an answer comes back in is the encoding an argument goes out in, so a caller
    // can hand a term straight back without translating it.
    let server = http_server("api_test.pl");
    // `describe_term` carries no verb prefix, so it is a GET — and a structured argument
    // reaches a GET through the query string, as JSON text.
    let response = server
        .get("/describe_term")
        .add_query_param("Term", r#"{"functor":"dose","args":[100,"mg"]}"#)
        .await;

    response.assert_status_ok();
    response.assert_json(&json!({ "Functor": "dose", "Arity": 2 }));
}

#[tokio::test]
async fn a_compound_argument_is_documented_as_an_object() {
    let server = http_server("api_test.pl");
    let document: Value = server.get("/openapi.json").await.json();

    let schema = &document["paths"]["/prescribe"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    // `semidet`, so the schema admits the term or null.
    let alternatives = schema["oneOf"].as_array().unwrap();
    assert!(
        alternatives
            .iter()
            .any(|alternative| alternative["properties"]["functor"]["type"] == "string"),
        "{schema}"
    );
}

#[tokio::test]
async fn a_malformed_compound_argument_is_named() {
    let server = http_server("api_test.pl");
    let response = server
        .get("/describe_term")
        .add_query_param("Term", r#"{"args":[1]}"#)
        .await;

    response.assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = response.json();
    assert_eq!(body["type"], "urn:charon:argument-invalid");
    assert_eq!(body["argument"], "Term");
}

#[tokio::test]
async fn a_persisted_compound_fact_survives_a_reload() {
    // Terms written back to the file have to be readable again, which is the whole point of
    // rendering them with `quoted(true)`.
    let persisting = Persisting::source(
        "compound_persist",
        ":- dynamic(shape/1).\n\n\
         %! get_shape(-S:compound) is nondet.\nget_shape(S) :- shape(S).\n\n\
         %! put_shape(+S:compound) is det.\nput_shape(S) :- assertz(shape(S)).\n",
    );
    let server = persisting.http();

    server
        .put("/shape")
        .json(&json!({ "S": { "functor": "circle", "args": [3] } }))
        .await
        .assert_status_ok();

    assert!(
        persisting.scratch.read().contains("shape(circle(3))"),
        "{}",
        persisting.scratch.read()
    );

    persisting
        .service
        .reload()
        .expect("the rewritten file should still load");
    server
        .get("/shape")
        .await
        .assert_json(&json!([{ "functor": "circle", "args": [3] }]));
}

// ---------------------------------------------------------------------------------------------
// Retracting clauses: the scryer revision has to get this right
// ---------------------------------------------------------------------------------------------

mod retract {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use charon::prolog::{Answer, Interpreter};
    use serde_json::{Value, json};

    const STRINGS: &str =
        ":- dynamic(s/2).\ns(\"m1\", \"x\").\ns(\"m2\", unknown).\ns(\"m3\", \"y\").\n";
    const HOLDS: &str = ":- dynamic(holds/4).\n\
        holds(ann, lead, 2022, 1.0).\n\
        holds(bob, member, 2023, 0.5).\n\
        holds(cy, lead, 2025, 0.65).\n";

    /// Consults `source` into a fresh machine and runs `goals` in order, each on a plain
    /// `std::thread` so that a goal which never returns fails the test instead of hanging it. A
    /// thread left spinning does not keep the test binary from exiting.
    fn run(source: &str, goals: &[&str]) -> Vec<Vec<Answer>> {
        let source = source.to_string();
        let goals: Vec<String> = goals.iter().map(|goal| goal.to_string()).collect();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let interpreter = Interpreter::pool(&source, 1);
            for goal in goals {
                let answers = interpreter.query(&goal).expect("the goal should not raise");
                if sender.send(answers).is_err() {
                    return;
                }
            }
        });
        let mut results = Vec::new();
        loop {
            match receiver.recv_timeout(Duration::from_secs(10)) {
                Ok(answers) => results.push(answers),
                Err(mpsc::RecvTimeoutError::Disconnected) => return results,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("goal #{} never returned", results.len() + 1)
                }
            }
        }
    }

    fn held(answers: &[Answer]) -> bool {
        !answers.is_empty()
    }

    fn bound(answers: &[Answer], variable: &str) -> Value {
        answers
            .first()
            .and_then(|answer| answer.binding(variable))
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[test]
    fn a_lookup_after_retracting_the_last_clause_answers() {
        // Before scryer `cbb0ed24` this looped forever: the dead clause stayed reachable through
        // an index on a string argument (at `295a642`, on any argument but the first).
        let results = run(
            STRINGS,
            &[
                "retract(s(\"m3\", _)).",
                "\\+ s(\"m3\", _).",
                "s(\"m3\", _).",
            ],
        );
        assert!(held(&results[0]));
        assert!(held(&results[1]));
        assert!(!held(&results[2]));
    }

    #[test]
    fn a_lookup_in_the_same_goal_as_the_retraction_answers() {
        let results = run(STRINGS, &["retract(s(\"m3\", _)), \\+ s(\"m3\", _)."]);
        assert!(held(&results[0]));
    }

    #[test]
    fn retract_removes_the_clause_it_matched_and_no_other() {
        // A later revision stopped hanging but removed `ann` here instead of `cy`.
        let results = run(
            HOLDS,
            &[
                "retract(holds(cy, _, _, _)).",
                "findall(N, holds(N, _, _, _), Names).",
                "findall(N, holds(N, lead, 2025, _), Names).",
                "findall(N, holds(N, _, _, 0.65), Names).",
            ],
        );
        assert!(held(&results[0]));
        assert_eq!(bound(&results[1], "Names"), json!(["ann", "bob"]));
        assert_eq!(bound(&results[2], "Names"), json!([]));
        assert_eq!(bound(&results[3], "Names"), json!([]));
    }

    #[test]
    fn retractall_of_the_last_clause_leaves_lookups_answering() {
        let results = run(
            HOLDS,
            &[
                "retractall(holds(cy, _, _, _)).",
                "findall(N, holds(N, lead, _, _), Names).",
            ],
        );
        assert!(held(&results[0]));
        assert_eq!(bound(&results[1], "Names"), json!(["ann"]));
    }

    #[test]
    fn retracting_an_asserted_clause_leaves_lookups_answering() {
        let results = run(
            STRINGS,
            &[
                "assertz(s(\"zz\", \"q\")).",
                "retract(s(\"zz\", _)).",
                "findall(V, s(_, V), Vs).",
                "\\+ s(_, \"q\").",
            ],
        );
        assert!(held(&results[1]));
        assert_eq!(bound(&results[2], "Vs"), json!(["x", "unknown", "y"]));
        assert!(held(&results[3]));
    }

    #[test]
    fn retracting_a_middle_clause_or_every_clause_is_exact() {
        let middle = run(
            HOLDS,
            &[
                "retract(holds(bob, _, _, _)).",
                "findall(N, holds(N, _, _, _), Names).",
                "findall(N, holds(N, member, _, _), Names).",
            ],
        );
        assert_eq!(bound(&middle[1], "Names"), json!(["ann", "cy"]));
        assert_eq!(bound(&middle[2], "Names"), json!([]));

        let every = run(
            HOLDS,
            &[
                "( retract(holds(_, _, _, _)), fail ; true ).",
                "findall(N, holds(N, lead, _, _), Names).",
                "assertz(holds(dee, lead, 2026, 0.1)).",
                "findall(N, holds(N, lead, _, _), Names).",
            ],
        );
        assert_eq!(bound(&every[1], "Names"), json!([]));
        assert_eq!(bound(&every[3], "Names"), json!(["dee"]));
    }

    #[test]
    fn retracting_the_last_clause_then_asserting_another_is_exact() {
        let results = run(
            HOLDS,
            &[
                "retract(holds(cy, _, _, _)).",
                "assertz(holds(dee, lead, 2026, 0.1)).",
                "findall(N, holds(N, lead, _, _), Names).",
                "findall(N, holds(N, _, 2025, _), Names).",
            ],
        );
        assert_eq!(bound(&results[2], "Names"), json!(["ann", "dee"]));
        assert_eq!(bound(&results[3], "Names"), json!([]));
    }
}

// ---------------------------------------------------------------------------------------------
// Quoted text: any character may sit between quotes
// ---------------------------------------------------------------------------------------------

mod quoted_text {
    use charon::prolog::{Answer, Interpreter};
    use serde_json::json;

    /// Symbols, punctuation, dashes and typographic quotes — none of them letters, which is what
    /// the grapheme lexer of scryer `6e50aa3d` checked for (`char::is_alphabetic`), so every one
    /// of them aborted the consult. 0.5.0 loaded them; `46d96012` did not; Codeberg PR #3524
    /// restored them. ISO 13211-1 lets a quoted token hold anything but its closing quote and an
    /// unescaped `\`.
    const TEXT: &str = "§ „x“ – ’ € ° ©";

    fn bound(answers: &[Answer], variable: &str) -> serde_json::Value {
        answers[0].binding(variable).cloned().expect("bound")
    }

    #[test]
    fn non_letters_in_strings_and_quoted_atoms_consult_and_read_back() {
        let source = format!("s(\"{TEXT}\").\na('{TEXT}').\nr :- \"„\" = [_].\n");
        let interpreter = Interpreter::load(&source);

        assert!(interpreter.consult_succeeded(), "the consult aborted");
        assert_eq!(
            bound(&interpreter.query("s(X).").unwrap(), "X"),
            json!(TEXT)
        );
        assert_eq!(
            bound(&interpreter.query("a(X).").unwrap(), "X"),
            json!(TEXT)
        );
        assert_eq!(interpreter.query("r.").unwrap(), vec![Answer::True]);
    }

    #[test]
    fn a_goal_scryer_cannot_parse_is_an_error_not_a_panic() {
        // `run_query` `expect`s its parse. Before this was caught, the panic crossed the blocking
        // task and every such request was reported as "the query did not finish".
        let interpreter = Interpreter::load("ok.\n");

        let error = interpreter.query("x('unterminated).").unwrap_err();
        assert!(error.is_knowledge_base_fault(), "{error:?}");
        assert!(
            error.message.contains("could not parse"),
            "{}",
            error.message
        );

        // The machine was never touched, so it keeps answering.
        assert_eq!(interpreter.query("ok.").unwrap(), vec![Answer::True]);
    }
}
