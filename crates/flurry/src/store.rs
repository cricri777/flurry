use crate::collect::Snapshot;
use crate::config;
use rusqlite::{Connection, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS snapshots (
  id INTEGER PRIMARY KEY, profile TEXT NOT NULL, account TEXT NOT NULL,
  active_role TEXT NOT NULL, created_at INTEGER NOT NULL, fingerprint TEXT);
CREATE TABLE IF NOT EXISTS datasets (
  snapshot_id INTEGER NOT NULL, name TEXT NOT NULL, source TEXT NOT NULL,
  latency_minutes INTEGER, row_count INTEGER NOT NULL, collected_at INTEGER NOT NULL, error TEXT);
CREATE TABLE IF NOT EXISTS users (
  snapshot_id INTEGER NOT NULL, name TEXT NOT NULL, login_name TEXT,
  default_role TEXT, disabled TEXT, created_on TEXT);
CREATE TABLE IF NOT EXISTS roles (
  snapshot_id INTEGER NOT NULL, name TEXT NOT NULL, owner TEXT, created_on TEXT, comment TEXT);
CREATE TABLE IF NOT EXISTS warehouses (
  snapshot_id INTEGER NOT NULL, name TEXT NOT NULL, owner TEXT, type TEXT,
  size TEXT, created_on TEXT, comment TEXT);
CREATE TABLE IF NOT EXISTS user_roles (
  snapshot_id INTEGER NOT NULL, user_name TEXT NOT NULL, role_name TEXT NOT NULL,
  granted_by TEXT, created_on TEXT);
CREATE TABLE IF NOT EXISTS role_edges (
  snapshot_id INTEGER NOT NULL, parent TEXT NOT NULL, child TEXT NOT NULL,
  granted_by TEXT, created_on TEXT);
CREATE TABLE IF NOT EXISTS warehouse_privileges (
  snapshot_id INTEGER NOT NULL, role_name TEXT NOT NULL, warehouse TEXT NOT NULL,
  privilege TEXT NOT NULL, grant_option TEXT, granted_by TEXT);
CREATE TABLE IF NOT EXISTS role_grants (
  snapshot_id INTEGER NOT NULL, role_name TEXT NOT NULL, privilege TEXT NOT NULL,
  granted_on TEXT NOT NULL, name TEXT NOT NULL, grant_option TEXT, granted_by TEXT);
CREATE INDEX IF NOT EXISTS i_users ON users (snapshot_id, name);
CREATE INDEX IF NOT EXISTS i_roles ON roles (snapshot_id, name);
CREATE INDEX IF NOT EXISTS i_warehouses ON warehouses (snapshot_id, name);
-- Counts the grants of a role by object type from the index alone, to draw the folds.
DROP INDEX IF EXISTS i_role_grants;
CREATE INDEX IF NOT EXISTS i_role_grants_by_type ON role_grants (snapshot_id, role_name, granted_on);
-- Covering indexes: the graph and the detail pane read a profile's grants from them alone,
-- by either end, without scanning the other profiles' rows or touching the tables.
DROP INDEX IF EXISTS i_user_roles;
DROP INDEX IF EXISTS i_role_edges;
DROP INDEX IF EXISTS i_wh_priv;
CREATE INDEX IF NOT EXISTS i_user_roles_by_user ON user_roles (snapshot_id, user_name, role_name);
CREATE INDEX IF NOT EXISTS i_user_roles_by_role ON user_roles (snapshot_id, role_name, user_name);
CREATE INDEX IF NOT EXISTS i_role_edges_cover ON role_edges (snapshot_id, parent, child);
CREATE INDEX IF NOT EXISTS i_wh_priv_by_role ON warehouse_privileges (snapshot_id, role_name, warehouse, privilege);
CREATE INDEX IF NOT EXISTS i_wh_priv_by_wh ON warehouse_privileges (snapshot_id, warehouse, role_name, privilege);
";

const SNAPSHOT_TABLES: [&str; 8] = [
    "datasets",
    "users",
    "roles",
    "warehouses",
    "user_roles",
    "role_edges",
    "warehouse_privileges",
    "role_grants",
];

/// The database and the profile whose data is shown; `None` shows the profile synced last.
pub struct Store(Connection, Option<String>);

pub const NOT_SYNCED: &str = "Nothing synced yet. Run `flurry sync` first.";

/// A table of strings: column headers and rows.
pub struct Table {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

fn e(err: rusqlite::Error) -> String {
    err.to_string()
}

// Adds columns introduced after the first release to existing databases.
fn migrate(conn: &Connection) -> Result<(), String> {
    let has: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('snapshots') WHERE name = 'fingerprint'",
            [],
            |r| r.get(0),
        )
        .map_err(e)?;
    if has == 0 {
        conn.execute("ALTER TABLE snapshots ADD COLUMN fingerprint TEXT", [])
            .map_err(e)?;
    }
    let has: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('datasets') WHERE name = 'error'",
            [],
            |r| r.get(0),
        )
        .map_err(e)?;
    if has == 0 {
        conn.execute("ALTER TABLE datasets ADD COLUMN error TEXT", [])
            .map_err(e)?;
    }
    // Databases written before profiles kept a single sync hold older snapshots. Checking first
    // keeps every start from scanning all the grants once they are gone.
    let stale: bool = conn
        .query_row(
            "SELECT COUNT(*) > COUNT(DISTINCT profile) FROM snapshots",
            [],
            |r| r.get(0),
        )
        .map_err(e)?;
    if !stale {
        return Ok(());
    }
    let keep = "(SELECT MAX(id) FROM snapshots GROUP BY profile)";
    for table in SNAPSHOT_TABLES {
        conn.execute(
            &format!("DELETE FROM {table} WHERE snapshot_id NOT IN {keep}"),
            [],
        )
        .map_err(e)?;
    }
    conn.execute(&format!("DELETE FROM snapshots WHERE id NOT IN {keep}"), [])
        .map_err(e)?;
    Ok(())
}

// Deletes everything stored for the given profiles.
fn delete_profiles(tx: &rusqlite::Transaction, profiles: &[String]) -> Result<(), String> {
    for profile in profiles {
        for table in SNAPSHOT_TABLES {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE snapshot_id IN (SELECT id FROM snapshots WHERE profile = ?)"
                ),
                params![profile],
            )
            .map_err(e)?;
        }
        tx.execute("DELETE FROM snapshots WHERE profile = ?", params![profile])
            .map_err(e)?;
    }
    Ok(())
}

fn ts(col: &str) -> String {
    format!("datetime({col}, 'unixepoch')")
}

// Inserts every row of a collected snapshot under the given row id.
fn insert_rows(tx: &rusqlite::Transaction, id: i64, s: &Snapshot) -> Result<(), String> {
    for d in &s.datasets {
        tx.execute(
            "INSERT INTO datasets (snapshot_id, name, source, latency_minutes, row_count, collected_at, error) VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                d.name,
                d.source,
                d.latency_minutes,
                d.rows as i64,
                d.collected_at as i64,
                d.error
            ],
        )
        .map_err(e)?;
    }
    for u in &s.users {
        tx.execute(
            "INSERT INTO users VALUES (?, ?, ?, ?, ?, ?)",
            params![
                id,
                u.name,
                u.login_name,
                u.default_role,
                u.disabled,
                u.created_on
            ],
        )
        .map_err(e)?;
    }
    for r in &s.roles {
        tx.execute(
            "INSERT INTO roles VALUES (?, ?, ?, ?, ?)",
            params![id, r.name, r.owner, r.created_on, r.comment],
        )
        .map_err(e)?;
    }
    for w in &s.warehouses {
        tx.execute(
            "INSERT INTO warehouses VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![id, w.name, w.owner, w.kind, w.size, w.created_on, w.comment],
        )
        .map_err(e)?;
    }
    for g in &s.user_roles {
        tx.execute(
            "INSERT INTO user_roles VALUES (?, ?, ?, ?, ?)",
            params![id, g.user, g.role, g.granted_by, g.created_on],
        )
        .map_err(e)?;
    }
    for g in &s.role_edges {
        tx.execute(
            "INSERT INTO role_edges VALUES (?, ?, ?, ?, ?)",
            params![id, g.parent, g.child, g.granted_by, g.created_on],
        )
        .map_err(e)?;
    }
    for g in &s.warehouse_privileges {
        tx.execute(
            "INSERT INTO warehouse_privileges VALUES (?, ?, ?, ?, ?, ?)",
            params![
                id,
                g.role,
                g.warehouse,
                g.privilege,
                g.grant_option,
                g.granted_by
            ],
        )
        .map_err(e)?;
    }
    // Grants can be hundreds of thousands of rows, so the statement is prepared once.
    let mut insert = tx
        .prepare_cached("INSERT INTO role_grants VALUES (?, ?, ?, ?, ?, ?, ?)")
        .map_err(e)?;
    for g in &s.grants {
        insert
            .execute(params![
                id,
                g.role,
                g.privilege,
                g.granted_on,
                g.name,
                g.grant_option,
                g.granted_by
            ])
            .map_err(e)?;
    }
    Ok(())
}

impl Store {
    pub fn open() -> Result<Self, String> {
        let dir = config::data_dir().ok_or("HOME not set")?;
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let path = dir.join("flurry.db");
        let conn = Connection::open(&path).map_err(e)?;
        config::restrict(&dir, 0o700);
        config::restrict(&path, 0o600);
        conn.execute_batch(SCHEMA).map_err(e)?;
        migrate(&conn)?;
        Ok(Self(conn, None))
    }

    #[cfg(test)]
    pub fn in_memory() -> Self {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Self(conn, None)
    }

    /// Shows the data of this profile from now on, or of the profile synced last with `None`.
    pub fn view(&mut self, profile: Option<String>) {
        self.1 = profile;
    }

    // Row id of the shown profile's data.
    fn current(&self) -> Result<Option<i64>, String> {
        self.0
            .query_row(
                "SELECT MAX(id) FROM snapshots WHERE ?1 IS NULL OR profile = ?1",
                params![self.1],
                |r| r.get(0),
            )
            .map_err(e)
    }

    // SQL condition selecting the rows of the shown profile.
    fn scope(&self) -> Result<String, String> {
        Ok(format!("snapshot_id = {}", self.current()?.unwrap_or(-1)))
    }

    /// Replaces everything stored for the profile in one transaction, so a failure keeps the previous data intact.
    pub fn save(&mut self, profile: &str, s: &Snapshot) -> Result<(), String> {
        let tx = self.0.transaction().map_err(e)?;
        delete_profiles(&tx, &[profile.to_string()])?;
        tx.execute(
            "INSERT INTO snapshots (profile, account, active_role, created_at, fingerprint) VALUES (?, ?, ?, strftime('%s','now'), ?)",
            params![profile, s.account, s.active_role, s.fingerprint],
        )
        .map_err(e)?;
        let id = tx.last_insert_rowid();
        insert_rows(&tx, id, s)?;
        tx.commit().map_err(e)
    }

    /// Stores the users, roles and warehouses of a sync whose grants are still being collected.
    /// Grants of an earlier sync of the same account stay until `save` replaces them; otherwise
    /// the grant datasets are recorded as pending, so they read as unknown, not empty.
    pub fn save_listed(&mut self, profile: &str, s: &Snapshot) -> Result<(), String> {
        let previous: Option<i64> = self
            .0
            .query_row(
                "SELECT MAX(id) FROM snapshots WHERE profile = ? AND fingerprint = ?",
                params![profile, s.fingerprint],
                |r| r.get(0),
            )
            .map_err(e)?;
        let Some(id) = previous else {
            let mut pending = s.clone();
            for name in [
                "user_roles",
                "role_edges",
                "warehouse_privileges",
                "role_grants",
            ] {
                pending.datasets.push(crate::collect::Dataset {
                    name: name.into(),
                    source: "sync in progress",
                    latency_minutes: None,
                    rows: 0,
                    collected_at: 0,
                    error: Some(
                        "not collected yet: the sync is still running or was cancelled".into(),
                    ),
                });
            }
            return self.save(profile, &pending);
        };
        let tx = self.0.transaction().map_err(e)?;
        for table in ["users", "roles", "warehouses"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE snapshot_id = ?"),
                params![id],
            )
            .map_err(e)?;
            tx.execute(
                "DELETE FROM datasets WHERE snapshot_id = ? AND name = ?",
                params![id, table],
            )
            .map_err(e)?;
        }
        tx.execute(
            "UPDATE snapshots SET active_role = ? WHERE id = ?",
            params![s.active_role, id],
        )
        .map_err(e)?;
        insert_rows(&tx, id, s)?;
        tx.commit().map_err(e)
    }

    /// Replaces one entity and its grants in the shown profile with freshly collected rows.
    pub fn refresh(&mut self, entity: Entity, name: &str, s: &Snapshot) -> Result<(), String> {
        let id = self.current()?.ok_or(NOT_SYNCED)?;
        let tx = self.0.transaction().map_err(e)?;
        let deletes: &[&str] = match entity {
            Entity::Users => &[
                "DELETE FROM users WHERE snapshot_id = ?1 AND name = ?2",
                "DELETE FROM user_roles WHERE snapshot_id = ?1 AND user_name = ?2",
            ],
            Entity::Roles => &[
                "DELETE FROM roles WHERE snapshot_id = ?1 AND name = ?2",
                "DELETE FROM role_edges WHERE snapshot_id = ?1 AND (parent = ?2 OR child = ?2)",
                "DELETE FROM user_roles WHERE snapshot_id = ?1 AND role_name = ?2",
                "DELETE FROM warehouse_privileges WHERE snapshot_id = ?1 AND role_name = ?2",
                "DELETE FROM role_grants WHERE snapshot_id = ?1 AND role_name = ?2",
            ],
            Entity::Warehouses => &[
                "DELETE FROM warehouses WHERE snapshot_id = ?1 AND name = ?2",
                "DELETE FROM warehouse_privileges WHERE snapshot_id = ?1 AND warehouse = ?2",
            ],
        };
        for sql in deletes {
            tx.execute(sql, params![id, name]).map_err(e)?;
        }
        for d in &s.datasets {
            tx.execute(
                "DELETE FROM datasets WHERE snapshot_id = ? AND name = ?",
                params![id, d.name],
            )
            .map_err(e)?;
        }
        insert_rows(&tx, id, s)?;
        tx.commit().map_err(e)
    }

    /// Deletes the data of the given profiles (all when `None`) in one transaction, failing on an unknown profile.
    pub fn delete(&mut self, profiles: Option<&[String]>) -> Result<usize, String> {
        let existing: Vec<String> = self
            .profiles()?
            .rows
            .into_iter()
            .map(|mut r| r.swap_remove(0))
            .collect();
        let doomed = match profiles {
            None => existing,
            Some(profiles) => {
                if let Some(missing) = profiles.iter().find(|p| !existing.contains(p)) {
                    return Err(format!("No data for profile '{missing}'."));
                }
                let mut unique = profiles.to_vec();
                unique.sort_unstable();
                unique.dedup();
                unique
            }
        };
        let tx = self.0.transaction().map_err(e)?;
        delete_profiles(&tx, &doomed)?;
        tx.commit().map_err(e)?;
        Ok(doomed.len())
    }

    /// Replaces one dataset row of the shown profile.
    pub fn record(&mut self, d: crate::collect::Dataset) -> Result<(), String> {
        let id = self.current()?.ok_or(NOT_SYNCED)?;
        let tx = self.0.transaction().map_err(e)?;
        tx.execute(
            "DELETE FROM datasets WHERE snapshot_id = ? AND name = ?",
            params![id, d.name],
        )
        .map_err(e)?;
        let snap = crate::collect::Snapshot {
            datasets: vec![d],
            ..Default::default()
        };
        insert_rows(&tx, id, &snap)?;
        tx.commit().map_err(e)
    }

    fn table(&self, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Result<Table, String> {
        let mut stmt = self.0.prepare(sql).map_err(e)?;
        let headers: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
        let n = headers.len();
        let rows = stmt
            .query_map(args, |r| {
                (0..n)
                    .map(|i| {
                        let v = match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => String::new(),
                            rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                            rusqlite::types::ValueRef::Real(v) => v.to_string(),
                            rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into(),
                            rusqlite::types::ValueRef::Blob(_) => String::new(),
                        };
                        // Snapshots saved before timestamps were formatted hold epoch seconds.
                        Ok(if headers[i] == "created_on" {
                            crate::session::format_epoch(&v)
                        } else {
                            v
                        })
                    })
                    .collect()
            })
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        Ok(Table { headers, rows })
    }

    /// Lists an entity of the shown profile, filtered by a case-insensitive name search.
    pub fn list(&self, entity: Entity, search: &str) -> Result<Table, String> {
        let (cols, table, name_col) = match entity {
            Entity::Users => (
                "name, login_name, default_role, disabled, created_on",
                "users",
                "name",
            ),
            Entity::Roles => ("name, owner, created_on, comment", "roles", "name"),
            Entity::Warehouses => ("name, type, size, owner, created_on", "warehouses", "name"),
        };
        let scope = self.scope()?;
        let sql = format!(
            "SELECT {cols} FROM {table} WHERE {scope} AND {name_col} LIKE ? ESCAPE '\\' ORDER BY {name_col}"
        );
        let pattern = search
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        self.table(&sql, &[&format!("%{pattern}%")])
    }

    /// Directly related names of one entity in the shown profile, as (label, values) sections.
    pub fn related(&self, entity: Entity, name: &str) -> Result<Vec<Related>, String> {
        let latest = self.scope()?;
        let queries: &[(&str, Entity, &str)] = match entity {
            Entity::Users => &[(
                "roles",
                Entity::Roles,
                "SELECT role_name, role_name FROM user_roles WHERE user_name = ?",
            )],
            Entity::Roles => &[
                (
                    "users",
                    Entity::Users,
                    "SELECT user_name, user_name FROM user_roles WHERE role_name = ?",
                ),
                (
                    "warehouse privileges",
                    Entity::Warehouses,
                    "SELECT privilege || ' on ' || warehouse, warehouse FROM warehouse_privileges WHERE role_name = ?",
                ),
            ],
            Entity::Warehouses => &[(
                "granted to",
                Entity::Roles,
                "SELECT privilege || ' to ' || role_name, role_name FROM warehouse_privileges WHERE warehouse = ?",
            )],
        };
        queries
            .iter()
            .map(|&(label, target, sql)| {
                let sql = format!("{sql} AND {latest} ORDER BY 1");
                let rows = self.table(&sql, &[&name])?.rows;
                let items = rows
                    .into_iter()
                    .map(|mut r| (r.swap_remove(0), r.swap_remove(0)))
                    .collect();
                Ok(Related {
                    label,
                    target,
                    items,
                })
            })
            .collect()
    }

    /// Roles assigned to a user in the shown profile, in name order.
    pub fn roles_of(&self, user: &str) -> Result<Vec<String>, String> {
        let sql = format!(
            "SELECT role_name FROM user_roles WHERE user_name = ? AND {} ORDER BY 1",
            self.scope()?
        );
        let rows = self.table(&sql, &[&user])?.rows;
        Ok(rows.into_iter().map(|mut r| r.swap_remove(0)).collect())
    }

    /// Number of grants of a role in the shown profile as (granted_on, count) rows, or `None` when they were not collected.
    /// A role can hold hundreds of thousands of grants, so only `grants` reads the rows themselves.
    pub fn grant_counts(&self, role: &str) -> Result<Option<Vec<Vec<String>>>, String> {
        let latest = self.scope()?;
        let collected = self.table(
            &format!(
                "SELECT 1 FROM datasets WHERE {latest} AND name = 'role_grants' AND error IS NULL"
            ),
            &[],
        )?;
        if collected.rows.is_empty() {
            return Ok(None);
        }
        let sql = format!(
            "SELECT granted_on, COUNT(*) FROM role_grants WHERE role_name = ? AND {latest} GROUP BY granted_on"
        );
        Ok(Some(self.table(&sql, &[&role])?.rows))
    }

    /// Grants of a role on one object type in the shown profile, as (privilege, name) rows.
    pub fn grants(&self, role: &str, granted_on: &str) -> Result<Vec<Vec<String>>, String> {
        let sql = format!(
            "SELECT privilege, name FROM role_grants WHERE role_name = ? AND granted_on = ? AND {} ORDER BY name, privilege",
            self.scope()?
        );
        Ok(self.table(&sql, &[&role, &granted_on])?.rows)
    }

    // Calls `f` with the first `N` text columns of each row, without allocating: the graph reads
    // every role grant of a profile at start.
    fn each_row<const N: usize>(
        &self,
        sql: &str,
        mut f: impl FnMut([&str; N]),
    ) -> Result<(), String> {
        let mut stmt = self.0.prepare(sql).map_err(e)?;
        let mut rows = stmt.query([]).map_err(e)?;
        while let Some(r) = rows.next().map_err(e)? {
            f(std::array::from_fn(|i| match r.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Text(t)) => std::str::from_utf8(t).unwrap_or(""),
                _ => "",
            }));
        }
        Ok(())
    }

    /// Builds the RBAC graph of the shown profile, flagging failed datasets as incomplete.
    pub fn graph(&self) -> Result<flurry_graph::Graph, String> {
        let latest = self.scope()?;
        let mut g = flurry_graph::Graph::default();
        self.each_row(
            &format!("SELECT parent, child FROM role_edges WHERE {latest}"),
            |[parent, child]| g.add_role_edge(parent, child),
        )?;
        self.each_row(
            &format!(
                "SELECT role_name, warehouse, privilege FROM warehouse_privileges WHERE {latest}"
            ),
            |[role, warehouse, privilege]| g.add_warehouse_privilege(role, warehouse, privilege),
        )?;
        self.each_row(
            &format!("SELECT name FROM datasets WHERE {latest} AND error IS NOT NULL"),
            |[name]| g.mark_incomplete(name),
        )?;
        Ok(g)
    }

    /// Builds the graph on another thread and connection, so the caller's queries run meanwhile.
    pub fn graph_in_background(
        &self,
    ) -> std::thread::JoinHandle<Result<flurry_graph::Graph, String>> {
        let profile = self.1.clone();
        std::thread::spawn(move || {
            let mut store = Store::open()?;
            store.view(profile);
            store.graph()
        })
    }

    /// True when the shown profile has an entity with exactly this name.
    pub fn has(&self, entity: Entity, name: &str) -> Result<bool, String> {
        Ok(self.list(entity, name)?.rows.iter().any(|r| r[0] == name))
    }

    /// Header line of the shown profile, or None when it was never synced.
    pub fn latest(&self) -> Result<Option<Table>, String> {
        let sql = format!(
            "SELECT profile, account, active_role, {} AS synced_at_utc, COALESCE(fingerprint, '') AS fingerprint FROM snapshots WHERE id = ?",
            ts("created_at")
        );
        let t = self.table(&sql, &[&self.current()?])?;
        Ok((!t.rows.is_empty()).then_some(t))
    }

    /// Every synced profile by name, with the number of datasets that failed to collect.
    pub fn profiles(&self) -> Result<Table, String> {
        let sql = format!(
            "SELECT profile, account, active_role, {} AS synced_at_utc, (SELECT COUNT(*) FROM datasets d WHERE d.snapshot_id = s.id AND d.error IS NOT NULL) AS failed_datasets FROM snapshots s ORDER BY profile",
            ts("created_at")
        );
        self.table(&sql, &[])
    }

    pub fn datasets(&self) -> Result<Table, String> {
        let sql = format!(
            "SELECT name, source, row_count, {} AS collected_at_utc, COALESCE('up to ' || latency_minutes || ' min delayed', 'current') AS freshness, COALESCE('FAILED: ' || error, 'ok') AS status FROM datasets WHERE {} ORDER BY rowid",
            ts("collected_at"),
            self.scope()?
        );
        self.table(&sql, &[])
    }
}

#[derive(Clone, Copy)]
pub enum Entity {
    Users,
    Roles,
    Warehouses,
}

/// A detail section: its label, the kind of entity it points to, and (displayed text, target name) pairs.
pub struct Related {
    pub label: &'static str,
    pub target: Entity,
    pub items: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::{Dataset, Role, RoleEdge, User, Warehouse};

    fn snapshot(roles: &[&str]) -> Snapshot {
        Snapshot {
            account: "ACME".into(),
            active_role: "ANALYST".into(),
            users: vec![User {
                name: "JANE".into(),
                login_name: None,
                default_role: Some("ANALYST".into()),
                disabled: Some("false".into()),
                created_on: None,
            }],
            roles: roles
                .iter()
                .map(|n| Role {
                    name: n.to_string(),
                    owner: Some("SECURITYADMIN".into()),
                    created_on: None,
                    comment: None,
                    assigned_to_users: None,
                })
                .collect(),
            warehouses: vec![Warehouse {
                name: "WH_A".into(),
                owner: None,
                kind: Some("STANDARD".into()),
                size: Some("X-Small".into()),
                created_on: None,
                comment: None,
            }],
            role_edges: vec![RoleEdge {
                parent: "ANALYST".into(),
                child: "DATA_READ_ONLY".into(),
                granted_by: None,
                created_on: None,
            }],
            datasets: vec![
                Dataset {
                    name: "roles".into(),
                    source: "SHOW ROLES",
                    latency_minutes: None,
                    rows: roles.len(),
                    collected_at: 1_700_000_000,
                    error: None,
                },
                Dataset {
                    name: "role_edges".into(),
                    source: "ACCOUNT_USAGE.GRANTS_TO_ROLES",
                    latency_minutes: Some(120),
                    rows: 1,
                    collected_at: 1_700_000_000,
                    error: None,
                },
            ],
            ..Snapshot::default()
        }
    }

    #[test]
    fn nothing_synced_means_empty_lists_and_no_latest() {
        let s = Store::in_memory();
        assert!(s.latest().unwrap().is_none());
        assert!(s.list(Entity::Roles, "").unwrap().rows.is_empty());
    }

    #[test]
    fn saved_data_is_listed_with_null_as_empty() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST", "DATA_READ_ONLY"]))
            .unwrap();
        let roles = s.list(Entity::Roles, "").unwrap();
        assert_eq!(roles.headers[0], "name");
        assert_eq!(
            roles.rows.iter().map(|r| r[0].as_str()).collect::<Vec<_>>(),
            ["ANALYST", "DATA_READ_ONLY"]
        );
        assert_eq!(roles.rows[0][3], "");
        assert_eq!(s.list(Entity::Users, "").unwrap().rows[0][0], "JANE");
        assert_eq!(
            s.list(Entity::Warehouses, "").unwrap().rows[0][2],
            "X-Small"
        );
    }

    #[test]
    fn search_is_case_insensitive_substring() {
        let mut s = Store::in_memory();
        s.save(
            "default",
            &snapshot(&["ANALYST", "DATA_READ_ONLY", "SYSADMIN"]),
        )
        .unwrap();
        let hits = s.list(Entity::Roles, "read").unwrap();
        assert_eq!(hits.rows.len(), 1);
        assert_eq!(hits.rows[0][0], "DATA_READ_ONLY");
        assert!(s.list(Entity::Roles, "zzz").unwrap().rows.is_empty());
    }

    #[test]
    fn a_sync_replaces_the_previous_data_of_its_profile_only() {
        let mut s = Store::in_memory();
        s.save("prod", &snapshot(&["OLD_ROLE"])).unwrap();
        s.save("dev", &snapshot(&["DEV_ROLE"])).unwrap();
        s.save("prod", &snapshot(&["NEW_ROLE"])).unwrap();
        let names = |s: &Store| -> Vec<String> {
            let rows = s.list(Entity::Roles, "").unwrap().rows;
            rows.into_iter().map(|mut r| r.swap_remove(0)).collect()
        };
        assert_eq!(names(&s), ["NEW_ROLE"]);
        assert_eq!(s.latest().unwrap().unwrap().rows[0][0], "prod");
        s.view(Some("dev".into()));
        assert_eq!(names(&s), ["DEV_ROLE"]);
        assert_eq!(s.datasets().unwrap().rows.len(), 2);
        s.view(Some("ghost".into()));
        assert!(names(&s).is_empty() && s.latest().unwrap().is_none());
        for table in SNAPSHOT_TABLES.iter().chain(&["snapshots"]) {
            let n: i64 =
                s.0.query_row(
                    &format!(
                        "SELECT COUNT(DISTINCT {}) FROM {table}",
                        if *table == "snapshots" {
                            "id"
                        } else {
                            "snapshot_id"
                        }
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(n <= 2, "{table}");
        }
    }

    #[test]
    fn profiles_are_listed_by_name_with_failed_dataset_count() {
        let mut s = Store::in_memory();
        assert!(s.profiles().unwrap().rows.is_empty());
        s.save("prod", &snapshot(&["ANALYST"])).unwrap();
        let mut failed = snapshot(&["ANALYST"]);
        failed.datasets[1].error = Some("no access".into());
        s.save("dev", &failed).unwrap();
        let t = s.profiles().unwrap();
        assert_eq!((t.rows[0][0].as_str(), t.rows[0][4].as_str()), ("dev", "1"));
        assert_eq!(
            (t.rows[1][0].as_str(), t.rows[1][4].as_str()),
            ("prod", "0")
        );
    }

    #[test]
    fn delete_removes_only_the_given_profiles() {
        let mut s = Store::in_memory();
        s.save("prod", &snapshot(&["A"])).unwrap();
        s.save("dev", &snapshot(&["B"])).unwrap();
        assert!(s.delete(Some(&["prod".into(), "ghost".into()])).is_err());
        assert_eq!(s.profiles().unwrap().rows.len(), 2);
        assert_eq!(s.delete(Some(&["prod".into()])).unwrap(), 1);
        assert_eq!(s.profiles().unwrap().rows[0][0], "dev");
        assert_eq!(s.list(Entity::Roles, "").unwrap().rows[0][0], "B");
        assert_eq!(s.delete(None).unwrap(), 1);
        for table in SNAPSHOT_TABLES.iter().chain(&["snapshots"]) {
            let n: i64 =
                s.0.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
            assert_eq!(n, 0, "{table}");
        }
    }

    #[test]
    fn migration_keeps_only_the_last_sync_of_each_profile() {
        let s = Store::in_memory();
        s.0.execute_batch(
            "INSERT INTO snapshots (id, profile, account, active_role, created_at) VALUES (1, 'prod', 'A', 'R', 0), (2, 'dev', 'A', 'R', 0), (3, 'prod', 'A', 'R', 0);
             INSERT INTO roles (snapshot_id, name) VALUES (1, 'OLD'), (2, 'DEV'), (3, 'NEW');",
        )
        .unwrap();
        migrate(&s.0).unwrap();
        let left: String =
            s.0.query_row("SELECT group_concat(name) FROM roles ORDER BY 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(left, "DEV,NEW");
        assert_eq!(s.profiles().unwrap().rows.len(), 2);
    }

    #[test]
    fn profile_reads_use_covering_indexes_only() {
        let s = Store::in_memory();
        // A database from before the covering indexes gets the old ones replaced.
        s.0.execute_batch(
            "CREATE INDEX i_user_roles ON user_roles (snapshot_id, user_name);
             CREATE INDEX i_role_edges ON role_edges (snapshot_id, parent);",
        )
        .unwrap();
        s.0.execute_batch(SCHEMA).unwrap();
        for sql in [
            "SELECT user_name, role_name FROM user_roles WHERE snapshot_id = 1",
            "SELECT parent, child FROM role_edges WHERE snapshot_id = 1",
            "SELECT role_name, warehouse, privilege FROM warehouse_privileges WHERE snapshot_id = 1",
            "SELECT role_name FROM user_roles WHERE user_name = 'A' AND snapshot_id = 1",
            "SELECT user_name FROM user_roles WHERE role_name = 'A' AND snapshot_id = 1",
            "SELECT warehouse FROM warehouse_privileges WHERE role_name = 'A' AND snapshot_id = 1",
            "SELECT granted_on, COUNT(*) FROM role_grants WHERE role_name = 'A' AND snapshot_id = 1 GROUP BY granted_on",
            "SELECT role_name FROM warehouse_privileges WHERE warehouse = 'A' AND snapshot_id = 1",
        ] {
            let plan: String =
                s.0.query_row(&format!("EXPLAIN QUERY PLAN {sql}"), [], |r| r.get(3))
                    .unwrap();
            assert!(plan.contains("USING COVERING INDEX"), "{sql}: {plan}");
        }
        let old: i64 =
            s.0.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('i_user_roles', 'i_role_edges', 'i_wh_priv')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, 0);
    }

    #[test]
    fn migration_leaves_one_sync_per_profile_untouched() {
        let mut s = Store::in_memory();
        s.save("prod", &snapshot(&["ANALYST"])).unwrap();
        s.save("dev", &snapshot(&["OTHER"])).unwrap();
        migrate(&s.0).unwrap();
        assert_eq!(s.profiles().unwrap().rows.len(), 2);
        assert_eq!(s.list(Entity::Roles, "").unwrap().rows.len(), 1);
        s.view(Some("prod".into()));
        assert_eq!(s.list(Entity::Roles, "").unwrap().rows[0][0], "ANALYST");
    }

    #[test]
    fn datasets_report_source_and_freshness() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST"])).unwrap();
        let d = s.datasets().unwrap();
        assert_eq!(d.rows.len(), 2);
        assert_eq!(d.rows[0][4], "current");
        assert_eq!(d.rows[1][4], "up to 120 min delayed");
        assert_eq!(d.rows[1][3], "2023-11-14 22:13:20");
    }

    #[test]
    fn graph_reflects_the_shown_profile_and_failed_datasets() {
        let mut s = Store::in_memory();
        let mut snap = snapshot(&["ANALYST"]);
        snap.datasets[1].name = "role_edges".into();
        snap.datasets[1].error = Some("no access".into());
        s.save("default", &snap).unwrap();
        let g = s.graph().unwrap();
        assert_eq!(
            g.access(&[], "WH", "USAGE"),
            flurry_graph::Access::Unknown {
                missing: vec!["role_edges".into()]
            }
        );
        assert!(s.has(Entity::Roles, "ANALYST").unwrap());
        assert!(!s.has(Entity::Roles, "ANALY").unwrap());
    }

    #[test]
    fn failed_dataset_is_reported_with_its_error() {
        let mut s = Store::in_memory();
        let mut snap = snapshot(&["ANALYST"]);
        snap.datasets[1].error = Some("no access".into());
        s.save("default", &snap).unwrap();
        let d = s.datasets().unwrap();
        assert_eq!(d.rows[0][5], "ok");
        assert_eq!(d.rows[1][5], "FAILED: no access");
    }

    #[test]
    fn migration_adds_error_column_to_old_databases() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE snapshots (id INTEGER PRIMARY KEY, profile TEXT);
             CREATE TABLE datasets (snapshot_id INTEGER, name TEXT);",
        )
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        conn.execute("UPDATE datasets SET error = NULL", [])
            .unwrap();
    }

    #[test]
    fn record_replaces_one_dataset_row() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST"])).unwrap();
        for rows in [3, 5] {
            s.record(Dataset {
                name: "refresh all roles".into(),
                source: "SHOW GRANTS TO/OF ROLE",
                latency_minutes: None,
                rows,
                collected_at: 1_700_000_000,
                error: None,
            })
            .unwrap();
        }
        let d = s.datasets().unwrap();
        let rows: Vec<_> = d
            .rows
            .iter()
            .filter(|r| r[0] == "refresh all roles")
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][2], "5");
    }

    #[test]
    fn like_wildcards_in_search_match_literally() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["A_B", "AXB", "50%"]))
            .unwrap();
        let hits = s.list(Entity::Roles, "A_B").unwrap();
        assert_eq!(hits.rows.len(), 1);
        assert_eq!(hits.rows[0][0], "A_B");
        assert_eq!(s.list(Entity::Roles, "%").unwrap().rows.len(), 1);
    }

    fn count(s: &Store, sql: &str) -> i64 {
        s.0.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn listed_entities_replace_the_lists_and_keep_the_grants_of_the_same_account() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST", "OTHER"])).unwrap();
        let (edges, datasets) = (
            count(&s, "SELECT COUNT(*) FROM role_edges"),
            count(&s, "SELECT COUNT(*) FROM datasets"),
        );
        let mut listed = Snapshot {
            role_edges: vec![],
            ..snapshot(&["ANALYST", "OTHER", "NEW"])
        };
        let lists = ["users", "roles", "warehouses"];
        listed.datasets.retain(|d| lists.contains(&d.name.as_str()));
        s.save_listed("default", &listed).unwrap();
        assert_eq!(count(&s, "SELECT COUNT(*) FROM snapshots"), 1);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM roles"), 3);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM users"), 1);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM role_edges"), edges);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM datasets"), datasets);
    }

    #[test]
    fn listed_entities_of_a_new_account_mark_the_grants_as_not_collected() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST"])).unwrap();
        let listed = Snapshot {
            fingerprint: "OTHER-ACCOUNT (R1)".into(),
            role_edges: vec![],
            datasets: vec![],
            ..snapshot(&["NEW"])
        };
        s.save_listed("default", &listed).unwrap();
        assert_eq!(count(&s, "SELECT COUNT(*) FROM snapshots"), 1);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM roles"), 1);
        assert_eq!(count(&s, "SELECT COUNT(*) FROM role_edges"), 0);
        assert_eq!(
            count(&s, "SELECT COUNT(*) FROM datasets WHERE error IS NOT NULL"),
            4
        );
    }

    #[test]
    fn refresh_replaces_one_role_and_its_grants_only() {
        let mut s = Store::in_memory();
        s.save("default", &snapshot(&["ANALYST", "OTHER"])).unwrap();
        let fresh = Snapshot {
            roles: vec![Role {
                name: "ANALYST".into(),
                owner: Some("NEW_OWNER".into()),
                created_on: None,
                comment: None,
                assigned_to_users: None,
            }],
            datasets: vec![Dataset {
                name: "refresh roles ANALYST".into(),
                source: "SHOW GRANTS TO/OF ROLE",
                latency_minutes: None,
                rows: 0,
                collected_at: 1_700_000_000,
                error: None,
            }],
            ..Snapshot::default()
        };
        s.refresh(Entity::Roles, "ANALYST", &fresh).unwrap();
        let roles = s.list(Entity::Roles, "").unwrap();
        assert_eq!(roles.rows.len(), 2);
        assert_eq!(roles.rows[0][1], "NEW_OWNER");
        let edges: i64 =
            s.0.query_row("SELECT COUNT(*) FROM role_edges", [], |r| r.get(0))
                .unwrap();
        assert_eq!(edges, 0);
        assert_eq!(s.datasets().unwrap().rows.len(), 3);
    }

    #[test]
    fn refresh_before_any_sync_fails() {
        let mut s = Store::in_memory();
        assert!(
            s.refresh(Entity::Users, "JANE", &Snapshot::default())
                .is_err()
        );
    }
}
