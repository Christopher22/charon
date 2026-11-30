//! The transport-neutral core: what a knowledge base makes callable, and how to call it.
//!
//! Both interfaces are built on exactly this — the operations, their schemas, the marshalling
//! and the catalog — but neither wire format lives here. The OpenAPI document belongs to
//! `http`, the MCP tool and resource lists to `mcp`, so that adding or changing one interface
//! cannot reach the other.

mod build;
mod catalog;
mod coerce;
mod collection;
mod marshal;
mod operation;
mod schema;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde_json::{Map, Value};

use crate::prolog::{DynamicPredicate, Interpreter, KnowledgeBase, PrologError};

pub use catalog::{Catalog, CatalogError, DEFAULT_DESCRIPTION, DEFAULT_TITLE, RouteError};
pub use coerce::value_from_text;
pub use collection::{Collection, CollectionError, Column, KeyError};
pub use marshal::TypeMismatch;
pub use operation::{
    ArgumentError, Direction, Docs, Domain, Operation, Origin, Param, Route, UnsupportedPredicate,
    Verb,
};

/// A `Config` shared by the service and every catalog it builds, so the settings a process runs
/// under exist exactly once.
pub type SharedConfig = Arc<Config>;

/// The most solutions one call will collect before reporting itself cut short.
///
/// A bound exists because a knowledge base can describe an endless relation, and collecting one
/// would materialise solutions into a `Vec` forever while holding the machine's lock.
pub const DEFAULT_MAX_SOLUTIONS: usize = 1000;

/// How long one call may run before it is answered as interrupted.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How many queries may be left running past their deadline before the process gives up.
///
/// A query that overruns cannot be stopped — scryer offers no way to interrupt a running goal
/// from outside — so its thread is abandoned, still spinning, and fresh machines take over. Each
/// one costs a core for the rest of the process's life, so after this many the server stops and
/// leaves restarting it to whoever supervises it.
pub const MAX_ABANDONED_QUERIES: usize = 4;

/// Why a server stopped once [`Service::exhausted`] resolved. One sentence, for every transport.
pub const EXHAUSTED: &str = "stopping: too many queries ran past their deadline and are still \
                             running; restart the server";

/// How a [`Service`] should treat its knowledge base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Mirror `assertz`/`retract` changes back into the source file after every call.
    ///
    /// Also the gate on *changing* operations: with this off, a predicate whose name carries a
    /// `put_`/`post_`/`patch_`/`delete_` prefix is withheld entirely rather than being run
    /// against a machine whose changes nobody will write down.
    pub persist: bool,
    /// The most solutions one call may collect, or `None` for no bound.
    pub max_solutions: Option<usize>,
    /// How many machines to answer from, when the knowledge base allows more than one.
    ///
    /// A machine is a mutex, so one machine means every query in the process serialises behind
    /// every other. Ignored for a knowledge base that modifies itself, where a second machine
    /// would simply be wrong.
    pub interpreters: usize,
    /// How long one call may run, or `None` for no deadline.
    ///
    /// The solution cap bounds a goal that keeps answering; this bounds one that never does.
    pub timeout: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            persist: false,
            max_solutions: Some(DEFAULT_MAX_SOLUTIONS),
            interpreters: default_interpreters(),
            timeout: Some(DEFAULT_TIMEOUT),
        }
    }
}

/// How many machines to run by default: enough to use the machine's cores, capped because each
/// one holds a full copy of the knowledge base.
fn default_interpreters() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().min(4))
        .unwrap_or(1)
}

impl Config {
    /// How many machines this configuration actually wants.
    ///
    /// One whenever changes are being written down: `assertz` commits to the machine that ran
    /// it, so a pool would leave the rest of them disagreeing with both it and the file.
    pub fn interpreter_count(&self) -> usize {
        match self.persist {
            true => 1,
            false => self.interpreters.max(1),
        }
    }

    pub fn persisting(persist: bool) -> Self {
        Config {
            persist,
            ..Config::default()
        }
    }
}

/// What a call produced.
///
/// Carries the truncation flag beside the body rather than inside it, so that the exact response
/// schema [`Operation::is_singular`] guarantees is not disturbed by a field that only sometimes
/// applies. Each adapter reports it in its own idiom.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub value: Value,
    /// Whether the solution cap cut the answer short, i.e. there were more solutions to be had.
    pub truncated: bool,
}

/// A condition an adapter places on every catalog this service swaps in.
///
/// The service knows nothing about what an adapter serves besides the catalog, so it cannot tell
/// on its own whether a new revision clashes with it. An adapter that serves something else on
/// the same paths — the HTTP adapter's static files — says so here, and a reload it refuses
/// leaves the previous catalog in place, exactly as a reload that failed to build does.
pub type Admission = Box<dyn Fn(&Catalog) -> Result<(), String> + Send + Sync>;

/// Bundles the knowledge base with the dynamic predicates to mirror back into its source file
/// after every request, when persistence is enabled.
struct Persistence {
    knowledge_base: KnowledgeBase,
    dynamic_predicates: Vec<DynamicPredicate>,
}

impl Persistence {
    fn sync(&mut self, interpreter: &Interpreter) {
        match self
            .knowledge_base
            .persist(interpreter, &self.dynamic_predicates)
        {
            Ok(true) => tracing::debug!(path = %self.knowledge_base.path().display(), "persisted"),
            Ok(false) => {}
            Err(error) => tracing::error!(%error, "failed to persist knowledge base"),
        }
    }
}

/// Owns the interpreter and the current catalog, and answers calls against them.
pub struct Service {
    path: PathBuf,
    /// Bounds how many queries may be in flight at once.
    ///
    /// `spawn_blocking` will happily start hundreds of threads, and every one of them would then
    /// queue behind the same handful of machines. Holding the excess here keeps the waiting in
    /// the runtime, where it costs a task rather than a thread.
    queries: Arc<tokio::sync::Semaphore>,
    /// How many queries were abandoned at their deadline, still running. See
    /// [`MAX_ABANDONED_QUERIES`].
    abandoned: tokio::sync::watch::Sender<usize>,
    /// Shared with every catalog this service builds, so the settings exist once and a reload
    /// cannot rebuild under different ones.
    config: SharedConfig,
    catalog: RwLock<Arc<Catalog>>,
    persistence: Option<Mutex<Persistence>>,
    /// Asked by [`Service::reload`] before a new catalog is swapped in. Set at most once.
    admission: OnceLock<Admission>,
}

impl Service {
    /// Loads a knowledge base and prepares it for serving.
    pub fn new(knowledge_base: KnowledgeBase, config: Config) -> Result<Self, StartupError> {
        let path = knowledge_base.path().to_path_buf();
        // Checked before anything else so that `--persist` against a file nobody may write
        // fails now, rather than after the first `assertz` has already happened.
        if config.persist {
            knowledge_base.ensure_writable().map_err(StartupError::Io)?;
        }
        let config = Arc::new(config);
        let catalog = Catalog::build(&knowledge_base, &config)?;

        let persistence = config.persist.then(|| {
            let dynamic_predicates = knowledge_base.dynamic_predicates();
            Mutex::new(Persistence {
                knowledge_base,
                dynamic_predicates,
            })
        });

        Ok(Service {
            path,
            queries: Arc::new(tokio::sync::Semaphore::new(config.interpreter_count())),
            abandoned: tokio::sync::watch::Sender::new(0),
            catalog: RwLock::new(Arc::new(catalog)),
            config,
            persistence,
            admission: OnceLock::new(),
        })
    }

    /// Convenience for the common case: load `path`, then build the service.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Self, StartupError> {
        Service::new(KnowledgeBase::load(path).map_err(StartupError::Io)?, config)
    }

    /// The current snapshot. Cheap: callers clone an `Arc` and read from it for the whole of a
    /// request without holding a lock.
    pub fn catalog(&self) -> Arc<Catalog> {
        Arc::clone(&self.catalog.read())
    }

    /// The file this service was loaded from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether changes are mirrored back to the source file.
    pub fn is_persisting(&self) -> bool {
        self.persistence.is_some()
    }

    /// Re-reads the knowledge base from disk and swaps in a fresh catalog.
    ///
    /// One method covers three needs that reduce to the same thing — rebuild everything derived
    /// from the source: picking up an edited `.pl` file, moving the catalog's revision on so
    /// adapters re-render their descriptors, and replacing an interpreter whose machine has
    /// become unreliable.
    ///
    /// On failure the existing catalog is left in place, so a bad edit degrades to "the last good
    /// version keeps serving" rather than to a dead server.
    pub fn reload(&self) -> Result<(), StartupError> {
        self.reload_with(|catalog| match self.admission.get() {
            Some(admit) => admit(catalog),
            None => Ok(()),
        })
    }

    /// [`Service::reload`], with `admit` deciding whether the new catalog may be swapped in in
    /// place of the installed [`Admission`].
    ///
    /// `admit` runs after the catalog was built and immediately before it is swapped in, while
    /// the persistence lock is held. Whatever it returns is kept alive across the swap and then
    /// handed back, so an adapter that replaces something of its own in the same step can return
    /// the guard that keeps readers out until both are in place.
    pub fn reload_with<T>(
        &self,
        admit: impl FnOnce(&Catalog) -> Result<T, String>,
    ) -> Result<T, StartupError> {
        let knowledge_base = KnowledgeBase::load(&self.path).map_err(StartupError::Io)?;
        let catalog = Catalog::build(&knowledge_base, &self.config)?;

        // The catalog is swapped while the persistence lock is held, so a query that finishes
        // against the old machine sees either both the old file and the old catalog or both new
        // ones — never the new file with a catalog that still looks current.
        let mut persistence = self
            .persistence
            .as_ref()
            .map(|persistence| persistence.lock());
        let admitted = admit(&catalog).map_err(StartupError::Refused)?;
        if let Some(persistence) = persistence.as_mut() {
            persistence.dynamic_predicates = knowledge_base.dynamic_predicates();
            persistence.knowledge_base = knowledge_base;
        }
        *self.catalog.write() = Arc::new(catalog);
        drop(persistence);
        Ok(admitted)
    }

    /// Installs the condition every later [`Service::reload`] must meet. The current catalog is
    /// not re-checked: the caller has just checked it, before deciding to serve.
    ///
    /// # Errors
    ///
    /// Returns the admission back if one was already installed.
    pub fn set_admission(&self, admission: Admission) -> Result<(), Admission> {
        self.admission.set(admission)
    }

    /// Resolves once so many queries have been abandoned that the process should stop. Never
    /// resolves otherwise.
    pub async fn exhausted(&self) {
        let mut abandoned = self.abandoned.subscribe();
        // The sender lives as long as `self`, so waiting cannot fail.
        let _ = abandoned
            .wait_for(|count| *count >= MAX_ABANDONED_QUERIES)
            .await;
    }

    /// Runs the operation named `name` against `catalog`, with the given typed arguments.
    ///
    /// Blocking: a Prolog query runs for as long as the knowledge base takes, and there is one
    /// machine, so calls serialise. On an async runtime use [`Service::call`] instead, which
    /// moves this onto a blocking thread rather than stalling a worker.
    pub fn call_blocking(
        &self,
        catalog: &Catalog,
        name: &str,
        arguments: &Map<String, Value>,
    ) -> Result<Outcome, CallError> {
        let operation = catalog
            .find(name)
            .ok_or_else(|| CallError::UnknownOperation {
                name: name.to_string(),
            })?;

        // Checked here rather than in either adapter, so that HTTP and MCP refuse the same
        // operations in the same words; and checked before the arguments are validated, so a
        // withheld operation does not describe its own signature to a caller who may not run it.
        if !catalog.is_available(operation) {
            return Err(CallError::Withheld {
                name: name.to_string(),
            });
        }

        let unexpected = operation.unexpected_arguments(arguments.keys());
        if !unexpected.is_empty() {
            return Err(ArgumentError::Unexpected {
                arguments: unexpected.into_iter().cloned().collect(),
            }
            .into());
        }

        let goal = operation.build_goal(arguments)?;
        tracing::debug!(operation = name, %goal, "querying");
        let max_solutions = catalog.config().max_solutions;
        let answers = catalog.interpreter().query_bounded(&goal, max_solutions);

        // Only after an operation that declares a change. A sync compares every dynamic fact
        // with the file, so running it after reads made every read cost time in proportion to
        // the knowledge base. The verb prefix is the same rule that decides whether an operation
        // is exposed at all under `--persist`; an unprefixed predicate that writes anyway has its
        // change written by the next sync, and `Service::stray_writers` names it at startup.
        //
        // Runs regardless of the outcome: `assertz`/`retract` commit to the live machine as soon
        // as they run, even if a later goal in the same query fails or throws.
        //
        // Except when this catalog is no longer the current one. That is a query which outlived
        // its deadline: its caller was told it did not finish, and fresh machines have taken
        // writes since, which syncing this one would overwrite.
        if let Some(persistence) = self
            .persistence
            .as_ref()
            .filter(|_| operation.is_mutating())
        {
            let mut persistence = persistence.lock();
            if self.catalog.read().revision() == catalog.revision() {
                persistence.sync(catalog.interpreter());
            } else {
                tracing::warn!(
                    operation = name,
                    "a query finished after its deadline; its changes are discarded"
                );
            }
        }

        let (answers, truncated) = answers?;
        if truncated {
            tracing::warn!(
                operation = name,
                cap = max_solutions,
                "the solution cap cut this answer short"
            );
        }
        Ok(Outcome {
            value: operation.shape_answers(answers)?,
            truncated,
        })
    }

    /// The predicates behind exposed read-only operations that call `assertz`/`retract`/… in
    /// their own clauses, when persisting. Empty without `--persist`.
    ///
    /// Only an operation with a changing verb prefix syncs the file, so such a predicate's
    /// change reaches the file only when the next changing operation runs. Best effort: a
    /// change made through a helper predicate is not found.
    pub fn stray_writers(&self) -> Vec<String> {
        let Some(persistence) = &self.persistence else {
            return Vec::new();
        };
        let writers = persistence.lock().knowledge_base.direct_writers();
        let catalog = self.catalog();
        let mut stray: Vec<String> = Vec::new();
        for operation in catalog
            .available()
            .filter(|operation| !operation.is_mutating())
        {
            let name = operation.predicate_name();
            let arity = operation.arguments().len();
            let writes = writers
                .iter()
                .any(|(writer, n)| writer == name && *n == arity);
            if writes && !stray.iter().any(|known| known == name) {
                stray.push(name.to_string());
            }
        }
        stray
    }

    /// The keys that more than one row of a collection shares, as `(collection, key)` with the
    /// key as JSON (one value, or an array for a key of several columns).
    ///
    /// Such a member is ambiguous: `GET` answers its first row, `PUT` collapses them all into one
    /// and `DELETE` removes them all. Worth saying at startup rather than discovering on a write.
    pub fn shared_keys(&self) -> Vec<(String, Value)> {
        let catalog = self.catalog();
        let mut shared = Vec::new();
        for collection in catalog.collections() {
            let Ok(outcome) =
                self.call_blocking(&catalog, &collection.list_operation(), &Map::new())
            else {
                continue;
            };
            let Value::Array(rows) = outcome.value else {
                continue;
            };
            let keys: Vec<&String> = collection.key().map(|column| &column.name).collect();
            let key_of = |row: &Value| -> Value {
                let parts: Vec<Value> = match row {
                    // Several columns answer as an object; a single column, bare.
                    Value::Object(columns) => keys
                        .iter()
                        .map(|name| columns.get(*name).cloned().unwrap_or(Value::Null))
                        .collect(),
                    bare => vec![bare.clone()],
                };
                match <[Value; 1]>::try_from(parts) {
                    Ok([only]) => only,
                    Err(parts) => Value::Array(parts),
                }
            };
            let mut seen: Vec<Value> = Vec::new();
            for key in rows.iter().map(key_of) {
                if seen.contains(&key) {
                    if !shared.contains(&(collection.name().to_string(), key.clone())) {
                        shared.push((collection.name().to_string(), key));
                    }
                } else {
                    seen.push(key);
                }
            }
        }
        shared
    }

    /// Every value in `domain`, asked of the live knowledge base.
    ///
    /// Answered per request rather than from a cache because a `dynamic` domain changes as facts
    /// are asserted, and a completion list that is stale is worse than none.
    pub async fn domain_values(
        self: Arc<Self>,
        catalog: Arc<Catalog>,
        domain: Domain,
    ) -> Vec<Value> {
        self.run_blocking("completion", move || catalog.domain_values(&domain))
            .await
            .unwrap_or_default()
    }

    /// [`Service::call_blocking`], moved off the async runtime's worker threads.
    ///
    /// A knowledge base can take arbitrarily long to answer — recursion over a large fact base,
    /// a deep search — and running that inside a task blocks a tokio worker for the duration.
    /// With a small worker pool, a handful of slow queries is enough to stop the server
    /// answering anything at all, including `/openapi.json`.
    pub async fn call(
        self: Arc<Self>,
        catalog: Arc<Catalog>,
        name: String,
        arguments: Map<String, Value>,
    ) -> Result<Outcome, CallError> {
        let service = Arc::clone(&self);
        let label = name.clone();
        self.run_blocking(&label, move || {
            service.call_blocking(&catalog, &name, &arguments)
        })
        .await?
    }

    /// Runs `job` on a blocking thread, within the deadline.
    ///
    /// The permit is held here, by the waiting task, and not by the job: a job abandoned at its
    /// deadline keeps its thread, but must not keep a slot that every later query waits for.
    async fn run_blocking<T: Send + 'static>(
        self: &Arc<Self>,
        label: &str,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, CallError> {
        let permit = Arc::clone(&self.queries).acquire_owned().await;
        let task = tokio::task::spawn_blocking(job);
        let finished = match self.config.timeout {
            Some(limit) => tokio::time::timeout(limit, task).await.ok(),
            None => Some(task.await),
        };
        drop(permit);

        match finished {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => {
                tracing::error!(%error, operation = label, "the query task did not finish");
                Err(CallError::Interrupted)
            }
            None => {
                self.abandon(label).await;
                Err(CallError::Interrupted)
            }
        }
    }

    /// Gives up on a query that overran its deadline: its thread is left running, and the
    /// machine it holds is replaced by reloading, so later queries do not queue behind it.
    ///
    /// Without `--persist`, the reload starts from the file, so facts asserted at runtime are
    /// lost; with it, the file already holds every change up to the last call that finished.
    async fn abandon(self: &Arc<Self>, label: &str) {
        let mut abandoned = 0;
        self.abandoned.send_modify(|count| {
            *count += 1;
            abandoned = *count;
        });
        tracing::error!(
            operation = label,
            timeout = ?self.config.timeout,
            abandoned,
            limit = MAX_ABANDONED_QUERIES,
            "a query did not finish in time; its thread is abandoned and the knowledge base reloaded"
        );
        // At the limit the process is about to stop; rebuilding the machines first would only
        // delay this answer, perhaps past the shutdown grace period.
        if abandoned >= MAX_ABANDONED_QUERIES {
            return;
        }
        let service = Arc::clone(self);
        match tokio::task::spawn_blocking(move || service.reload()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(
                %error,
                "could not reload after a timeout; the stuck machine is still serving"
            ),
            Err(error) => tracing::error!(%error, "could not reload after a timeout"),
        }
    }
}

impl fmt::Debug for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Service")
            .field("path", &self.path)
            .field("persisting", &self.is_persisting())
            .finish_non_exhaustive()
    }
}

/// Why the server could not start.
#[derive(Debug)]
pub enum StartupError {
    /// The source file could not be read, or could not be written when `--persist` asked for it.
    Io(crate::prolog::Error),
    /// The source loaded, but does not describe a coherent set of operations.
    Catalog(CatalogError),
    /// The catalog is sound, but an adapter refused it: it clashes with something else the
    /// adapter serves. See [`Admission`].
    Refused(String),
}

impl From<CatalogError> for StartupError {
    fn from(error: CatalogError) -> Self {
        StartupError::Catalog(error)
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartupError::Io(error) => write!(f, "{error}"),
            StartupError::Catalog(error) => write!(f, "{error}"),
            StartupError::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StartupError::Io(error) => Some(error),
            StartupError::Catalog(error) => Some(error),
            StartupError::Refused(_) => None,
        }
    }
}

/// Why a call could not be answered.
#[derive(Debug)]
pub enum CallError {
    UnknownOperation {
        name: String,
    },
    /// The operation exists and is well-formed, but this process declines to run it: it changes
    /// the knowledge base and was started without `--persist`.
    Withheld {
        name: String,
    },
    Argument(ArgumentError),
    Prolog(PrologError),
    /// The query task was cancelled or panicked. Not a caller's fault, and not retryable by
    /// changing the request.
    Interrupted,
}

impl From<ArgumentError> for CallError {
    fn from(error: ArgumentError) -> Self {
        CallError::Argument(error)
    }
}

impl From<PrologError> for CallError {
    fn from(error: PrologError) -> Self {
        CallError::Prolog(error)
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::UnknownOperation { name } => write!(f, "unknown predicate: {name}"),
            // The one place this sentence is written. Both adapters quote it, so a caller reading
            // a tool error and a developer reading a 403 body are told the same thing.
            CallError::Withheld { name } => write!(
                f,
                "`{name}` changes the knowledge base, which this server was started without \
                 `--persist` to allow; restart it with `--persist` to expose it"
            ),
            CallError::Argument(error) => write!(f, "{error}"),
            CallError::Prolog(error) => write!(f, "{error}"),
            CallError::Interrupted => write!(f, "the query did not finish"),
        }
    }
}

impl std::error::Error for CallError {}
