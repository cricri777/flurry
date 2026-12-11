mod collect;
mod config;
mod detail;
mod modes;
mod session;
mod store;
mod trace;
mod ui;

use clap::{Args, Parser, Subcommand, ValueEnum};
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use detail::chain;
use flurry_graph::{Access, Graph};
use modes::{Focus, Key, LogView, Mode, Picker, State, SyncStatus, Tab, handle_key};
use serde_json::{Value, json};
use session::Session;
use std::io::{Write, stdout};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};
use store::{Entity, Store, Table};
use tokio::sync::oneshot;

#[derive(Parser)]
#[command(
    version,
    about = "Local-first Snowflake RBAC explorer (work in progress)"
)]
struct Cli {
    /// Color theme of the TUI [default: `theme` in the config file, else terminal].
    #[arg(long, env = "FLURRY_THEME", value_enum)]
    theme: Option<ui::ThemeName>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Collect the metadata of a Snowflake profile, replacing what was stored for it.
    Sync(Profile),
    /// Re-read one user, role or warehouse (or all of them with --all) into the profile's data.
    Refresh {
        #[arg(value_enum, requires = "name")]
        kind: Option<Kind>,
        /// Exact name of the entity.
        #[arg(requires = "kind")]
        name: Option<String>,
        /// Refresh every user, role and warehouse stored for the profile.
        #[arg(long, conflicts_with = "kind", required_unless_present = "kind")]
        all: bool,
        #[command(flatten)]
        profile: Profile,
    },
    /// Show a synced profile and the freshness of each dataset.
    Status(Profile),
    /// List the synced profiles.
    Profiles {
        #[arg(short, long, value_enum, default_value = "table")]
        format: Format,
    },
    /// Delete the local data of the given profiles, or of all of them with --all.
    Delete {
        /// Profile names to delete (see `flurry profiles`).
        #[arg(required_unless_present = "all")]
        profiles: Vec<String>,
        /// Delete every profile's data.
        #[arg(long, conflicts_with = "profiles")]
        all: bool,
    },
    /// Check the Snowflake connection.
    Connection {
        #[command(subcommand)]
        action: ConnectionCmd,
    },
    /// Explain, offline, how a user reaches a privilege on a warehouse.
    Access {
        user: String,
        warehouse: String,
        #[arg(long, default_value = "USAGE")]
        privilege: String,
        #[arg(short, long, value_enum, default_value = "table")]
        format: Format,
        #[command(flatten)]
        profile: Profile,
    },
    /// Local users of a synced profile.
    Users {
        #[command(subcommand)]
        action: ListCmd,
    },
    /// Local roles of a synced profile.
    Roles {
        #[command(subcommand)]
        action: RolesCmd,
    },
    /// Local warehouses of a synced profile.
    Warehouses {
        #[command(subcommand)]
        action: ListCmd,
    },
}

#[derive(Subcommand)]
enum ConnectionCmd {
    Test(Profile),
}

#[derive(Subcommand)]
enum ListCmd {
    /// List entities of a synced profile.
    List(ListArgs),
}

#[derive(Subcommand)]
enum RolesCmd {
    /// List roles of a synced profile.
    List(ListArgs),
    /// List the roles a role inherits, directly or transitively.
    Inherits {
        /// Exact role name; unquoted names are upper-cased like in Snowflake.
        role: String,
        /// List the roles that inherit it instead.
        #[arg(short, long)]
        inverse: bool,
        #[arg(short, long, value_enum, default_value = "table")]
        format: Format,
        #[command(flatten)]
        profile: Profile,
    },
}

#[derive(Args)]
struct Profile {
    /// Connection name from the Snowflake config; offline commands default to the profile synced last.
    #[arg(short, long)]
    profile: Option<String>,
}

// Opens the store on the given synced profile, or on the one synced last.
fn open(p: &Profile) -> Result<Store, String> {
    let mut store = Store::open()?;
    store.view(p.profile.clone());
    Ok(store)
}

#[derive(Args)]
struct ListArgs {
    /// Case-insensitive name filter.
    #[arg(short, long, default_value = "")]
    search: String,
    #[arg(short, long, value_enum, default_value = "table")]
    format: Format,
    #[command(flatten)]
    profile: Profile,
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    User,
    Role,
    Warehouse,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Table,
    Json,
    Csv,
}

/// Joins cells into one RFC 4180 line, quoting cells that contain a comma, quote or newline.
fn csv_line(cells: &[String]) -> String {
    let cells: Vec<String> = cells
        .iter()
        .map(|c| {
            if c.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", c.replace('"', "\"\""))
            } else {
                c.clone()
            }
        })
        .collect();
    cells.join(",")
}

fn print_table(t: &Table, format: Format) {
    match format {
        Format::Json => {
            let rows: Vec<Value> = t
                .rows
                .iter()
                .map(|r| {
                    Value::Object(
                        t.headers
                            .iter()
                            .cloned()
                            .zip(
                                r.iter()
                                    .map(|c| if c.is_empty() { Value::Null } else { json!(c) }),
                            )
                            .collect(),
                    )
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&rows).unwrap_or_default()
            );
        }
        Format::Csv => {
            println!("{}", csv_line(&t.headers));
            for r in &t.rows {
                println!("{}", csv_line(r));
            }
        }
        Format::Table => {
            let widths: Vec<usize> = (0..t.headers.len())
                .map(|i| {
                    t.rows
                        .iter()
                        .map(|r| r[i].chars().count())
                        .chain([t.headers[i].len()])
                        .max()
                        .unwrap_or(0)
                })
                .collect();
            let line = |cells: &[String]| {
                let parts: Vec<String> = cells
                    .iter()
                    .zip(&widths)
                    .map(|(c, w)| format!("{c:<w$}"))
                    .collect();
                println!("{}", parts.join("  ").trim_end());
            };
            line(&t.headers);
            for r in &t.rows {
                line(r);
            }
        }
    }
}

async fn connect(profile: Option<&str>) -> Result<Session, String> {
    Session::connect(&config::load(profile)?, &|line| eprintln!("{line}"), true).await
}

async fn collect_snapshot(
    profile: Option<&str>,
    log: &(dyn Fn(&str) + Send + Sync),
    can_prompt: bool,
) -> Result<collect::Snapshot, String> {
    trace::enable();
    let started = Instant::now();
    let name = profile.unwrap_or(DEFAULT_PROFILE);
    trace::line(&format!("sync start profile={name}"));
    let result = async {
        let session = Session::connect(&config::load(profile)?, log, can_prompt).await?;
        collect::collect(&session, log, &|_| {}).await
    }
    .await;
    trace_end(name, started, &result);
    result
}

fn trace_end(profile: &str, started: Instant, result: &Result<collect::Snapshot, String>) {
    let outcome = match result {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("failed: {e}"),
    };
    trace::line(&format!(
        "sync end profile={profile} total={} {outcome}",
        trace::secs(started.elapsed())
    ));
}

// Times a local step, which a reload spends besides the Snowflake queries.
fn timed<T>(what: &str, step: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = step();
    trace::line(&format!("{what} {}", trace::secs(started.elapsed())));
    out
}

// Name a sync without `-p` is stored under.
const DEFAULT_PROFILE: &str = "default";

fn summary(profile: &str, snap: &collect::Snapshot) -> Vec<String> {
    let mut lines = vec![format!(
        "Profile {profile} synced (account {}, role {})",
        snap.fingerprint, snap.active_role
    )];
    for d in &snap.datasets {
        lines.push(match &d.error {
            None => format!("  {:<22} {}", d.name, d.rows),
            Some(err) => format!("  {:<22} FAILED: {err}", d.name),
        });
    }
    lines
}

async fn sync(p: &Profile) -> Result<(), String> {
    let profile = p.profile.as_deref();
    let snap = collect_snapshot(profile, &|line| eprintln!("{line}"), true).await?;
    let name = profile.unwrap_or(DEFAULT_PROFILE);
    let mut store = Store::open()?;
    timed("save snapshot", || store.save(name, &snap))?;
    for line in summary(name, &snap) {
        println!("{line}");
    }
    if snap.datasets.iter().any(|d| d.error.is_some()) {
        return Err(
            "profile synced, but some datasets failed; their data is unknown, not empty.".into(),
        );
    }
    Ok(())
}

async fn refresh(kind: Option<Kind>, name: Option<String>, p: &Profile) -> Result<(), String> {
    let mut store = Store::open()?;
    let profile = p.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
    store.view(Some(profile.to_string()));
    let latest = store.latest()?.ok_or(store::NOT_SYNCED)?;
    let all = kind.is_none();
    let targets: Vec<(Entity, String)> = match (kind, name) {
        (Some(k), Some(n)) => vec![(entity_of(k), n)],
        _ => {
            let mut all = Vec::new();
            for entity in [Entity::Users, Entity::Roles, Entity::Warehouses] {
                for row in store.list(entity, "")?.rows {
                    all.push((entity, row.into_iter().next().unwrap_or_default()));
                }
            }
            all
        }
    };
    let session = connect(p.profile.as_deref()).await?;
    let identity = session.query(collect::IDENTITY_SQL).await?;
    collect::ensure_same_account(&latest.rows[0][4], &collect::fingerprint(&identity))?;
    let (mut totals, mut skipped): (Vec<collect::Dataset>, usize) = (Vec::new(), 0);
    for (entity, name) in &targets {
        let mut snap = match collect::refresh(&session, *entity, name).await {
            Ok(s) => s,
            Err(e) if all && e.ends_with(collect::NOT_FOUND) => {
                eprintln!("Skipped {e}");
                skipped += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        if all {
            // One dataset row per kind instead of one per entity, so `status` stays short.
            let total = format!("refresh all {}", label_of(*entity));
            for d in snap.datasets.drain(..) {
                match totals.iter_mut().find(|t| t.name == total) {
                    Some(t) => {
                        t.rows += d.rows;
                        t.collected_at = d.collected_at;
                    }
                    None => totals.push(collect::Dataset {
                        name: total.clone(),
                        ..d
                    }),
                }
            }
        }
        store.refresh(*entity, name, &snap)?;
        println!("Refreshed {name} in profile {profile}");
        for d in &snap.datasets {
            println!("  {:<30} {}", d.name, d.rows);
        }
    }
    for t in totals {
        println!("  {:<30} {}", t.name, t.rows);
        store.record(t)?;
    }
    if skipped > 0 {
        return Err(format!(
            "{skipped} of {} entities were skipped; run `flurry sync` to drop them",
            targets.len()
        ));
    }
    Ok(())
}

fn label_of(entity: Entity) -> &'static str {
    match entity {
        Entity::Users => "users",
        Entity::Roles => "roles",
        Entity::Warehouses => "warehouses",
    }
}

fn entity_of(kind: Kind) -> Entity {
    match kind {
        Kind::User => Entity::Users,
        Kind::Role => Entity::Roles,
        Kind::Warehouse => Entity::Warehouses,
    }
}

fn status(p: &Profile) -> Result<(), String> {
    let store = open(p)?;
    let Some(latest) = store.latest()? else {
        println!("{}", store::NOT_SYNCED);
        return Ok(());
    };
    let r = &latest.rows[0];
    println!(
        "Profile '{}' (account {}, role {}) synced {} UTC",
        r[0], r[1], r[2], r[3]
    );
    if !r[4].is_empty() {
        println!("Account {}", r[4]);
    }
    println!();
    print_table(&store.datasets()?, Format::Table);
    Ok(())
}

fn profiles(format: Format) -> Result<(), String> {
    print_table(&Store::open()?.profiles()?, format);
    Ok(())
}

fn delete(profiles: &[String], all: bool) -> Result<(), String> {
    let count = Store::open()?.delete((!all).then_some(profiles))?;
    println!("Deleted {count} profile(s).");
    Ok(())
}

async fn connection_test(p: &Profile) -> Result<(), String> {
    let session = connect(p.profile.as_deref()).await?;
    let id = session.query(collect::IDENTITY_SQL).await?;
    println!("{:<12} {}", "fingerprint", collect::fingerprint(&id));
    let r = session
        .query("SELECT CURRENT_USER() AS USER, CURRENT_ROLE() AS ROLE, CURRENT_WAREHOUSE() AS WAREHOUSE")
        .await?;
    for c in &r.cols {
        println!("{c:<12} {}", r.get(0, c).unwrap_or_default());
    }
    Ok(())
}

/// Resolves a typed name like Snowflake does: `"Name"` is taken as is, an unquoted name is upper-cased.
fn ident(name: &str) -> String {
    match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => name.to_uppercase(),
    }
}

/// One row per path (or one row without path), each carrying the verdict and the completeness note.
fn access_table(verdict: &str, paths: &[flurry_graph::AccessPath], note: Option<&str>) -> Table {
    let row = |path: String, implicit: String| {
        vec![
            verdict.to_string(),
            path,
            implicit,
            note.unwrap_or_default().to_string(),
        ]
    };
    let rows = if paths.is_empty() {
        vec![row(String::new(), String::new())]
    } else {
        paths
            .iter()
            .map(|p| row(chain(p), p.implicit.to_string()))
            .collect()
    };
    let headers = ["result", "path", "implicit", "note"]
        .map(String::from)
        .to_vec();
    Table { headers, rows }
}

fn access(
    user: &str,
    warehouse: &str,
    privilege: &str,
    format: Format,
    p: &Profile,
) -> Result<(), String> {
    let (user, warehouse) = (&ident(user), &ident(warehouse));
    let store = open(p)?;
    for (entity, name, label) in [
        (Entity::Users, user, "user"),
        (Entity::Warehouses, warehouse, "warehouse"),
    ] {
        if !store.has(entity, name)? {
            return Err(format!("{label} '{name}' is not in the synced data"));
        }
    }
    let result = store
        .graph()?
        .access(&store.roles_of(user)?, warehouse, privilege);
    let (verdict, paths, note) = match &result {
        Access::Granted { paths, truncated } => (
            "ACCESS",
            paths.as_slice(),
            truncated.then_some("more paths exist".to_string()),
        ),
        Access::NoKnownAccess => ("NO ACCESS", [].as_slice(), None),
        Access::Unknown { missing } => (
            "UNKNOWN / INCOMPLETE",
            [].as_slice(),
            Some(format!("not collected: {}", missing.join(", "))),
        ),
    };
    match format {
        Format::Csv => print_table(&access_table(verdict, paths, note.as_deref()), format),
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "user": user, "warehouse": warehouse, "privilege": privilege.to_uppercase(),
                "result": verdict, "note": note,
                "paths": paths
                    .iter()
                    .map(|p| json!({"implicit": p.implicit, "roles": p.roles}))
                    .collect::<Vec<_>>(),
            }))
            .unwrap_or_default()
        ),
        Format::Table => {
            println!(
                "{verdict}: {user} {} on {warehouse}",
                privilege.to_uppercase()
            );
            if let Some(n) = note {
                println!("  {n}");
            }
            for p in paths {
                println!("  {user} -> {}", chain(p));
            }
        }
    }
    Ok(())
}

fn inherits(role: &str, inverse: bool, format: Format, p: &Profile) -> Result<(), String> {
    let role = ident(role);
    let store = open(p)?;
    if !store.has(Entity::Roles, &role)? {
        return Err(format!("role '{role}' is not in the synced data"));
    }
    let graph = store.graph()?;
    let roles = if inverse {
        graph.inheriting_roles(&role)
    } else {
        graph.inherited_roles(&role)
    };
    if !graph.role_edges_complete() {
        eprintln!(
            "UNKNOWN / INCOMPLETE: role_edges was not collected, so this list may be missing roles."
        );
    }
    let table = Table {
        headers: vec!["role".into()],
        rows: roles.into_iter().map(|r| vec![r]).collect(),
    };
    print_table(&table, format);
    Ok(())
}

fn list(entity: Entity, a: &ListArgs) -> Result<(), String> {
    print_table(&open(&a.profile)?.list(entity, &a.search)?, a.format);
    Ok(())
}

// The flag or env var wins over the config file.
fn theme(flag: Option<ui::ThemeName>) -> Result<ui::ThemeName, String> {
    if let Some(t) = flag {
        return Ok(t);
    }
    let Some(path) = config::settings_path() else {
        return Ok(ui::ThemeName::default());
    };
    match config::setting(&path, "theme")? {
        None => Ok(ui::ThemeName::default()),
        Some(n) => ui::ThemeName::from_str(&n, true).map_err(|e| format!("{path:?}: theme: {e}")),
    }
}

async fn tui(flag: Option<ui::ThemeName>) -> Result<(), String> {
    let theme = theme(flag)?;
    let mut store = Store::open()?;
    let mut graph = load_graph(&store);
    let mut s = State::new(Tab::Roles);
    match store.latest()? {
        Some(latest) => s.profile = latest.rows[0][0].clone(),
        None => s.notice = Some("Nothing synced yet: press R to sync".into()),
    }
    let theme = ui::Theme::new(theme);
    enter_terminal().map_err(|e| e.to_string())?;
    let _guard = TermGuard;
    run_tui(&mut store, &mut graph, s, &theme)
        .await
        .map_err(|e| e.to_string())
}

// The graph of the shown profile, built on another thread so the queries of the next frame run meanwhile.
type LazyGraph = LazyLock<Result<Graph, String>, Box<dyn FnOnce() -> Result<Graph, String>>>;

fn load_graph(store: &Store) -> LazyGraph {
    let loading = store.graph_in_background();
    LazyLock::new(Box::new(move || {
        loading
            .join()
            .map_err(|_| "building the graph panicked".to_string())?
    }))
}

fn enter_terminal() -> std::io::Result<()> {
    terminal::enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, crossterm::cursor::Hide)
}

fn leave_terminal() {
    let _ = execute!(stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

// Restores the terminal however the TUI loop exits, including on errors.
struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        leave_terminal();
    }
}

enum SyncMsg {
    Line(String),
    /// Users, roles and warehouses, sent before the grants are collected.
    Listed(Box<collect::Snapshot>),
    Done(Result<Box<collect::Snapshot>, String>),
}

struct RunningSync {
    task: tokio::task::JoinHandle<()>,
    rx: mpsc::Receiver<SyncMsg>,
    /// Dropping it cancels the sync.
    cancel: oneshot::Sender<()>,
}

// Like `collect_snapshot`, but stops the login or the statement in flight once `cancel` resolves.
async fn collect_cancellable(
    profile: &str,
    log: &(dyn Fn(&str) + Send + Sync),
    listed: &(dyn Fn(&collect::Snapshot) + Sync),
    mut cancel: oneshot::Receiver<()>,
) -> Result<collect::Snapshot, String> {
    const CANCELLED: &str = "Sync cancelled";
    let connection = config::load(Some(profile))?;
    let session = tokio::select! {
        _ = &mut cancel => return Err(CANCELLED.into()),
        session = Session::connect(&connection, log, false) => session?,
    };
    tokio::select! {
        _ = cancel => {
            session.abort().await;
            Err(CANCELLED.into())
        }
        snapshot = collect::collect(&session, log, listed) => snapshot,
    }
}

fn start_sync(profile: String) -> RunningSync {
    let (tx, rx) = mpsc::channel();
    let (cancel, cancelled) = oneshot::channel();
    let task = tokio::spawn(async move {
        let log_tx = tx.clone();
        let log = move |line: &str| {
            let _ = log_tx.send(SyncMsg::Line(line.to_string()));
        };
        let listed_tx = tx.clone();
        let listed = move |snap: &collect::Snapshot| {
            let _ = listed_tx.send(SyncMsg::Listed(Box::new(snap.clone())));
        };
        trace::enable();
        let started = Instant::now();
        trace::line(&format!("sync start profile={profile}"));
        let result = collect_cancellable(&profile, &log, &listed, cancelled).await;
        trace_end(&profile, started, &result);
        let result = result.map(Box::new);
        let _ = tx.send(SyncMsg::Done(result));
    });
    RunningSync { task, rx, cancel }
}

fn drain_sync(
    rx: &mpsc::Receiver<SyncMsg>,
    s: &mut State,
    store: &mut Store,
    graph: &mut LazyGraph,
) -> std::io::Result<(bool, bool)> {
    let (mut any, mut done) = (false, false);
    while let Ok(msg) = rx.try_recv() {
        any = true;
        let Some(status) = s.sync_status.as_mut() else {
            continue;
        };
        match msg {
            SyncMsg::Line(line) => status.log(line),
            SyncMsg::Listed(snap) => {
                match timed("save lists", || store.save_listed(&status.profile, &snap)) {
                    Ok(()) => {
                        store.view(Some(status.profile.clone()));
                        s.profile = status.profile.clone();
                        *graph = load_graph(store);
                        status.lines.push(
                            "Users, roles and warehouses are ready to browse; grants follow".into(),
                        );
                    }
                    Err(e) => status
                        .lines
                        .push(format!("Could not show the lists yet: {e}")),
                }
            }
            SyncMsg::Done(result) => {
                let saved = result.and_then(|snap| {
                    timed("save snapshot", || store.save(&status.profile, &snap))?;
                    Ok(snap)
                });
                let ok = saved.is_ok();
                let mut clean = ok;
                let notice = match saved {
                    Ok(snap) => {
                        status.lines.extend(summary(&status.profile, &snap));
                        store.view(Some(status.profile.clone()));
                        s.profile = status.profile.clone();
                        *graph = load_graph(store);
                        let partial = snap.datasets.iter().any(|d| d.error.is_some());
                        clean = !partial;
                        format!(
                            "Sync {} done{}  T log",
                            status.profile,
                            if partial {
                                " (some datasets failed)"
                            } else {
                                ""
                            }
                        )
                    }
                    Err(e) => {
                        status.lines.push(format!("Failed: {e}"));
                        let first = e.lines().next().unwrap_or_default();
                        format!("Sync {} failed: {first}", status.profile)
                    }
                };
                status.finish(ok);
                // A clean sync closes its window; a failed or partial one stays open to be read.
                if !status.shown || clean {
                    s.sync_status = None;
                    s.notice = Some(notice);
                }
                done = true;
            }
        }
    }
    Ok((any, done))
}

fn key_is_picker_request(s: &State, key: Key) -> bool {
    s.mode == Mode::Normal
        && s.picker.is_none()
        && s.log.is_none()
        && s.sync_status.is_none()
        && matches!(key, Key::Char('R'))
}

fn open_picker(s: &mut State) {
    s.notice = None;
    match config::profiles() {
        Ok((profiles, cursor)) if !profiles.is_empty() => {
            s.picker = Some(Picker {
                profiles,
                cursor,
                view: false,
            })
        }
        Ok(_) => {
            s.notice = Some("No Snowflake connections found; see docs/getting-started.md".into())
        }
        Err(e) => s.notice = Some(e.lines().next().unwrap_or_default().to_string()),
    }
}

// Opens the picker over the synced profiles, on the one being shown.
fn open_view_picker(s: &mut State, store: &Store) -> Result<(), String> {
    let rows = store.profiles()?.rows;
    let profiles: Vec<String> = rows.into_iter().map(|mut r| r.swap_remove(0)).collect();
    if profiles.is_empty() {
        s.notice = Some("Nothing synced yet: press R to sync".into());
        return Ok(());
    }
    let cursor = profiles.iter().position(|p| *p == s.profile).unwrap_or(0);
    s.notice = None;
    s.picker = Some(Picker {
        profiles,
        cursor,
        view: true,
    });
    Ok(())
}

// The value of the selected row: the list name, or the detail line's linked name, grant type, field value or granted object.
fn yank_text(s: &State, items: &[String], lines: &[detail::Line]) -> Option<String> {
    if s.focus == Focus::List {
        return items.get(s.cursor()).cloned();
    }
    let line = lines.get(s.scroll)?;
    let text = match (&line.link, &line.fold) {
        (Some(link), _) => link.name.as_str(),
        (_, Some(fold)) => fold.as_str(),
        _ => line
            .text
            .split_once(": ")
            .or_else(|| line.text.split_once(" on "))
            .map_or(line.text.as_str(), |kv| kv.1),
    };
    Some(text.trim().to_string()).filter(|t| !t.is_empty())
}

// OSC 52 asks the terminal to copy, so it also works over SSH and tmux.
fn osc52(text: &str) -> String {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            b64.push(if i <= chunk.len() {
                B64[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    format!("\x1b]52;c;{b64}\x07")
}

async fn run_tui(
    store: &mut Store,
    graph: &mut LazyGraph,
    mut s: State,
    theme: &ui::Theme,
) -> std::io::Result<()> {
    let mut running: Option<RunningSync> = None;
    // Cancelled syncs that may still be telling Snowflake to stop.
    let mut stopping = Vec::new();
    // An event read ahead while dropping key repeats.
    let mut queued: Option<Event> = None;
    while !s.quit {
        if let Some(sync) = &running {
            let (_, done) = drain_sync(&sync.rx, &mut s, store, graph)?;
            if done {
                running = None;
            }
        }
        let entity = match s.tab {
            Tab::Users => Entity::Users,
            Tab::Roles => Entity::Roles,
            Tab::Warehouses => Entity::Warehouses,
        };
        let table = store
            .list(entity, &s.filter)
            .map_err(std::io::Error::other)?;
        let items: Vec<String> = table.rows.iter().map(|r| r[0].clone()).collect();
        if s.goto.is_some() {
            // A failed jump goes back to the previous view, which needs its own list.
            s.resolve(&items);
            continue;
        }
        let cursor = s.cursor().min(items.len().saturating_sub(1));
        s.cursors[s.tab.index()] = cursor;
        let lines = match table.rows.get(cursor) {
            Some(row) => detail::lines(
                store,
                || graph.as_ref().map_err(String::clone),
                entity,
                &table,
                row,
                &s.expanded,
                &s.detail_filter,
            )
            .map_err(std::io::Error::other)?,
            None => Vec::new(),
        };
        let detail: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        s.hits = (0..detail.len())
            .filter(|&i| detail::is_match(&detail[i], &s.detail_filter))
            .collect();
        let (w, h) = terminal::size()?;
        let out = ui::render(&items, &detail, &mut s, w as usize, h as usize, theme);
        // Overwrite in place instead of clearing the screen, so the spinner does not flicker.
        execute!(stdout(), crossterm::cursor::MoveTo(0, 0))?;
        print!("{}", out.replace("\r\n", "\x1b[K\r\n"));
        execute!(
            stdout(),
            terminal::Clear(terminal::ClearType::UntilNewLine),
            terminal::Clear(terminal::ClearType::FromCursorDown)
        )?;
        stdout().flush()?;
        if queued.is_none() && running.is_some() && !event::poll(Duration::from_millis(100))? {
            s.tick = s.tick.wrapping_add(1);
            continue;
        }
        let ev = match queued.take() {
            Some(ev) => ev,
            None => event::read()?,
        };
        let Event::Key(k) = ev else {
            continue;
        };
        let key = match k.code {
            KeyCode::Char('o') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::Back,
            KeyCode::Char('d') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::HalfDown,
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::HalfUp,
            KeyCode::Char('f') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::PageDown,
            KeyCode::Char('b') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::PageUp,
            KeyCode::Char('w') if k.modifiers.contains(KeyModifiers::CONTROL) => Key::DeleteWord,
            KeyCode::Char(c) => Key::Char(c),
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::Tab => Key::Tab,
            KeyCode::BackTab => Key::BackTab,
            KeyCode::Esc => Key::Esc,
            KeyCode::Enter => Key::Enter,
            KeyCode::Backspace => Key::Backspace,
            _ => continue,
        };
        // Held-key repeats queue up while a frame renders; drop them so the cursor stops with the key.
        if matches!(key, Key::Up | Key::Down | Key::Char('j' | 'k')) {
            while event::poll(Duration::ZERO)? {
                match event::read()? {
                    Event::Key(next) if next.code == k.code && next.modifiers == k.modifiers => {}
                    other => {
                        queued = Some(other);
                        break;
                    }
                }
            }
        }
        let size = if s.focus == Focus::Detail {
            detail.len()
        } else {
            items.len()
        };
        if key_is_picker_request(&s, key) {
            open_picker(&mut s);
            continue;
        }
        if s.mode == Mode::Normal
            && s.picker.is_none()
            && s.log.is_none()
            && !s.sync_status.as_ref().is_some_and(|st| st.shown)
            && matches!(key, Key::Char('P'))
        {
            open_view_picker(&mut s, store).map_err(std::io::Error::other)?;
            continue;
        }
        if s.mode == Mode::Normal
            && s.picker.is_none()
            && s.log.is_none()
            && !s.sync_status.as_ref().is_some_and(|st| st.shown)
            && matches!(key, Key::Char('y'))
        {
            s.notice = Some(match yank_text(&s, &items, &lines) {
                Some(text) => {
                    write!(stdout(), "{}", osc52(&text))?;
                    stdout().flush()?;
                    format!("Copied {text}")
                }
                None => "Nothing to copy".into(),
            });
            continue;
        }
        if s.mode == Mode::Normal
            && s.picker.is_none()
            && s.log.is_none()
            && !s.sync_status.as_ref().is_some_and(|st| st.shown)
            && matches!(key, Key::Char('T'))
        {
            let timings = trace::last_run();
            if timings.is_empty() {
                s.notice = Some("No sync timings yet: press R to sync".into());
            } else {
                s.notice = None;
                s.log = Some(LogView::new(timings));
            }
            continue;
        }
        let line = lines.get(s.scroll);
        s = handle_key(s, key, size, ui::list_rows(h as usize), line);
        if s.sync_status.is_none()
            && let Some(RunningSync { task, cancel, .. }) = running.take()
        {
            drop(cancel);
            stopping.push(task);
        }
        if let Some(profile) = s.view.take() {
            store.view(Some(profile.clone()));
            *graph = load_graph(store);
            let tab = s.tab;
            s = State::new(tab);
            s.notice = Some(format!("Showing profile {profile}"));
            s.profile = profile;
        }
        if let Some(profile) = s.sync.take() {
            s.sync_status = Some(SyncStatus::new(profile.clone()));
            running = Some(start_sync(profile));
        }
    }
    if let Some(RunningSync { task, cancel, .. }) = running {
        drop(cancel);
        stopping.push(task);
    }
    // Lets the abort requests leave before the runtime shuts down.
    for task in stopping {
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.cmd {
        None => tui(cli.theme).await,
        Some(Cmd::Sync(p)) => sync(&p).await,
        Some(Cmd::Refresh {
            kind,
            name,
            profile,
            ..
        }) => refresh(kind, name, &profile).await,
        Some(Cmd::Status(p)) => status(&p),
        Some(Cmd::Profiles { format }) => profiles(format),
        Some(Cmd::Delete { profiles, all }) => delete(&profiles, all),
        Some(Cmd::Connection {
            action: ConnectionCmd::Test(p),
        }) => connection_test(&p).await,
        Some(Cmd::Access {
            user,
            warehouse,
            privilege,
            format,
            profile,
        }) => access(&user, &warehouse, &privilege, format, &profile),
        Some(Cmd::Users {
            action: ListCmd::List(a),
        }) => list(Entity::Users, &a),
        Some(Cmd::Roles {
            action: RolesCmd::List(a),
        }) => list(Entity::Roles, &a),
        Some(Cmd::Roles {
            action:
                RolesCmd::Inherits {
                    role,
                    inverse,
                    format,
                    profile,
                },
        }) => inherits(&role, inverse, format, &profile),
        Some(Cmd::Warehouses {
            action: ListCmd::List(a),
        }) => list(Entity::Warehouses, &a),
    };
    if let Err(e) = result {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::{access_table, csv_line, ident, osc52, yank_text};
    use crate::detail::Line;
    use crate::modes::{Focus, Link, State, Tab};
    use flurry_graph::AccessPath;

    #[test]
    fn osc52_base64_pads_every_length() {
        assert_eq!(osc52("A"), "\x1b]52;c;QQ==\x07");
        assert_eq!(osc52("AB"), "\x1b]52;c;QUI=\x07");
        assert_eq!(osc52("ABC"), "\x1b]52;c;QUJD\x07");
    }

    #[test]
    fn yank_copies_the_list_name_or_the_detail_value() {
        let items = vec!["ANALYST".to_string(), "READER".to_string()];
        let plain = |text: &str| Line {
            text: text.into(),
            link: None,
            fold: None,
        };
        let lines = vec![
            plain("owner: SECURITYADMIN"),
            plain(""),
            plain("    SELECT on DB.S.T"),
            Line {
                text: "  WH_A  ACCESS via ANALYST".into(),
                link: Some(Link {
                    tab: Tab::Warehouses,
                    name: "WH_A".into(),
                }),
                fold: None,
            },
        ];
        let mut s = State::new(Tab::Roles);
        s.cursors[Tab::Roles.index()] = 1;
        assert_eq!(yank_text(&s, &items, &lines).as_deref(), Some("READER"));
        s.focus = Focus::Detail;
        assert_eq!(
            yank_text(&s, &items, &lines).as_deref(),
            Some("SECURITYADMIN")
        );
        s.scroll = 1;
        assert_eq!(yank_text(&s, &items, &lines), None);
        s.scroll = 2;
        assert_eq!(yank_text(&s, &items, &lines).as_deref(), Some("DB.S.T"));
        s.scroll = 3;
        assert_eq!(yank_text(&s, &items, &lines).as_deref(), Some("WH_A"));
    }

    #[test]
    fn ident_upper_cases_unquoted_names_only() {
        assert_eq!(ident("jane"), "JANE");
        assert_eq!(ident("\"Mixed\"\"Case\""), "Mixed\"Case");
    }

    #[test]
    fn csv_quotes_only_when_needed() {
        let cells = ["a".to_string(), "b,c".to_string(), "say \"hi\"".to_string()];
        assert_eq!(csv_line(&cells), "a,\"b,c\",\"say \"\"hi\"\"\"");
        assert_eq!(csv_line(&["x\ny".to_string()]), "\"x\ny\"");
    }

    #[test]
    fn access_table_keeps_the_completeness_note() {
        let t = access_table(
            "UNKNOWN / INCOMPLETE",
            &[],
            Some("not collected: role_edges"),
        );
        assert_eq!(
            t.rows,
            [["UNKNOWN / INCOMPLETE", "", "", "not collected: role_edges"]]
        );
        let paths = [AccessPath {
            implicit: false,
            roles: vec!["ANALYST".into(), "DATA_READ_ONLY".into()],
        }];
        let t = access_table("ACCESS", &paths, Some("more paths exist"));
        assert_eq!(
            t.rows,
            [[
                "ACCESS",
                "ANALYST -> DATA_READ_ONLY",
                "false",
                "more paths exist"
            ]]
        );
    }
}
