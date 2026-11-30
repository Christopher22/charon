//! The binary itself: the subcommands, what they write where, and the stdio MCP transport.
//!
//! These are the only tests that go through `main`, so they are what proves the wiring — clap
//! grammar, logging destination, exit codes, transport selection — rather than the library the
//! other suites exercise directly.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Output, Stdio};

use common::fixture;
use serde_json::{Value, json};

const CHARON: &str = env!("CARGO_BIN_EXE_charon");

fn run(arguments: &[&str]) -> Output {
    Command::new(CHARON)
        .args(arguments)
        .output()
        .expect("the binary should be runnable")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The long options a `--help` page lists, as opposed to ones merely mentioned in prose.
fn options(help: &str) -> Vec<String> {
    help.lines()
        .filter_map(|line| line.strip_prefix("      --"))
        .map(|line| format!("--{}", line.split_whitespace().next().unwrap_or_default()))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Choosing an interface
// ---------------------------------------------------------------------------------------------

#[test]
fn an_interface_must_be_named() {
    // Serving both at once is gone: the first thing said is which interface this process is.
    let output = run(&[fixture("api_test.pl").to_str().unwrap()]);
    assert!(!output.status.success());
    let usage = stderr_of(&output);
    assert!(usage.contains("Usage: charon"), "{usage}");
    assert!(usage.contains("<COMMAND>"), "{usage}");
}

#[test]
fn help_lists_the_interfaces_and_their_options() {
    let output = run(&["--help"]);
    assert!(output.status.success());
    let help = stdout_of(&output);
    for expected in ["http", "mcp", "check", "openapi"] {
        assert!(
            help.contains(expected),
            "`{expected}` missing from:\n{help}"
        );
    }

    // `--stdio` is an option of `mcp` and of nothing else, so an impossible combination cannot
    // be typed in the first place.
    assert!(options(&stdout_of(&run(&["mcp", "--help"]))).contains(&"--stdio".to_string()));
    assert!(!options(&stdout_of(&run(&["http", "--help"]))).contains(&"--stdio".to_string()));
}

// ---------------------------------------------------------------------------------------------
// The non-serving subcommands
// ---------------------------------------------------------------------------------------------

#[test]
fn check_succeeds_on_a_healthy_knowledge_base_and_reports_what_it_skipped() {
    let output = run(&["check", fixture("api_test.pl").to_str().unwrap()]);

    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(stdout_of(&output).contains("operation(s) exposed"));
    // `hidden(?X:int)` cannot be exposed, and saying so is the whole point of the diagnostic.
    assert!(
        stderr_of(&output).contains("hidden"),
        "{}",
        stderr_of(&output)
    );
}

#[test]
fn check_fails_on_a_knowledge_base_whose_consult_failed() {
    let output = run(&["check", fixture("broken.pl").to_str().unwrap()]);

    assert!(!output.status.success());
    let stderr = stderr_of(&output);
    // Detected by a sentinel consulted after the knowledge base rather than by probing the
    // documented predicates, which has a blind spot: a bad clause for a predicate that also has
    // good clauses leaves `current_predicate` answering true for it.
    assert!(stderr.contains("did not load completely"), "{stderr}");
    assert!(stderr.contains("aborts scryer's consult"), "{stderr}");
}

#[test]
fn a_missing_file_fails_with_a_message_naming_it() {
    let output = run(&["check", "/nonexistent/charon/kb.pl"]);

    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("/nonexistent/charon/kb.pl"));
}

#[test]
fn openapi_writes_the_document_to_stdout_and_nothing_else() {
    let output = run(&["openapi", fixture("api_test.pl").to_str().unwrap()]);

    assert!(output.status.success(), "{}", stderr_of(&output));
    // Redirecting stdout to a file has to produce a document, not a document with a log line in
    // the middle of it — which is why every diagnostic goes to stderr on every subcommand.
    let document: Value =
        serde_json::from_str(&stdout_of(&output)).expect("stdout is the document alone");
    assert_eq!(document["openapi"], "3.1.0");
    assert!(document["paths"]["/list_length"]["get"].is_object());
}

#[test]
fn the_log_filter_can_silence_the_diagnostics() {
    let output = run(&[
        "check",
        fixture("api_test.pl").to_str().unwrap(),
        "--log",
        "error",
    ]);

    assert!(output.status.success());
    assert!(stderr_of(&output).is_empty(), "{}", stderr_of(&output));
    assert!(stdout_of(&output).contains("operation(s) exposed"));
}

// ---------------------------------------------------------------------------------------------
// MCP over stdio
// ---------------------------------------------------------------------------------------------

/// Feeds `requests` to `charon mcp --stdio` one per line, closes stdin, and collects the replies.
fn over_stdio(requests: &[Value]) -> Vec<Value> {
    let mut child = Command::new(CHARON)
        .args(["mcp", fixture("api_test.pl").to_str().unwrap(), "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the binary should be runnable");

    {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        for request in requests {
            writeln!(stdin, "{request}").expect("the server should accept a request");
        }
        // Dropping stdin is how a client says it is finished; the server should then exit.
    }

    let stdout = child.stdout.take().expect("stdout was piped");
    let replies: Vec<Value> = BufReader::new(stdout)
        .lines()
        .map(|line| line.expect("stdout is readable"))
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(&line).expect("every line is one JSON-RPC message"))
        .collect();

    let status = child.wait().expect("the server should exit");
    assert!(status.success(), "the server should exit cleanly");
    replies
}

#[test]
fn stdio_answers_one_json_rpc_message_per_line() {
    let replies = over_stdio(&[
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        // A notification in the middle must not shift the ids that follow it.
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "list_length", "arguments": { "List": [1, 2, 3] } },
        }),
    ]);

    assert_eq!(replies.len(), 2, "got {replies:?}");
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(
        replies[0]["result"]["serverInfo"]["name"],
        "API Test Fixture"
    );
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(
        replies[1]["result"]["structuredContent"]["solutions"],
        json!(3)
    );
}

#[test]
fn stdio_keeps_stdout_clean_when_a_line_is_not_json() {
    // The client's only symptom of a stray write to stdout is "the server does not work", so a
    // malformed line has to produce exactly one JSON-RPC error and nothing else.
    let mut child = Command::new(CHARON)
        .args(["mcp", fixture("api_test.pl").to_str().unwrap(), "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the binary should be runnable");

    {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        writeln!(stdin, "{{not json").unwrap();
        writeln!(stdin, "   ").unwrap();
        writeln!(
            stdin,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" })
        )
        .unwrap();
    }

    let output = child.wait_with_output().expect("the server should exit");
    let lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();

    assert_eq!(lines.len(), 2, "got {lines:?}");
    let parse_error: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parse_error["error"]["code"], -32700);
    let pong: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(pong["id"], 7);
}

#[test]
fn check_warns_about_a_read_that_changes_the_knowledge_base_under_persist() {
    // Only prefixed operations sync the file under `--persist`, so an unprefixed predicate that
    // asserts would leave its change unsaved until the next one runs. Said up front, not found
    // later in a file that is missing a fact.
    let scratch = common::Scratch::new(
        "cli_stray_writer",
        ":- dynamic(seen/1).\n\n\
         %! remember(+X:atom) is det.\nremember(X) :- assertz(seen(X)).\n\n\
         %! put_seen(+X:atom) is det.\nput_seen(X) :- assertz(seen(X)).\n",
    );
    let path = scratch.0.to_str().unwrap();

    let output = run(&["check", path, "--persist"]);
    assert!(output.status.success(), "{}", stderr_of(&output));
    let stderr = stderr_of(&output);
    assert!(stderr.contains("remember"), "{stderr}");
    assert!(stderr.contains("prefix"), "{stderr}");
    assert!(!stderr.contains("put_seen"), "{stderr}");

    // Without `--persist` nothing is written to the file at all, so there is nothing to warn of.
    let output = run(&["check", path]);
    assert!(
        !stderr_of(&output).contains("remember"),
        "{}",
        stderr_of(&output)
    );
}

#[test]
fn check_names_the_operations_it_is_withholding() {
    // Forgetting `--persist` is by far the likeliest reason for an endpoint to go missing, so
    // the absence has to be diagnosable rather than mysterious — the same standard the
    // "documented but not exposed" report already sets.
    let output = run(&["check", fixture("api_test.pl").to_str().unwrap()]);
    assert!(output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);
    for withheld in ["put_fruit", "delete_fruit", "post_note"] {
        assert!(
            stderr.contains(withheld),
            "{withheld} unreported in: {stderr}"
        );
    }
    assert!(stderr.contains("--persist"), "{stderr}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("withheld"), "{stdout}");

    // With the flag, nothing is withheld and the summary says so.
    let output = run(&[
        "check",
        fixture("api_test.pl").to_str().unwrap(),
        "--persist",
    ]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("withheld"), "{stdout}");
}

// ---------------------------------------------------------------------------------------------
// A process that always stops
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
mod stopping {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use super::CHARON;
    use super::common::Scratch;

    const SPIN: &str = "%! spin is det.\nspin :- spin.\n\n%! ready is det.\nready.\n";

    /// A running `charon http`, killed when dropped if it has not stopped by itself.
    struct Server {
        child: Child,
        port: u16,
        log: BufReader<ChildStderr>,
        _scratch: Scratch,
    }

    impl Server {
        /// Starts a server on a port of the kernel's choosing, read back from its own `listening`
        /// line: probing for a free port first races every other test doing the same, and a
        /// readiness check can then succeed against another test's server.
        fn start(label: &str, extra: &[&str]) -> Server {
            let scratch = Scratch::new(label, SPIN);
            let mut child = Command::new(CHARON)
                .args(["http", scratch.0.to_str().unwrap(), "--port", "0"])
                .args(extra)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut log = BufReader::new(child.stderr.take().unwrap());
            let mut line = String::new();
            let port = loop {
                line.clear();
                assert!(
                    log.read_line(&mut line).unwrap() > 0,
                    "exited before listening"
                );
                if !line.contains("listening") {
                    continue;
                }
                let after = &line[line.find("127.0.0.1:").expect(&line) + "127.0.0.1:".len()..];
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                break digits.parse().expect(&line);
            };
            Server {
                child,
                port,
                log,
                _scratch: scratch,
            }
        }

        /// The status line of `GET path`, or what went wrong.
        fn get(&self, path: &str) -> String {
            let exchange = || -> std::io::Result<String> {
                let mut stream = TcpStream::connect(("127.0.0.1", self.port))?;
                write!(
                    stream,
                    "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                )?;
                let mut response = String::new();
                stream.read_to_string(&mut response)?;
                Ok(response.lines().next().unwrap_or_default().to_string())
            };
            exchange().unwrap_or_else(|error| format!("error: {error}"))
        }

        /// Sends `GET path` and does not wait for the answer.
        fn send(&self, path: &str) -> TcpStream {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            stream
        }

        fn terminate(&self) {
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .unwrap();
        }

        fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
            let started = Instant::now();
            while started.elapsed() < limit {
                if let Some(status) = self.child.try_wait().unwrap() {
                    return Some(status);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            None
        }

        /// Everything logged after the `listening` line; call once the process has exited.
        fn stderr(&mut self) -> String {
            let mut text = String::new();
            let _ = self.log.read_to_string(&mut text);
            text
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn sigterm_stops_a_server_whose_query_never_ends() {
        // No deadline at all, so the goal holds its thread for good — the case that used to need
        // SIGKILL. The grace period ends the wait for it, and the runtime does not wait either.
        let mut server = Server::start("stop_sigterm", &["--timeout", "0"]);
        let _pending = server.send("/spin");
        std::thread::sleep(Duration::from_millis(500));

        server.terminate();
        let status = server.exit_within(Duration::from_secs(20));
        assert!(status.is_some(), "still running after SIGTERM");
    }

    #[test]
    fn a_server_stops_once_too_many_queries_overran_their_deadline() {
        let mut server = Server::start("stop_exhausted", &["--timeout", "1"]);
        for attempt in 1..=4 {
            let status = server.get("/spin");
            if !status.contains("500") {
                let _ = server.exit_within(Duration::from_secs(20));
                panic!("attempt {attempt}: {status:?}\n{}", server.stderr());
            }
        }

        let status = server
            .exit_within(Duration::from_secs(20))
            .expect("still running after four abandoned queries");
        let log = server.stderr();
        assert!(!status.success(), "{status:?}\n{log}");
        assert!(log.contains("too many queries"), "{log}");
    }

    #[test]
    fn a_server_keeps_answering_after_one_query_overran() {
        let mut server = Server::start("stop_recovers", &["--timeout", "2"]);
        let spun = server.get("/spin");
        assert!(spun.contains("500"), "{spun:?}");
        let ready = server.get("/ready");
        if !ready.contains("200") {
            server.terminate();
            let _ = server.exit_within(Duration::from_secs(20));
            panic!("{ready:?}\n{}", server.stderr());
        }
    }
}

#[test]
fn check_warns_about_rows_that_share_a_key() {
    let scratch = common::Scratch::new(
        "check_shared_keys",
        ":- dynamic(journal/2).\n\n%! journal(-Journal:string, -ISSN:string) is multi.\n%\n\
         %   @collection journal key(Journal)\n\
         journal(\"Sensors\", \"a\").\njournal(\"Other\", \"1\").\njournal(\"Sensors\", \"b\").\n",
    );
    let output = run(&["check", scratch.0.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr_of(&output));
    let log = stderr_of(&output);
    assert!(log.contains("several rows share this key"), "{log}");
    assert!(log.contains("Sensors"), "{log}");
    assert!(!log.contains("Other"), "{log}");
}
