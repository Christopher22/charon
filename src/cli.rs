//! The command line: what Charon can be asked to do, and doing it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};

use crate::http::assets::{StaticError, StaticFiles};
use crate::service::{Config, Origin, Service};
use crate::{http, mcp};

/// Exposes a Prolog knowledge base as an HTTP/JSON API or as an MCP server.
#[derive(Debug, Parser, PartialEq)]
#[command(name = "charon", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Log filter, in `tracing` syntax (`info`, `debug`, `charon=trace,warn`).
    ///
    /// `RUST_LOG` overrides this when set. Everything is written to stderr, so `charon mcp
    /// --stdio` keeps stdout clean for protocol traffic.
    #[arg(long, global = true, default_value = "info", value_name = "FILTER")]
    pub log: String,
}

#[derive(Debug, Subcommand, PartialEq)]
pub enum Command {
    /// Serve the knowledge base as an HTTP/JSON API, described by OpenAPI at `/openapi.json`.
    Http(HttpArgs),
    /// Serve the knowledge base as an MCP server, over HTTP by default.
    Mcp(McpArgs),
    /// Load the knowledge base, report what it exposes, and exit.
    Check(CheckArgs),
    /// Print the OpenAPI 3.1 document for the knowledge base and exit.
    Openapi(OpenapiArgs),
}

/// The knowledge base and how to treat it — shared by every subcommand.
#[derive(Debug, Args, PartialEq)]
pub struct Source {
    /// The `.pl` knowledge base to serve.
    #[arg(value_name = "KNOWLEDGE_BASE")]
    pub path: PathBuf,

    /// Mirror `assertz`/`retract` changes back into the knowledge base file.
    ///
    /// Also the gate on changing operations: without this, a predicate whose name begins
    /// `put_`, `post_`, `patch_` or `delete_` is not exposed at all.
    #[arg(long)]
    pub persist: bool,

    /// The most solutions one call may collect before reporting itself cut short. `0` removes
    /// the bound, which lets a knowledge base describing an endless relation exhaust memory.
    #[arg(long, default_value_t = crate::service::DEFAULT_MAX_SOLUTIONS, value_name = "N")]
    pub max_solutions: usize,

    /// How many Prolog machines to answer from in parallel.
    ///
    /// A machine is a lock, so one machine means every request waits for every other. Ignored —
    /// and forced to one — for a knowledge base that modifies itself, or with `--persist`, where
    /// a second machine would simply disagree with the first. Each one holds a full copy of the
    /// rules, so this costs memory. Defaults to the number of cores, capped at four.
    #[arg(long, value_name = "N")]
    pub interpreters: Option<usize>,

    /// Seconds one call may run before it is answered as interrupted. `0` removes the deadline.
    ///
    /// A goal that overruns cannot be stopped, so its thread is abandoned and the knowledge base
    /// is reloaded into fresh machines — without `--persist`, that forgets facts asserted at
    /// runtime. After four abandoned queries the server exits.
    #[arg(long, default_value_t = crate::service::DEFAULT_TIMEOUT.as_secs(), value_name = "SECS")]
    pub timeout: u64,
}

/// Where to listen — shared by the two serving subcommands.
#[derive(Debug, Args, PartialEq)]
pub struct Listen {
    /// Port to listen on.
    #[arg(long, default_value_t = 3000)]
    pub port: u16,

    /// Address to bind. Defaults to loopback; pass `0.0.0.0` to accept connections from other
    /// machines, which exposes the knowledge base to your whole network.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    pub host: IpAddr,
}

impl Listen {
    pub fn address(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }
}

/// A folder of static files to serve beside the REST interface.
#[derive(Debug, Args, PartialEq)]
pub struct StaticArgs {
    /// Also serve the files in DIR, from `/`, wherever the API does not answer — a frontend on
    /// the same origin as the API needs no CORS.
    ///
    /// Read into memory at startup and again on SIGHUP. Hidden files and symlinks leading out of
    /// DIR are never served. A file whose path a predicate or collection also answers is an
    /// error. With a root `index.html`, `/` serves it unless the request accepts only JSON.
    #[arg(long = "static", value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// The most bytes DIR may hold, e.g. `64M` or `1G`. A guard against pointing --static at the
    /// wrong folder.
    #[arg(
        long,
        value_name = "SIZE",
        default_value = "64M",
        value_parser = parse_size,
        requires = "dir"
    )]
    pub static_max_bytes: u64,
}

impl StaticArgs {
    /// Reads the folder, if one was given, and checks it against `service`'s catalog.
    fn load(&self, service: &Service) -> Result<Option<Arc<StaticFiles>>, StaticError> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let files = StaticFiles::load(dir, self.static_max_bytes)?;
        files.check(&service.catalog())?;
        let snapshot = files.snapshot();
        tracing::info!(
            files = snapshot.len(),
            bytes = snapshot.bytes(),
            index = snapshot.has_index(),
            root = %dir.display(),
            "static files loaded"
        );
        Ok(Some(Arc::new(files)))
    }
}

/// Reads a size such as `65536`, `512K`, `64M`, `64MiB` or `1G`; the units are binary.
fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let digits = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("`{text}` is not a size; try 64M"))?;
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 10,
        "m" | "mb" | "mib" => 20,
        "g" | "gb" | "gib" => 30,
        _ => return Err(format!("`{unit}` is not a unit; use K, M or G")),
    };
    number
        .checked_mul(1 << shift)
        .ok_or_else(|| format!("`{text}` is too large"))
}

#[derive(Debug, Args, PartialEq)]
pub struct HttpArgs {
    #[command(flatten)]
    pub source: Source,
    #[command(flatten)]
    pub listen: Listen,
    #[command(flatten)]
    pub assets: StaticArgs,
}

#[derive(Debug, Args, PartialEq)]
pub struct McpArgs {
    #[command(flatten)]
    pub source: Source,
    #[command(flatten)]
    pub listen: Listen,

    /// Speak MCP over stdin/stdout instead of HTTP, for a client that launches this binary
    /// itself. Nothing is bound, so `--host` and `--port` do not apply.
    #[arg(long, conflicts_with_all = ["port", "host"])]
    pub stdio: bool,
}

#[derive(Debug, Args, PartialEq)]
pub struct CheckArgs {
    #[command(flatten)]
    pub source: Source,
    /// Checked against the knowledge base exactly as `charon http` would, so a clash fails here.
    #[command(flatten)]
    pub assets: StaticArgs,
}

#[derive(Debug, Args, PartialEq)]
pub struct OpenapiArgs {
    #[command(flatten)]
    pub source: Source,
}

impl Source {
    fn config(&self) -> Config {
        let default = Config::default();
        Config {
            persist: self.persist,
            max_solutions: (self.max_solutions > 0).then_some(self.max_solutions),
            interpreters: self.interpreters.unwrap_or(default.interpreters),
            timeout: (self.timeout > 0).then(|| std::time::Duration::from_secs(self.timeout)),
        }
    }
}

/// Parses the command line and runs it.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(&cli.log);

    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Diagnostics go to stderr on every subcommand, so `charon openapi kb.pl > openapi.json`
/// produces a clean document rather than one with a log line in the middle of it.
fn init_logging(filter: &str) {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(filter))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}

fn run(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Check(args) => {
            let service = open(&args.source)?;
            report(&service);
            let catalog = service.catalog();
            let exposed = catalog.available().count();
            let withheld = catalog.withheld().count();
            match withheld {
                0 => println!(
                    "{exposed} operation(s) exposed from {}",
                    service.path().display()
                ),
                withheld => println!(
                    "{exposed} operation(s) exposed, {withheld} withheld (pass --persist) from {}",
                    service.path().display()
                ),
            }
            if let Some(files) = args.assets.load(&service)? {
                let snapshot = files.snapshot();
                println!(
                    "{} static file(s), {} byte(s), served from {}",
                    snapshot.len(),
                    snapshot.bytes(),
                    files.root().display()
                );
            }
            Ok(())
        }
        Command::Openapi(args) => {
            let service = open(&args.source)?;
            report(&service);
            println!("{}", http::openapi::document(&service.catalog()));
            Ok(())
        }
        Command::Http(args) => {
            let service = Arc::new(open(&args.source)?);
            report(&service);
            let files = args.assets.load(&service)?;
            let router = match &files {
                Some(files) => {
                    files.guard(&service);
                    http::routes_with_files(Arc::clone(&service), Arc::clone(files))
                }
                None => http::routes(Arc::clone(&service)),
            };
            block_on(http::serve_reloadable(
                router,
                args.listen.address(),
                Some(Arc::clone(&service)),
                files,
            ))?;
            Ok(())
        }
        Command::Mcp(args) => {
            let service = Arc::new(open(&args.source)?);
            report(&service);
            let server = mcp::Server::new(Arc::clone(&service));
            if args.stdio {
                block_on(mcp::serve_stdio(server))?;
            } else {
                block_on(http::serve_reloadable(
                    mcp::routes(server),
                    args.listen.address(),
                    Some(service),
                    None,
                ))?;
            }
            Ok(())
        }
    }
}

fn open(source: &Source) -> Result<Service, crate::service::StartupError> {
    Service::open(&source.path, source.config())
}

/// What a knowledge base documents but this process will not answer — predicates Charon cannot
/// expose at all, and operations it is withholding for want of `--persist`. Reported once, at
/// startup, because "the endpoint is simply not there" is otherwise a mystery with no error
/// attached.
fn report(service: &Service) {
    let catalog = service.catalog();
    for (name, reason) in catalog.rejected() {
        tracing::warn!(predicate = %name, "documented but not exposed: {reason}");
    }
    // A predicate that declares a collection answers under the collection's name rather than its
    // own, so say which name to look for: `/book` being absent while `/books` answers is the sort
    // of thing a reader would otherwise take for a fault. A collection called after its own
    // predicate needs no such line, since nothing moved.
    for collection in catalog
        .collections()
        .iter()
        .filter(|collection| collection.name() != collection.predicate())
    {
        tracing::info!(
            predicate = %collection.predicate(),
            collection = %collection.name(),
            "exposed as a collection rather than as a predicate",
        );
    }
    // The same courtesy for operations that *could* be exposed but are not: an endpoint that is
    // simply absent is otherwise a mystery with no error attached, and forgetting `--persist` is
    // by far the likeliest reason for one to go missing.
    //
    // A collection's generated routes are reported as the collection rather than one line per
    // route: `books__put` is an internal name, and naming it would send a reader looking for a
    // predicate that does not exist.
    let mut read_only_collections: Vec<&str> = Vec::new();
    for operation in catalog.withheld() {
        match operation.origin() {
            Origin::Predicate => tracing::warn!(
                predicate = %operation.name(),
                "withheld: changes the knowledge base; pass --persist to expose it",
            ),
            Origin::Collection(name) => {
                if !read_only_collections.contains(&name.as_str()) {
                    read_only_collections.push(name);
                }
            }
        }
    }
    for name in read_only_collections {
        tracing::warn!(
            collection = %name,
            "read-only: members cannot be added or removed; pass --persist to allow it",
        );
    }
    for predicate in service.stray_writers() {
        tracing::warn!(
            %predicate,
            "changes the knowledge base without a put_/post_/patch_/delete_ prefix: only \
             prefixed operations write the file, so its changes are saved by the next one that \
             runs (changes made through helper predicates are not detected)",
        );
    }
    for (collection, key) in service.shared_keys() {
        tracing::warn!(
            %collection,
            %key,
            "several rows share this key: GET answers the first, PUT replaces them all with one \
             row, DELETE removes them all",
        );
    }
    tracing::info!(
        operations = catalog.available().count(),
        withheld = catalog.withheld().count(),
        interpreters = catalog.width(),
        persisting = service.is_persisting(),
        path = %service.path().display(),
        "knowledge base loaded"
    );
}

/// Runs `future` on a fresh multi-threaded runtime.
///
/// Built here rather than with `#[tokio::main]` so that the non-serving subcommands never start
/// a runtime at all.
///
/// Dropping a runtime waits for every blocking thread, and a query abandoned at its deadline
/// never ends — so the runtime is shut down without waiting, and the process can always exit.
fn block_on<E>(future: impl Future<Output = Result<(), E>>) -> Result<(), E> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start the async runtime");
    let result = runtime.block_on(future);
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("charon").chain(arguments.iter().copied()))
    }

    #[test]
    fn the_grammar_is_internally_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn an_interface_must_be_chosen() {
        // An interface must be named explicitly; saying nothing is an error rather than a
        // default.
        assert!(parse(&["kb.pl"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn each_interface_takes_the_knowledge_base_and_defaults_to_loopback() {
        let Command::Http(args) = parse(&["http", "kb.pl"]).unwrap().command else {
            panic!("expected the http subcommand");
        };
        assert_eq!(args.source.path, PathBuf::from("kb.pl"));
        assert!(!args.source.persist);
        // Loopback, so that a knowledge base does not become reachable from the network by
        // default just because it was started.
        assert_eq!(args.listen.address().to_string(), "127.0.0.1:3000");
    }

    #[test]
    fn mcp_speaks_http_unless_stdio_is_asked_for() {
        let Command::Mcp(args) = parse(&["mcp", "kb.pl"]).unwrap().command else {
            panic!("expected the mcp subcommand");
        };
        assert!(!args.stdio);
        assert_eq!(args.listen.port, 3000);

        let Command::Mcp(args) = parse(&["mcp", "kb.pl", "--stdio"]).unwrap().command else {
            panic!("expected the mcp subcommand");
        };
        assert!(args.stdio);
    }

    #[test]
    fn stdio_belongs_to_mcp_alone() {
        // Under `http` the flag does not exist at all, so it cannot be accepted and then
        // ignored; under `mcp` it contradicts binding a socket.
        assert!(parse(&["http", "kb.pl", "--stdio"]).is_err());
        assert!(parse(&["mcp", "kb.pl", "--stdio", "--port", "8080"]).is_err());
        assert!(parse(&["mcp", "kb.pl", "--stdio", "--host", "0.0.0.0"]).is_err());
    }

    #[test]
    fn a_port_value_is_never_mistaken_for_the_path() {
        // Both orderings must find the same file. Reading the value after `--port` as a
        // positional argument would silently try to load a knowledge base called "3101".
        for arguments in [
            ["http", "--port", "3101", "kb.pl"],
            ["http", "kb.pl", "--port", "3101"],
        ] {
            let Command::Http(args) = parse(&arguments).unwrap().command else {
                panic!("expected the http subcommand");
            };
            assert_eq!(args.source.path, PathBuf::from("kb.pl"));
            assert_eq!(args.listen.port, 3101);
        }
    }

    #[test]
    fn a_malformed_port_or_host_is_refused_rather_than_defaulted() {
        // A malformed port or host is refused: falling back to the default would mean listening
        // somewhere other than where it was asked to.
        assert!(parse(&["http", "kb.pl", "--port", "nonsense"]).is_err());
        assert!(parse(&["http", "kb.pl", "--port"]).is_err());
        assert!(parse(&["http", "kb.pl", "--port", "70000"]).is_err());
        assert!(parse(&["http", "kb.pl", "--host", "not-an-address"]).is_err());
    }

    #[test]
    fn persistence_is_opt_in_on_every_subcommand() {
        for arguments in [
            vec!["http", "kb.pl", "--persist"],
            vec!["mcp", "kb.pl", "--persist"],
            vec!["check", "kb.pl", "--persist"],
        ] {
            let source = match parse(&arguments).unwrap().command {
                Command::Http(args) => args.source,
                Command::Mcp(args) => args.source,
                Command::Check(args) => args.source,
                Command::Openapi(args) => args.source,
            };
            assert!(source.persist, "{arguments:?}");
            assert_eq!(source.config(), Config::persisting(true));
        }
    }

    #[test]
    fn the_solution_cap_is_bounded_by_default_and_can_be_lifted() {
        // An unbounded default would let a single endless relation exhaust the process, so the
        // bound is on unless it is explicitly removed.
        let source = match parse(&["http", "kb.pl"]).unwrap().command {
            Command::Http(args) => args.source,
            _ => panic!("expected the http subcommand"),
        };
        assert_eq!(
            source.config().max_solutions,
            Some(crate::service::DEFAULT_MAX_SOLUTIONS)
        );

        let source = match parse(&["http", "kb.pl", "--max-solutions", "0"])
            .unwrap()
            .command
        {
            Command::Http(args) => args.source,
            _ => panic!("expected the http subcommand"),
        };
        assert_eq!(source.config().max_solutions, None);

        let source = match parse(&["mcp", "kb.pl", "--max-solutions", "5"])
            .unwrap()
            .command
        {
            Command::Mcp(args) => args.source,
            _ => panic!("expected the mcp subcommand"),
        };
        assert_eq!(source.config().max_solutions, Some(5));

        assert!(parse(&["http", "kb.pl", "--max-solutions", "nonsense"]).is_err());
    }

    #[test]
    fn the_non_serving_subcommands_take_no_socket() {
        assert!(parse(&["check", "kb.pl", "--port", "3000"]).is_err());
        assert!(parse(&["openapi", "kb.pl", "--host", "0.0.0.0"]).is_err());
        assert!(parse(&["check", "kb.pl"]).is_ok());
        assert!(parse(&["openapi", "kb.pl"]).is_ok());
    }

    #[test]
    fn the_log_filter_is_available_to_every_subcommand() {
        assert_eq!(parse(&["http", "kb.pl"]).unwrap().log, "info");
        assert_eq!(
            parse(&["mcp", "kb.pl", "--log", "debug"]).unwrap().log,
            "debug"
        );
        assert_eq!(
            parse(&["check", "kb.pl", "--log", "warn"]).unwrap().log,
            "warn"
        );
    }

    #[test]
    fn static_files_belong_to_http_and_check() {
        let Command::Http(args) = parse(&["http", "kb.pl", "--static", "site"])
            .unwrap()
            .command
        else {
            panic!("expected the http subcommand");
        };
        assert_eq!(args.assets.dir, Some(PathBuf::from("site")));
        assert_eq!(args.assets.static_max_bytes, 64 * 1024 * 1024);

        let Command::Check(args) = parse(&[
            "check",
            "kb.pl",
            "--static",
            "site",
            "--static-max-bytes",
            "1G",
        ])
        .unwrap()
        .command
        else {
            panic!("expected the check subcommand");
        };
        assert_eq!(args.assets.static_max_bytes, 1 << 30);

        // MCP serves no REST, and `openapi` describes only the API.
        assert!(parse(&["mcp", "kb.pl", "--static", "site"]).is_err());
        assert!(parse(&["openapi", "kb.pl", "--static", "site"]).is_err());
        // A limit with nothing to limit is a mistake worth naming.
        assert!(parse(&["http", "kb.pl", "--static-max-bytes", "1M"]).is_err());
        let Command::Http(args) = parse(&["http", "kb.pl"]).unwrap().command else {
            panic!("expected the http subcommand");
        };
        assert_eq!(args.assets.dir, None);
    }

    #[test]
    fn sizes_read_binary_units() {
        assert_eq!(parse_size("1024"), Ok(1024));
        assert_eq!(parse_size("512K"), Ok(512 << 10));
        assert_eq!(parse_size("64MiB"), Ok(64 << 20));
        assert_eq!(parse_size("2g"), Ok(2 << 30));
        assert!(parse_size("M").is_err());
        assert!(parse_size("12 parsecs").is_err());
        assert!(parse_size("99999999999999G").is_err());
    }
}
