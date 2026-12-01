//! One test per defect found while evaluating Charon against real knowledge bases.
//!
//! Each test is named for the behaviour it pins and documents the failure it prevents, so a
//! regression reports *which* known bug came back rather than just that something broke.

mod common;

use std::fs;

use axum::http::StatusCode;
use charon::prolog::KnowledgeBase;
use charon::service::{CatalogError, Config, Service, StartupError};
use common::{Persisting, Scratch, fixture, http_server};
use serde_json::{Value, json};

const GREETING: &str = "%! greeting(-Text:atom) is det.\n%\n%   A greeting.\n%\n%   @arg Text The greeting.\ngreeting(hello).\n";

// ---------------------------------------------------------------------------------------------
// D1 — a failed consult must not look like a successful one.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_broken_clause_fails_startup_rather_than_binding_a_port() {
    // `broken.pl` contains one clause whose arithmetic cannot be evaluated. That aborts scryer's
    // whole consult, so even `healthy/1` — a plain fact declared above it — is left undefined.
    // Charon used to start and bind regardless, then answer every request with an existence
    // error; startup must fail instead.
    let error = Service::open(fixture("broken.pl"), Config::default())
        .expect_err("a knowledge base whose consult failed must not start");

    assert!(
        matches!(
            error,
            StartupError::Catalog(CatalogError::ConsultFailed)
                | StartupError::Catalog(CatalogError::PredicatesMissing(_))
        ),
        "expected a load failure, got {error:?}"
    );
    assert!(
        error.to_string().contains("did not load completely"),
        "{error}"
    );
}

#[test]
fn a_broken_clause_is_caught_even_where_probing_the_predicates_cannot_see_it() {
    // The blind spot behind the sentinel: the bad clause belongs to `colour/1`, which already has
    // a good clause, so `current_predicate(colour/1)` answers true and every per-predicate probe
    // passes. Found by editing a served knowledge base and reloading it — the server accepted the
    // edit and then answered `existence_error` to everything.
    let scratch = Scratch::new(
        "blind_spot",
        "%! colour(-C:atom) is multi.\ncolour(red).\ncolour(X) :- X is bogus + 1.\n",
    );

    let error = Service::open(&scratch.0, Config::default())
        .expect_err("an aborted consult must not start, however it aborted");
    assert!(
        matches!(error, StartupError::Catalog(CatalogError::ConsultFailed)),
        "got {error:?}"
    );
}

#[test]
fn a_reload_that_cannot_compile_leaves_the_previous_version_serving() {
    // The promise `SIGHUP` reloading depends on: a half-saved file must be an inconvenience, not
    // an outage.
    let scratch = Scratch::new("reload_broken", GREETING);
    let service = Service::open(&scratch.0, Config::default()).expect("should start");

    scratch.rewrite(&format!("{GREETING}broken(X) :- X is bogus + 1.\n"));
    assert!(service.reload().is_err());

    // Still answering, and still from the version that compiled.
    assert!(service.catalog().find("greeting").is_some());
}

#[test]
fn healthy_knowledge_base_starts() {
    // The counterpart to the test above: the probe must not produce false positives, or every
    // knowledge base would fail to start.
    assert!(Service::open(fixture("api_test.pl"), Config::default()).is_ok());
}

// ---------------------------------------------------------------------------------------------
// D2 — an exception must not poison the interpreter.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn exception_does_not_poison_later_requests() {
    let server = http_server("api_test.pl");

    // Healthy before.
    server.get("/ready").await.assert_status_ok();

    let raised = server.get("/raises").add_query_param("X", "1").await;
    // A term the knowledge base threw on purpose is about this request, not a defect in the
    // file, so it is a 422 rather than a 500.
    raised.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        raised.json::<Value>()["detail"]
            .as_str()
            .unwrap()
            .contains("deliberate_test_error"),
        "the exception should be reported"
    );

    // Healthy after. Before the `catch/3` wrapper, every subsequent request — including ones
    // against completely unrelated predicates — kept returning that same stale exception.
    let after = server.get("/ready").await;
    after.assert_status_ok();
    after.assert_json(&json!(true));

    let length = server
        .get("/list_length")
        .add_query_param("List", "[1,2,3]")
        .await;
    length.assert_status_ok();
    length.assert_json(&json!(3));
}

#[tokio::test]
async fn repeated_exceptions_stay_contained() {
    let server = http_server("api_test.pl");

    for _ in 0..5 {
        server
            .get("/raises")
            .add_query_param("X", "1")
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        server.get("/ready").await.assert_status_ok();
    }
}

#[tokio::test]
async fn prolog_errors_are_rendered_in_prolog_syntax() {
    let server = http_server("api_test.pl");

    let response = server.get("/raises").add_query_param("X", "1").await;
    let message = response.json::<Value>()["detail"]
        .as_str()
        .unwrap()
        .to_string();

    // Not the nested `{"functor": …, "args": […]}` encoding, which was unreadable by the time
    // an error term nested three deep.
    assert_eq!(message, "deliberate_test_error");
    assert!(!message.contains("functor"), "got {message}");
}

// ---------------------------------------------------------------------------------------------
// D3 — no trailing `false` in non-deterministic responses.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_nondet_predicate_with_one_solution_has_no_false_terminator() {
    let server = http_server("api_test.pl");

    // `pim_hits` leaves a choicepoint that ultimately fails, so scryer emits a final `False`
    // leaf answer. Counting that as a solution turned a single hit into `[{...}, false]`.
    let response = server
        .get("/pim_hits")
        .add_query_param("Drugs", "[\"diazepam\"]")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!([{ "Drug": "diazepam", "Reason": "sedation" }]));
}

#[tokio::test]
async fn a_nondet_predicate_with_several_solutions_lists_only_them() {
    let server = http_server("api_test.pl");

    let response = server
        .get("/pim_hits")
        .add_query_param("Drugs", "[\"diazepam\",\"digoxin\"]")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!([
        { "Drug": "diazepam", "Reason": "sedation" },
        { "Drug": "digoxin", "Reason": "toxicity" },
    ]));
}

#[tokio::test]
async fn a_failing_nondet_query_returns_an_empty_array() {
    let server = http_server("api_test.pl");

    let response = server
        .get("/pim_hits")
        .add_query_param("Drugs", "[\"aspirin\"]")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!([]));
}

// ---------------------------------------------------------------------------------------------
// D4 — response key order follows the mode line, not a hash.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn response_key_order_is_stable_and_follows_declaration_order() {
    let server = http_server("api_test.pl");

    // Iterating a `HashMap` used to randomise this per process, which defeats byte-comparison
    // of responses and any claim that the same question gives the same answer.
    //
    // `ordered_outputs` declares Zeta before Alpha, so this distinguishes a genuinely
    // declaration-ordered response from one that merely comes out alphabetically.
    for _ in 0..5 {
        let response = server
            .get("/ordered_outputs")
            .add_query_param("X", "7")
            .await;
        assert_eq!(response.text(), r#"{"Zeta":7,"Alpha":7}"#);
    }
}

#[tokio::test]
async fn openapi_property_and_parameter_order_is_stable() {
    let server = http_server("api_test.pl");

    let first = server.get("/openapi.json").await.text();
    let second = server.get("/openapi.json").await.text();
    assert_eq!(first, second);

    let zeta = first.find("\"Zeta\"").expect("Zeta is documented");
    let alpha = first.find("\"Alpha\"").expect("Alpha is documented");
    assert!(
        zeta < alpha,
        "schema properties should follow the mode line"
    );
}

// ---------------------------------------------------------------------------------------------
// D5 — one JSON string, one Prolog term, whatever carried it.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn list_of_atoms_unifies_with_plain_atom_facts() {
    let server = http_server("api_test.pl");

    // The `key(Name, Key) :- atom(Name), !, atom_chars(Name, Key).` workaround existed because
    // a string inside a list arrived as a character list while the same string as a scalar
    // arrived as an atom. `list(atom)` now says which is meant.
    let response = server
        .get("/pim_hits")
        .add_query_param("Drugs", "[\"digoxin\"]")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!([{ "Drug": "digoxin", "Reason": "toxicity" }]));
}

#[tokio::test]
async fn scalar_atom_matches_the_same_facts_as_a_list_element() {
    // Asserting needs a writable server: `put_fruit` changes the knowledge base, so a read-only
    // process withholds it entirely.
    let writable = common::writable_http("regress_scalar_atom");
    let server = &*writable;

    server
        .put("/fruit")
        .add_query_param("Fruit", "cherry")
        .await
        .assert_status_ok();

    let body: Value = server.get("/fruit").await.json();
    assert!(
        body.as_array().unwrap().contains(&json!("cherry")),
        "asserted atom should be readable back, got {body}"
    );
}

#[tokio::test]
async fn string_arguments_are_character_lists_not_atoms() {
    let server = http_server("api_test.pl");

    let response = server
        .get("/text_length")
        .add_query_param("Text", "hello")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!(5));
}

#[tokio::test]
async fn typed_list_elements_stay_numeric() {
    let server = http_server("api_test.pl");

    let response = server
        .get("/sum_all")
        .add_query_param("Values", "[1,2,3,4]")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!(10));
}

// ---------------------------------------------------------------------------------------------
// D6 — an argument cannot break out of the goal it is interpolated into.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_argument_that_closes_its_own_quote_is_escaped_not_executed() {
    let server = http_server("api_test.pl");

    // Generated goals are Prolog *source*, so an unescaped quote in an argument ends the term
    // and whatever follows is read as more Prolog.
    let hostile = "x'), assertz(fruit(pwned)), echo_atom('y";
    let response = server
        .get("/echo_atom")
        .add_query_param("Name", hostile)
        .await;

    response.assert_status_ok();
    response.assert_json(&json!(hostile));

    // Nothing was executed on the way past.
    let fruit: Value = server.get("/fruit").await.json();
    assert!(
        !fruit.as_array().unwrap().contains(&json!("pwned")),
        "got {fruit}"
    );
}

#[tokio::test]
async fn an_argument_containing_a_newline_does_not_end_the_term() {
    let server = http_server("api_test.pl");

    // A quoted Prolog atom cannot carry a literal newline; before it was escaped, any text with
    // one in it became a syntax error rather than an answer.
    let response = server
        .get("/echo_atom")
        .add_query_param("Name", "line one\nline two")
        .await;

    response.assert_status_ok();
    response.assert_json(&json!("line one\nline two"));
}

#[tokio::test]
async fn an_argument_holding_symbols_and_typographic_quotes_round_trips() {
    // Arguments are written into the goal as raw UTF-8. Under scryer `46d96012` the lexer took
    // only letters between quotes, so `€` or `„` in a request made `run_query` panic, and the
    // caller got a 500 "the query did not finish" for typing a currency sign.
    const ECHO: &str = "%! echo_string(+In:string, -Out:string) is det.\necho_string(X, X).\n\
                        %! echo_atom(+In:atom, -Out:atom) is det.\necho_atom(X, X).\n";
    let scratch = Scratch::new("unicode_arguments", ECHO);
    let service = Service::open(&scratch.0, Config::default()).expect("should start");
    let server = axum_test::TestServer::new(charon::http::routes(std::sync::Arc::new(service)));

    let text = "§ „x“ – ’ € ° ©";
    for path in ["/echo_string", "/echo_atom"] {
        let response = server.get(path).add_query_param("In", text).await;
        response.assert_status_ok();
        response.assert_json(&json!(text));
    }
}

// ---------------------------------------------------------------------------------------------
// D7 — a solution's shape does not depend on how many solutions there were.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_nondet_predicate_answers_with_an_array_even_for_one_solution() {
    let server = http_server("api_test.pl");

    // Unwrapping whenever exactly one solution came back made one solution binding a list
    // indistinguishable from several solutions binding its elements. The shape now follows the
    // declared determinism, so it is settled before any answer exists.
    let one: Value = server
        .get("/pim_hits")
        .add_query_param("Drugs", "[\"diazepam\"]")
        .await
        .json();
    assert!(one.is_array(), "got {one}");

    // …while a `det` predicate, which promises exactly one, is still unwrapped.
    let det: Value = server
        .get("/list_length")
        .add_query_param("List", "[1,2,3]")
        .await
        .json();
    assert_eq!(det, json!(3));
}

// ---------------------------------------------------------------------------------------------
// Reload: one path for hot-reload, cache invalidation, and machine recovery.
// ---------------------------------------------------------------------------------------------

#[test]
fn reload_picks_up_an_edited_file_and_rebuilds_the_cached_descriptors() {
    let scratch = Scratch::new("reload", GREETING);
    let service = Service::open(&scratch.0, Config::default()).expect("should start");

    let before = service.catalog();
    assert!(before.find("greeting").is_some());
    assert!(before.find("farewell").is_none());
    let revision_before = before.revision();

    scratch.rewrite(&format!(
        "{GREETING}\n%! farewell(-Text:atom) is det.\n%\n%   A farewell.\n%\n%   @arg Text The farewell.\nfarewell(bye).\n"
    ));
    service.reload().expect("the edited file should load");

    let after = service.catalog();
    assert!(after.find("farewell").is_some(), "new predicate visible");
    // The revision moved on, which is what makes each adapter re-render its descriptors.
    assert_ne!(after.revision(), revision_before);
    assert!(charon::http::openapi::document(&after).contains("/farewell"));
    assert!(charon::mcp::tools(&after).to_string().contains("farewell"));
}

#[test]
fn a_failed_reload_leaves_the_previous_catalog_serving() {
    let scratch = Scratch::new("reload_bad", GREETING);
    let service = Service::open(&scratch.0, Config::default()).expect("should start");

    // Same breakage as broken.pl: an unevaluable arithmetic expression aborts the consult.
    scratch.rewrite(&format!("{GREETING}\nbroken(_, X) :- X is foo + 1.\n"));

    assert!(
        service.reload().is_err(),
        "a broken edit must not be adopted"
    );
    // A bad edit degrades to "the old version keeps serving", not to a dead server.
    assert!(service.catalog().find("greeting").is_some());
}

#[test]
fn a_reload_that_cannot_read_the_file_leaves_the_previous_catalog_serving() {
    let scratch = Scratch::new("reload_gone", GREETING);
    let service = Service::open(&scratch.0, Config::default()).expect("should start");

    fs::remove_file(&scratch.0).unwrap();

    assert!(matches!(service.reload(), Err(StartupError::Io(_))));
    assert!(service.catalog().find("greeting").is_some());
}

// ---------------------------------------------------------------------------------------------
// Persistence through the HTTP interface.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn asserted_facts_reach_the_file_when_persistence_is_on() {
    let scratch = Scratch::new(
        "persist_http",
        ":- dynamic(fruit/1).\nfruit(apple).\n\n\
         %! get_fruit(-Fruit:atom) is multi.\nget_fruit(F) :- fruit(F).\n\n\
         %! put_fruit(+Fruit:atom) is det.\nput_fruit(F) :- assertz(fruit(F)).\n",
    );
    let service = std::sync::Arc::new(
        Service::open(&scratch.0, Config::persisting(true)).expect("should start"),
    );
    let server = axum_test::TestServer::new(charon::http::routes(service));

    server
        .put("/fruit")
        .json(&json!({ "Fruit": "banana" }))
        .await
        .assert_status_ok();

    let on_disk = fs::read_to_string(&scratch.0).unwrap();
    assert!(on_disk.contains("fruit(banana)."), "{on_disk}");
}

#[test]
fn only_a_changing_operation_syncs_the_file() {
    // The defect this pins: under `--persist` every call — a read of a zero-arity predicate, a
    // collection `GET` — compared every dynamic fact with the file afterwards, so reads cost
    // time in proportion to the knowledge base (~450 ms at 4,000 facts). Now only an operation
    // with a changing verb prefix syncs. An unprefixed predicate that writes anyway is
    // reported at startup, and its change is saved by the next sync.
    let persisting = Persisting::source(
        "sync_gate",
        ":- dynamic(seen/1).\nseen(a).\n\n\
         %! remember(+X:atom) is det.\nremember(X) :- assertz(seen(X)).\n\n\
         %! put_seen(+X:atom) is det.\nput_seen(X) :- assertz(seen(X)).\n",
    );
    let service = &persisting.service;
    assert_eq!(service.stray_writers(), vec!["remember".to_string()]);

    let catalog = service.catalog();
    let argument = |value: &str| {
        let mut arguments = serde_json::Map::new();
        arguments.insert("X".into(), json!(value));
        arguments
    };
    service
        .call_blocking(&catalog, "remember", &argument("b"))
        .unwrap();
    assert!(!persisting.scratch.read().contains("seen(b)."));

    service
        .call_blocking(&catalog, "put_seen", &argument("c"))
        .unwrap();
    let on_disk = persisting.scratch.read();
    assert!(on_disk.contains("seen(b)."), "{on_disk}");
    assert!(on_disk.contains("seen(c)."), "{on_disk}");
}

#[test]
fn no_stray_writers_are_reported_without_persistence() {
    let scratch = Scratch::new(
        "sync_gate_read_only",
        ":- dynamic(seen/1).\n%! remember(+X:atom) is det.\nremember(X) :- assertz(seen(X)).\n",
    );
    let service = Service::open(&scratch.0, Config::default()).expect("should start");
    assert!(service.stray_writers().is_empty());
}

#[test]
fn persisting_to_a_file_that_cannot_be_written_fails_at_startup() {
    let scratch = Scratch::new("persist_readonly", "%! ready is semidet.\nready.\n");
    let mut permissions = fs::metadata(&scratch.0).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&scratch.0, permissions).unwrap();

    // Discovering this after the first `assertz` means the change is live in the machine and
    // lost on restart, with only a log line to say so.
    let error = Service::open(&scratch.0, Config::persisting(true))
        .expect_err("persisting to a read-only file cannot work");
    assert!(matches!(error, StartupError::Io(_)), "got {error:?}");

    // Serving it read-only is still perfectly fine.
    assert!(Service::open(&scratch.0, Config::default()).is_ok());

    let mut permissions = fs::metadata(&scratch.0).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&scratch.0, permissions).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Startup diagnostics.
// ---------------------------------------------------------------------------------------------

#[test]
fn a_predicate_that_cannot_be_exposed_is_reported_rather_than_missing() {
    let knowledge_base = KnowledgeBase::load(fixture("api_test.pl")).unwrap();
    let service = Service::new(knowledge_base, Config::default()).unwrap();

    let catalog = service.catalog();
    let (name, reason) = catalog
        .rejected()
        .iter()
        .find(|(name, _)| name == "hidden")
        .expect("`hidden` has a `?` mode, which cannot be exposed");
    assert_eq!(name, "hidden");
    assert!(reason.to_string().contains('?'), "{reason}");
}

// ---------------------------------------------------------------------------------------------
// Changing operations are exposed only when the server can write the change down.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_withheld_operation_is_refused_rather_than_run() {
    // The defect this pins: without `--persist`, `PUT /fruit` used to *succeed* — the `assertz`
    // committed to the running machine and nobody wrote it down, so the server quietly diverged
    // from the file it claims to serve until the next restart threw the change away.
    let server = http_server("api_test.pl");

    let refused = server
        .put("/fruit")
        .json(&json!({ "Fruit": "banana" }))
        .await;
    refused.assert_status(StatusCode::FORBIDDEN);

    let body: Value = refused.json();
    assert_eq!(body["type"], "urn:charon:withheld");
    assert!(
        body["detail"].as_str().unwrap().contains("--persist"),
        "the refusal must say what to change: {body}"
    );

    // And, the point of the whole exercise, nothing happened.
    server.get("/fruit").await.assert_json(&json!(["apple"]));
}

#[tokio::test]
async fn mutating_operations_are_absent_from_the_openapi_document_without_persistence() {
    let server = http_server("api_test.pl");
    let document: Value = server.get("/openapi.json").await.json();

    let fruit = &document["paths"]["/fruit"];
    assert!(fruit["get"].is_object(), "reading is always on offer");
    assert!(fruit.get("put").is_none(), "{fruit}");
    assert!(fruit.get("delete").is_none(), "{fruit}");
    // `post_note` has no read-only counterpart, so its path disappears entirely.
    assert!(document["paths"].get("/note").is_none());
}

#[tokio::test]
async fn mutating_tools_are_absent_from_the_tool_list_without_persistence() {
    let server = common::mcp_server("api_test.pl");
    let response = server
        .post("/mcp")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .await;

    let listed: Value = response.json();
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();

    assert!(names.contains(&"get_fruit"));
    for withheld in ["put_fruit", "delete_fruit", "post_note"] {
        assert!(!names.contains(&withheld), "{withheld} should be withheld");
    }
}

#[tokio::test]
async fn a_withheld_tool_says_why_rather_than_looking_broken() {
    // A model that is told "restart with --persist" can relay that to a person. A bare
    // `-32602 unknown tool` just looks like a server that does not work.
    let server = common::mcp_server("api_test.pl");
    let response: Value = server
        .post("/mcp")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "put_fruit", "arguments": { "Fruit": "banana" } },
        }))
        .await
        .json();

    let result = &response["result"];
    assert_eq!(result["isError"], true, "{response}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("--persist"), "{text}");
}

#[tokio::test]
async fn the_allow_header_never_advertises_a_method_that_would_be_refused() {
    // `/fruit` answers PUT and DELETE on a writable server. On a read-only one it answers only
    // GET, and saying otherwise would send a caller straight into a second failure.
    let server = http_server("api_test.pl");
    let response = server.post("/fruit").await;

    response.assert_status(StatusCode::METHOD_NOT_ALLOWED);
    let allow = response.headers()["allow"].to_str().unwrap().to_string();
    assert_eq!(allow, "GET, HEAD", "{allow}");
}

#[test]
fn persistence_decides_what_is_reachable_never_whether_the_file_is_valid() {
    // Two changing predicates answering to one name is a startup failure. It must be one
    // *whether or not* `--persist` was passed: a flag that decides what is reachable must never
    // be able to turn a server that starts into one that refuses to, or adding the flag later
    // would surface a failure the author never saw.
    let scratch = Scratch::new(
        "collide_mutating",
        "%! put_fruit(+F:atom) is det.\nput_fruit(_).\n\n\
         %! put_fruit(+G:atom) is det.\nput_fruit(_).\n",
    );

    for config in [Config::default(), Config::persisting(true)] {
        let persist = config.persist;
        let error = Service::open(&scratch.0, config)
            .expect_err("a duplicate name is a startup failure either way");
        assert!(
            matches!(error, StartupError::Catalog(CatalogError::DuplicateName(_))),
            "with persist={persist}: {error:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// An endless relation is capped rather than allowed to exhaust the process.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn an_endless_relation_is_capped_and_says_so() {
    // Before the cap, `GET /endless` collected solutions into a `Vec` until the process died,
    // holding the machine's lock throughout — so one such request took every other request with
    // it, on both interfaces.
    let persisting = Persisting::source(
        "endless_cap",
        "%! endless(-N:int) is nondet.\nendless(0).\nendless(N) :- endless(M), N is M + 1.\n",
    );
    let service = std::sync::Arc::new(
        Service::open(
            &persisting.scratch.0,
            Config {
                max_solutions: Some(5),
                ..Config::default()
            },
        )
        .expect("should start"),
    );
    let server = axum_test::TestServer::new(charon::http::routes(std::sync::Arc::clone(&service)));

    let response = server.get("/endless").await;
    response.assert_status_ok();
    assert_eq!(response.json::<Value>(), json!([0, 1, 2, 3, 4]));
    assert_eq!(
        response.headers()["x-charon-truncated"].to_str().unwrap(),
        "true",
        "a capped answer must not look like a complete one"
    );

    // And the machine survived being cut off, which is the part that is not obvious.
    let again = server.get("/endless").await;
    again.assert_status_ok();
    assert_eq!(again.json::<Value>(), json!([0, 1, 2, 3, 4]));
}

#[tokio::test]
async fn a_complete_answer_is_not_labelled_truncated() {
    let server = http_server("api_test.pl");
    let response = server.get("/color").await;

    response.assert_status_ok();
    assert!(
        response.headers().get("x-charon-truncated").is_none(),
        "three colours under a cap of 1000 is the whole answer"
    );
}

// ---------------------------------------------------------------------------------------------
// D8 — a `bool` output is answered as a boolean, because that is what its schema promises.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_bool_output_answers_with_a_json_boolean_and_not_the_word() {
    let server = http_server("api_test.pl");

    // Prolog has no boolean type: `true` and `false` are ordinary atoms, and reading an answer
    // by the term's own shape turned both into JSON *strings*. The published schema for the
    // same argument said `"type": "boolean"` all along, so Charon was generating responses that
    // failed validation against its own description of itself — and a client that branched on
    // the value got a truthy string either way.
    let document: Value = server.get("/openapi.json").await.json();
    let schema = &document["paths"]["/is_even"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    assert_eq!(schema["type"], "boolean", "the document promises a boolean");

    let even: Value = server
        .get("/is_even")
        .add_query_param("Value", "4")
        .await
        .json();
    assert_eq!(even, json!(true), "and the answer must be one");

    let odd: Value = server
        .get("/is_even")
        .add_query_param("Value", "7")
        .await
        .json();
    assert_eq!(odd, json!(false));

    // Alongside another output the solution is an object, so the conversion has to reach into
    // it rather than only handle the unwrapped case. `Sign` is an atom and stays a string.
    let classified: Value = server
        .get("/classify")
        .add_query_param("Value", "-4")
        .await
        .json();
    assert_eq!(classified, json!({"Even": true, "Sign": "negative"}));

    // And it recurses through `list(bool)`, the way argument marshalling does on the way in.
    let parities: Value = server
        .get("/parities")
        .add_query_param("Values", "[1,2,3,4]")
        .await
        .json();
    assert_eq!(parities, json!([false, true, false, true]));
}

#[tokio::test]
async fn a_bool_output_bound_to_something_else_is_left_alone() {
    let server = http_server("api_test.pl");

    // `undecided/1` is declared `bool` and binds `maybe`. That is a defect in the knowledge
    // base, and the repair above must not paper over it by picking a boolean: the value comes
    // back as it was so that the mismatch stays visible to whoever wrote the mode line.
    let answer: Value = server.get("/undecided").await.json();
    assert_eq!(answer, json!("maybe"));
}

// ---------------------------------------------------------------------------------------------
// The Charon 0.5.0 bug report: one test per case, in its numbering.
// ---------------------------------------------------------------------------------------------

mod report {
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use axum::http::StatusCode;
    use axum_test::TestServer;
    use charon::service::{Config, Service};
    use serde_json::{Value, json};

    use super::common::{Persisting, Scratch};

    const ITEMS: &str = ":- dynamic(item/1).\n\n\
        %! item(-Name:string) is multi.\n%\n%   @collection item key(Name)\n\
        item(\"a\").\nitem(\"b\").\nitem(\"c\").\n";

    const HOLDS: &str = ":- dynamic(holds/4).\n\n\
        %! holds(-Name:atom, -Role:atom, -Since:int, -Share:float) is multi.\n%\n\
        %   @collection holds key(Name)\n\
        holds(ann, lead, 2022, 1.0).\nholds(bob, member, 2023, 0.5).\nholds(cy, lead, 2025, 0.65).\n\n\
        %! holder(+Role:atom, +Since:int, -Name:atom) is nondet.\n\
        holder(Role, Since, Name) :- holds(Name, Role, Since, _).\n\n\
        %! with_share(+Share:float, -Name:atom) is nondet.\n\
        with_share(Share, Name) :- holds(Name, _, _, Share).\n";

    fn journal(facts: &str) -> String {
        format!(
            ":- dynamic(journal/2).\n\n\
             %! journal(-Journal:string, -ISSN:string) is multi.\n%\n\
             %   @collection journal key(Journal)\n{facts}"
        )
    }

    /// Runs `scenario` on a thread and a runtime of its own, failing the test if it has not
    /// finished within `limit`. A `#[tokio::test]` cannot do this: dropping its runtime waits for
    /// every blocking thread, so a query that never ends would hang the whole test binary. Here
    /// the runtime is shut down without waiting, and a thread left spinning dies with the process.
    fn within<F, Fut>(limit: Duration, scenario: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                runtime.block_on(scenario())
            }));
            let _ = done.send(outcome);
            runtime.shutdown_background();
        });
        match finished.recv_timeout(limit) {
            Ok(Ok(())) => {}
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!("the scenario did not finish within {limit:?}: a request hung"),
        }
    }

    const LIMIT: Duration = Duration::from_secs(60);

    // 1 — a lookup after a retraction must answer, not loop.

    #[test]
    fn a_member_deleted_from_the_end_is_gone_rather_than_hanging_the_server() {
        within(LIMIT, || async {
            let persisting = Persisting::source("report_1_strings", ITEMS);
            let server = persisting.http();

            let deleted = server.delete("/item/c").await;
            deleted.assert_status_ok();
            deleted.assert_json(&json!([true]));
            server.get("/item/c").await.assert_status_not_found();
            server.get("/item").await.assert_json(&json!(["a", "b"]));
        });
    }

    #[test]
    fn a_member_added_then_deleted_is_gone_rather_than_hanging_the_server() {
        within(LIMIT, || async {
            let persisting = Persisting::source("report_1_added", ITEMS);
            let server = persisting.http();

            server.put("/item/zz").await.assert_status_ok();
            server.delete("/item/zz").await.assert_status_ok();
            server.get("/item/zz").await.assert_status_not_found();
            server.put("/item/zz").await.assert_status_ok();
            server.get("/item/zz").await.assert_json(&json!(true));
        });
    }

    #[test]
    fn a_rule_calling_a_collection_with_bound_arguments_answers_after_a_delete() {
        within(LIMIT, || async {
            let persisting = Persisting::source("report_1_rules", HOLDS);
            let server = persisting.http();

            let deleted = server.delete("/holds/cy").await;
            deleted.assert_status_ok();
            deleted.assert_json(&json!([{ "Role": "lead", "Since": 2025, "Share": 0.65 }]));
            server.get("/holds/cy").await.assert_status_not_found();
            server
                .get("/holder?Role=lead&Since=2025")
                .await
                .assert_json(&json!([]));
            server
                .get("/with_share?Share=0.65")
                .await
                .assert_json(&json!([]));
            server
                .get("/holder?Role=lead&Since=2022")
                .await
                .assert_json(&json!(["ann"]));
        });
    }

    #[test]
    fn a_query_that_never_ends_is_interrupted_and_the_server_keeps_answering() {
        within(LIMIT, || async {
            let scratch = Scratch::new(
                "report_1_timeout",
                "%! spin is det.\nspin :- spin.\n\n%! ready is det.\nready.\n",
            );
            let service = Arc::new(
                Service::open(
                    &scratch.0,
                    Config {
                        timeout: Some(Duration::from_secs(1)),
                        ..Config::default()
                    },
                )
                .unwrap(),
            );
            let server = TestServer::new(charon::http::routes(Arc::clone(&service)));

            let stuck = server.get("/spin").await;
            stuck.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(stuck.json::<Value>()["type"], "urn:charon:interrupted");

            // The machine the goal still holds has been replaced, so this does not queue behind it.
            server.get("/ready").await.assert_json(&json!(true));
        });
    }

    // 2 — PUT replaces the member. The live row moves to the end (`assertz`); the file keeps it
    // on its own line.

    #[test]
    fn a_put_with_new_values_replaces_the_member() {
        let persisting = Persisting::source(
            "report_2",
            &journal("journal(\"Sensors\", \"1424-8220\").\njournal(\"Other\", \"1\").\n"),
        );
        within(LIMIT, {
            let service = Arc::clone(&persisting.service);
            move || async move {
                let server = TestServer::new(charon::http::routes(service));
                server
                    .put("/journal/Sensors")
                    .json(&json!("0000-0000"))
                    .await
                    .assert_status_ok();
                server
                    .get("/journal/Sensors")
                    .await
                    .assert_json(&json!("0000-0000"));
                server.get("/journal").await.assert_json(&json!([
                    { "Journal": "Other", "ISSN": "1" },
                    { "Journal": "Sensors", "ISSN": "0000-0000" },
                ]));
            }
        });

        let file = persisting.scratch.read();
        assert!(!file.contains("1424-8220"), "{file}");
        let sensors = file
            .find("journal(\"Sensors\",\"0000-0000\").")
            .expect(&file);
        let other = file.find("journal(\"Other\", \"1\").").expect(&file);
        assert!(sensors < other, "the edited fact moved:\n{file}");
    }

    #[test]
    fn a_put_collapses_rows_sharing_a_key_into_one() {
        let persisting = Persisting::source(
            "report_2_duplicates",
            &journal(
                "journal(\"Sensors\", \"a\").\njournal(\"Other\", \"1\").\njournal(\"Sensors\", \"b\").\n",
            ),
        );
        within(LIMIT, {
            let service = Arc::clone(&persisting.service);
            move || async move {
                let server = TestServer::new(charon::http::routes(service));
                server
                    .put("/journal/Sensors")
                    .json(&json!("c"))
                    .await
                    .assert_status_ok();
                server.get("/journal").await.assert_json(&json!([
                    { "Journal": "Other", "ISSN": "1" },
                    { "Journal": "Sensors", "ISSN": "c" },
                ]));
            }
        });
        assert_eq!(
            persisting
                .scratch
                .read()
                .matches("journal(\"Sensors\"")
                .count(),
            1,
            "{}",
            persisting.scratch.read()
        );
    }

    #[test]
    fn a_repeated_identical_put_changes_nothing() {
        let persisting = Persisting::source(
            "report_2_idempotent",
            &journal("journal(\"Sensors\", \"x\").\n"),
        );
        let before = persisting.scratch.read();
        within(LIMIT, {
            let service = Arc::clone(&persisting.service);
            move || async move {
                let server = TestServer::new(charon::http::routes(service));
                for _ in 0..2 {
                    server
                        .put("/journal/Sensors")
                        .json(&json!("x"))
                        .await
                        .assert_status_ok();
                }
            }
        });
        assert_eq!(persisting.scratch.read(), before);
    }

    // 3 — a key containing `/` is addressable, percent-encoded.

    #[test]
    fn a_key_containing_a_slash_is_addressed_percent_encoded() {
        within(LIMIT, || async {
            let persisting =
                Persisting::source("report_3", &journal("journal(\"2026/27\", \"x\").\n"));
            let server = persisting.http();

            server
                .get("/journal/2026%2F27")
                .await
                .assert_json(&json!("x"));
            server
                .put("/journal/2026%2F27")
                .json(&json!("y"))
                .await
                .assert_status_ok();
            server
                .get("/journal/2026%2F27")
                .await
                .assert_json(&json!("y"));

            // MCP reads the same key the same way.
            let mcp = charon::mcp::Server::new(Arc::clone(&persisting.service));
            let read = charon::mcp::handle(
                &mcp,
                &json!({
                    "jsonrpc": "2.0", "id": 1, "method": "resources/read",
                    "params": { "uri": "charon://collection/journal/2026%2F27" },
                }),
            )
            .await
            .unwrap();
            let text = read["result"]["contents"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("{read}"));
            assert_eq!(serde_json::from_str::<Value>(text).unwrap(), json!("y"));

            server
                .delete("/journal/2026%2F27")
                .await
                .assert_json(&json!(["y"]));
            // Unencoded, the slash separates columns, and this collection has one.
            server
                .get("/journal/2026/27")
                .await
                .assert_status_not_found();
        });
    }

    // 4 — the empty string stays a string, in answers and in the file.

    #[test]
    fn the_empty_string_is_answered_and_persisted_as_a_string() {
        let persisting = Persisting::source("report_4", &journal("journal(\"Empty\", \"\").\n"));
        within(LIMIT, {
            let service = Arc::clone(&persisting.service);
            move || async move {
                let server = TestServer::new(charon::http::routes(service));
                server.get("/journal/Empty").await.assert_json(&json!(""));
                server
                    .put("/journal/New")
                    .json(&json!(""))
                    .await
                    .assert_status_ok();
                server.get("/journal").await.assert_json(&json!([
                    { "Journal": "Empty", "ISSN": "" },
                    { "Journal": "New", "ISSN": "" },
                ]));
            }
        });

        let file = persisting.scratch.read();
        assert!(file.contains("journal(\"New\",\"\")."), "{file}");
        assert!(file.contains("journal(\"Empty\", \"\")."), "{file}");
        assert!(!file.contains("[]"), "{file}");
    }

    // 5 — a member is written with what GET gives, and DELETE says what it removed.

    #[test]
    fn a_member_put_takes_exactly_what_get_answers() {
        within(LIMIT, || async {
            let persisting =
                Persisting::source("report_5_body", &journal("journal(\"Sensors\", \"x\").\n"));
            let server = persisting.http();

            let given: Value = server.get("/journal/Sensors").await.json();
            server
                .put("/journal/Sensors")
                .json(&given)
                .await
                .assert_status_ok();

            // An object is a value like any other: with one value column it is that value, and an
            // object is not a string.
            server
                .put("/journal/Sensors")
                .json(&json!({ "ISSN": "y" }))
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
            // A member is addressed by its path alone.
            server
                .put("/journal/Sensors?ISSN=y")
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        });
    }

    #[test]
    fn delete_answers_every_row_it_removed() {
        within(LIMIT, || async {
            let persisting = Persisting::source(
                "report_5_delete",
                &journal("journal(\"Sensors\", \"a\").\njournal(\"Sensors\", \"b\").\n"),
            );
            let server = persisting.http();

            server
                .delete("/journal/Sensors")
                .await
                .assert_json(&json!(["a", "b"]));
            server
                .get("/journal/Sensors")
                .await
                .assert_status_not_found();
            server
                .delete("/journal/Sensors")
                .await
                .assert_status_not_found();
        });
    }

    // The generated routes against a reference model, the way the reporter checked their
    // workaround: random puts, deletes and lookups, every answer compared.

    #[test]
    fn collection_routes_agree_with_a_reference_model() {
        let persisting = Persisting::source(
            "report_model",
            &journal("journal(\"a\", \"1\").\njournal(\"b\", \"\").\njournal(\"c\", \"3\").\n"),
        );
        let service = Arc::clone(&persisting.service);
        within(Duration::from_secs(300), move || async move {
            let server = TestServer::new(charon::http::routes(Arc::clone(&service)));
            let keys = ["a", "b", "c", "d", "x/y", ""];
            let values = ["1", "2", "", "v w", "ä"];
            let mut model: Vec<(String, String)> = vec![
                ("a".into(), "1".into()),
                ("b".into(), "".into()),
                ("c".into(), "3".into()),
            ];
            // A fixed linear congruential generator: reproducible without a dependency.
            let mut state: u64 = 0x2545_f491_4f6c_dd1d;
            let mut next = |bound: usize| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 33) as usize % bound
            };

            for step in 0..300 {
                let key = keys[next(keys.len())];
                if key.is_empty() {
                    continue; // an empty key is not a path segment
                }
                let path = format!("/journal/{}", key.replace('/', "%2F"));
                match next(4) {
                    0 => {
                        let value = values[next(values.len())];
                        server
                            .put(&path)
                            .json(&json!(value))
                            .await
                            .assert_status_ok();
                        // An identical row stays put; anything else goes to the end.
                        let row = (key.to_string(), value.to_string());
                        if model.iter().filter(|(k, _)| k == key).ne([&row]) {
                            model.retain(|(k, _)| k != key);
                            model.push(row);
                        }
                    }
                    1 => {
                        let removed: Vec<String> = model
                            .iter()
                            .filter(|(k, _)| k == key)
                            .map(|(_, v)| v.clone())
                            .collect();
                        model.retain(|(k, _)| k != key);
                        let response = server.delete(&path).await;
                        match removed.is_empty() {
                            true => {
                                response.assert_status_not_found();
                            }
                            false => {
                                response.assert_json(&json!(removed));
                            }
                        }
                    }
                    2 => {
                        let response = server.get(&path).await;
                        match model.iter().find(|(k, _)| k == key) {
                            Some((_, value)) => {
                                response.assert_json(&json!(value));
                            }
                            None => {
                                response.assert_status_not_found();
                            }
                        }
                    }
                    _ => {
                        let expected: Vec<Value> = model
                            .iter()
                            .map(|(k, v)| json!({ "Journal": k, "ISSN": v }))
                            .collect();
                        let listed: Value = server.get("/journal").await.json();
                        assert_eq!(listed, json!(expected), "step {step}");
                    }
                }
            }

            // And the file holds the same table: a reload reads back exactly the model.
            service.reload().expect("the persisted file should load");
            let expected: Vec<Value> = model
                .iter()
                .map(|(k, v)| json!({ "Journal": k, "ISSN": v }))
                .collect();
            let reloaded = TestServer::new(charon::http::routes(service));
            reloaded.get("/journal").await.assert_json(&json!(expected));
        });
    }
}

// ---------------------------------------------------------------------------------------------
// The 0.8.0 report: `--persist` rewrote rule-body lines as if they were facts.
// ---------------------------------------------------------------------------------------------

/// The write-back used to find a dynamic predicate's facts by reading each line on its own, so a
/// rule's last goal on a line of its own — `    f(1).` — counted as a fact of `f/1`. Each test
/// runs one of the report's cases over HTTP with `--persist` and checks the file afterwards,
/// including that it still starts a server.
mod report_0_8_0 {
    use std::sync::Arc;

    use axum_test::TestServer;
    use charon::service::{Config, Service};
    use serde_json::json;

    use super::common::Persisting;

    /// The report's knowledge base: a rule ending in a goal on `f/1`, then `body` as that goal.
    fn knowledge_base(body: &str, facts: &str) -> String {
        format!(
            ":- dynamic(f/1).\n\n\
             r :-\n    {body}.\n\n\
             %! put_f(+X:integer) is det.\n%\n%   Adds f(X).\n%\n%   @arg X A value.\n\
             put_f(X) :- assertz(f(X)).\n\n\
             %! delete_f(+X:integer) is semidet.\n%\n%   Removes f(X).\n%\n%   @arg X A value.\n\
             delete_f(X) :- retract(f(X)).\n\n\
             %! get_f(-X:integer) is nondet.\n%\n%   Every f(X).\n%\n%   @arg X A value.\n\
             get_f(X) :- f(X).\n\n\
             %! get_r is semidet.\n%\n%   Whether r holds.\nget_r :- r.\n\n\
             {facts}"
        )
    }

    /// A fresh server over the file `persisting` left behind, as after a restart.
    fn restarted(persisting: &Persisting) -> TestServer {
        let service = Service::open(&persisting.scratch.0, Config::persisting(true))
            .unwrap_or_else(|error| panic!("the persisted file should load: {error}"));
        TestServer::new(charon::http::routes(Arc::new(service)))
    }

    #[tokio::test]
    async fn retracting_a_fact_leaves_the_rule_body_line_that_looks_like_it() {
        let persisting =
            Persisting::source("report_080_retract", &knowledge_base("f(1)", "f(1).\n"));
        let server = persisting.http();

        server
            .delete("/f")
            .add_query_param("X", 1)
            .await
            .assert_status_ok();

        assert_eq!(
            persisting.scratch.read(),
            knowledge_base("f(1)", ""),
            "only the fact `f(1).` at the end may go"
        );
        restarted(&persisting)
            .get("/f")
            .await
            .assert_json(&json!([]));
    }

    #[tokio::test]
    async fn asserting_a_fact_leaves_a_rule_body_line_unchanged() {
        let persisting = Persisting::source("report_080_overwrite", &knowledge_base("f(3)", ""));
        let server = persisting.http();

        server
            .put("/f")
            .json(&json!({"X": 2}))
            .await
            .assert_status_ok();

        assert_eq!(persisting.scratch.read(), knowledge_base("f(3)", "f(2).\n"));
        let restarted = restarted(&persisting);
        restarted.get("/f").await.assert_json(&json!([2]));
        // `r :- f(3).` still means that, so it fails rather than holding through `f(2)`.
        restarted.get("/r").await.assert_json(&json!(false));
    }

    #[tokio::test]
    async fn an_asserted_fact_survives_a_restart_although_a_rule_body_line_looks_like_it() {
        let persisting = Persisting::source("report_080_lost", &knowledge_base("f(2)", ""));
        let server = persisting.http();

        server
            .put("/f")
            .json(&json!({"X": 2}))
            .await
            .assert_status_ok();

        assert_eq!(persisting.scratch.read(), knowledge_base("f(2)", "f(2).\n"));
        restarted(&persisting)
            .get("/f")
            .await
            .assert_json(&json!([2]));
    }
}
