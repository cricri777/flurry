//! Pure in-memory RBAC graph: role traversal and user-to-warehouse access explanations.

use std::collections::{BTreeSet, HashMap};

/// Every user implicitly holds this role.
pub const PUBLIC: &str = "PUBLIC";

/// Datasets whose completeness decides whether "no access" can be claimed.
const ACCESS_DATASETS: [&str; 3] = ["user_roles", "role_edges", "warehouse_privileges"];

const MAX_PATHS: usize = 100;

// Roles are numbered in the order they are first seen and edges hold the numbers, so the
// graph of a large account builds and walks without comparing or copying names.
#[derive(Default)]
pub struct Graph {
    ids: HashMap<String, usize>,
    names: Vec<String>,
    /// parent role -> roles it inherits; a repeated grant repeats the role
    children: Vec<Vec<usize>>,
    /// child role -> roles that inherit it; a repeated grant repeats the role
    parents: Vec<Vec<usize>>,
    /// warehouse -> (role, upper-cased privilege)
    privileges: HashMap<String, Vec<(usize, String)>>,
    incomplete: BTreeSet<String>,
}

/// One way a user reaches a privilege: the role chain from an assigned role down to the granting role.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AccessPath {
    /// True when the first role is the implicit `PUBLIC`, not an assigned one.
    pub implicit: bool,
    pub roles: Vec<String>,
}

/// One role of the tree of roles that inherit a role.
#[derive(Debug, PartialEq, Eq)]
pub struct LineageNode {
    pub role: String,
    /// 1 for a role inheriting the root directly.
    pub depth: usize,
    /// Already listed earlier, so the roles inheriting it are not listed again.
    pub repeated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    Granted {
        paths: Vec<AccessPath>,
        /// True when more paths exist than were listed.
        truncated: bool,
    },
    /// Collection was complete and no path exists.
    NoKnownAccess,
    /// No path found, but these datasets were not collected, so access cannot be ruled out.
    Unknown { missing: Vec<String> },
}

impl Graph {
    fn id(&mut self, role: &str) -> usize {
        if let Some(&id) = self.ids.get(role) {
            return id;
        }
        let id = self.names.len();
        self.ids.insert(role.to_string(), id);
        self.names.push(role.to_string());
        self.children.push(Vec::new());
        self.parents.push(Vec::new());
        id
    }

    /// `parent` inherits `child` (`GRANT ROLE child TO ROLE parent`).
    pub fn add_role_edge(&mut self, parent: &str, child: &str) {
        let (parent, child) = (self.id(parent), self.id(child));
        self.children[parent].push(child);
        self.parents[child].push(parent);
    }

    pub fn add_warehouse_privilege(&mut self, role: &str, warehouse: &str, privilege: &str) {
        let grant = (self.id(role), privilege.to_uppercase());
        self.privileges
            .entry(warehouse.into())
            .or_default()
            .push(grant);
    }

    /// Flags a dataset as failed or missing in the snapshot.
    pub fn mark_incomplete(&mut self, dataset: &str) {
        self.incomplete.insert(dataset.into());
    }

    /// False when the role inheritance dataset failed, so traversals may miss roles.
    pub fn role_edges_complete(&self) -> bool {
        !self.incomplete.contains("role_edges")
    }

    /// Roles `role` inherits, directly or transitively, in name order.
    pub fn inherited_roles(&self, role: &str) -> Vec<String> {
        self.reached(&self.children, role)
    }

    /// Roles that inherit `role`, directly or transitively, in name order.
    pub fn inheriting_roles(&self, role: &str) -> Vec<String> {
        self.reached(&self.parents, role)
    }

    fn reached(&self, edges: &[Vec<usize>], role: &str) -> Vec<String> {
        let Some(&start) = self.ids.get(role) else {
            return Vec::new();
        };
        let mut out: Vec<String> = reach(edges, start)
            .into_iter()
            .map(|r| self.names[r].clone())
            .collect();
        out.sort_unstable();
        out
    }

    /// Depth-first tree of the roles that inherit `role`; each role is expanded once, which also stops cycles.
    pub fn lineage(&self, role: &str) -> Vec<LineageNode> {
        let Some(&root) = self.ids.get(role) else {
            return Vec::new();
        };
        let mut seen = vec![false; self.names.len()];
        seen[root] = true;
        let mut out = Vec::new();
        let mut stack = self.parents_of(root, 1);
        while let Some((role, depth)) = stack.pop() {
            let repeated = std::mem::replace(&mut seen[role], true);
            out.push(LineageNode {
                role: self.names[role].clone(),
                depth,
                repeated,
            });
            if !repeated {
                stack.extend(self.parents_of(role, depth + 1));
            }
        }
        out
    }

    // Parents in reverse name order so that popping the stack lists them alphabetically.
    fn parents_of(&self, role: usize, depth: usize) -> Vec<(usize, usize)> {
        let mut parents = self.parents[role].clone();
        parents.sort_unstable_by(|a, b| self.names[*b].cmp(&self.names[*a]));
        parents.dedup();
        parents.into_iter().map(|p| (p, depth)).collect()
    }

    /// Why a user assigned the `assigned` roles can or cannot hold `privilege` on `warehouse`.
    pub fn access(&self, assigned: &[String], warehouse: &str, privilege: &str) -> Access {
        let privilege = privilege.to_uppercase();
        let mut holders = vec![false; self.names.len()];
        // Roles that reach a holder; pruning to them keeps a miss linear instead of exploring every path.
        let mut useful = holders.clone();
        for (role, granted) in self.privileges.get(warehouse).into_iter().flatten() {
            if *granted == privilege && !holders[*role] {
                holders[*role] = true;
                useful[*role] = true;
                for r in reach(&self.parents, *role) {
                    useful[r] = true;
                }
            }
        }
        // A role without edges or privileges is not in the graph and cannot lead anywhere.
        let mut starts: Vec<(bool, usize)> = assigned
            .iter()
            .filter_map(|r| self.ids.get(r.as_str()))
            .map(|&r| (false, r))
            .collect();
        if !assigned.iter().any(|r| r == PUBLIC)
            && let Some(&public) = self.ids.get(PUBLIC)
        {
            starts.push((true, public));
        }
        let mut walk = Walk {
            graph: self,
            holders: &holders,
            useful: &useful,
            implicit: false,
            chain: Vec::new(),
            found: Vec::new(),
        };
        for (implicit, start) in starts {
            if useful[start] {
                walk.implicit = implicit;
                walk.chain = vec![start];
                walk.visit(start);
            }
        }
        let mut paths = walk.found;
        let truncated = paths.len() > MAX_PATHS;
        paths.truncate(MAX_PATHS);
        paths.sort();
        if !paths.is_empty() {
            return Access::Granted { paths, truncated };
        }
        let missing: Vec<String> = ACCESS_DATASETS
            .iter()
            .filter(|d| self.incomplete.contains(**d))
            .map(|d| d.to_string())
            .collect();
        if missing.is_empty() {
            Access::NoKnownAccess
        } else {
            Access::Unknown { missing }
        }
    }
}

// Reachability that ignores cycles and never returns `start`.
fn reach(edges: &[Vec<usize>], start: usize) -> Vec<usize> {
    let mut seen = vec![false; edges.len()];
    seen[start] = true;
    let mut out = Vec::new();
    let mut queue = vec![start];
    while let Some(role) = queue.pop() {
        for &next in &edges[role] {
            if !std::mem::replace(&mut seen[next], true) {
                out.push(next);
                queue.push(next);
            }
        }
    }
    out
}

struct Walk<'a> {
    graph: &'a Graph,
    holders: &'a [bool],
    useful: &'a [bool],
    implicit: bool,
    chain: Vec<usize>,
    found: Vec<AccessPath>,
}

impl Walk<'_> {
    // Depth-first, in name order, over inherited roles that reach a holder; a branch stops at the first holder, the walk after MAX_PATHS + 1 paths.
    fn visit(&mut self, role: usize) {
        if self.found.len() > MAX_PATHS {
            return;
        }
        let names = &self.graph.names;
        if self.holders[role] {
            self.found.push(AccessPath {
                implicit: self.implicit,
                roles: self.chain.iter().map(|r| names[*r].clone()).collect(),
            });
            return;
        }
        let mut children: Vec<usize> = self.graph.children[role]
            .iter()
            .copied()
            .filter(|c| self.useful[*c] && !self.chain.contains(c))
            .collect();
        children.sort_unstable_by(|a, b| names[*a].cmp(&names[*b]));
        children.dedup();
        for child in children {
            self.chain.push(child);
            self.visit(child);
            self.chain.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(a: Access) -> Vec<Vec<String>> {
        match a {
            Access::Granted { paths, .. } => paths.into_iter().map(|p| p.roles).collect(),
            other => panic!("expected access, got {other:?}"),
        }
    }

    fn chain(r: &[&str]) -> Vec<String> {
        r.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lineage_lists_inheriting_roles_depth_first_and_marks_repeats() {
        let mut g = Graph::default();
        g.add_role_edge("LEAD", "ANALYST");
        g.add_role_edge("ADMIN", "LEAD");
        g.add_role_edge("ADMIN", "ANALYST");
        let nodes = g.lineage("ANALYST");
        let tree: Vec<(&str, usize, bool)> = nodes
            .iter()
            .map(|n| (n.role.as_str(), n.depth, n.repeated))
            .collect();
        assert_eq!(
            tree,
            [("ADMIN", 1, false), ("LEAD", 1, false), ("ADMIN", 2, true)]
        );
        assert!(g.lineage("ADMIN").is_empty());
    }

    #[test]
    fn repeated_grants_are_stored_once_and_listed_in_name_order() {
        let mut g = Graph::default();
        for _ in 0..2 {
            g.add_role_edge("ANALYST", "READER");
            g.add_role_edge("ANALYST", "LOADER");
        }
        g.add_warehouse_privilege("READER", "WH", "USAGE");
        assert_eq!(g.inherited_roles("ANALYST"), chain(&["LOADER", "READER"]));
        assert_eq!(g.inheriting_roles("READER"), chain(&["ANALYST"]));
        assert_eq!(
            paths(g.access(&chain(&["ANALYST"]), "WH", "USAGE")),
            vec![chain(&["ANALYST", "READER"])]
        );
    }

    #[test]
    fn lineage_terminates_on_cycles() {
        let mut g = Graph::default();
        g.add_role_edge("A", "B");
        g.add_role_edge("B", "A");
        let tree = g.lineage("A");
        assert_eq!(tree.len(), 2);
        assert!(tree[1].repeated);
    }

    #[test]
    fn role_edges_completeness_follows_the_failed_dataset() {
        let mut g = Graph::default();
        assert!(g.role_edges_complete());
        g.mark_incomplete("user_roles");
        assert!(g.role_edges_complete());
        g.mark_incomplete("role_edges");
        assert!(!g.role_edges_complete());
    }

    #[test]
    fn direct_grant_through_an_assigned_role() {
        let mut g = Graph::default();
        g.add_warehouse_privilege("ANALYST", "WH", "USAGE");
        assert_eq!(
            paths(g.access(&chain(&["ANALYST"]), "WH", "usage")),
            [chain(&["ANALYST"])]
        );
    }

    #[test]
    fn parent_role_inherits_child_privilege() {
        let mut g = Graph::default();
        g.add_role_edge("LEAD", "ANALYST");
        g.add_warehouse_privilege("ANALYST", "WH", "USAGE");
        assert_eq!(
            paths(g.access(&chain(&["LEAD"]), "WH", "USAGE")),
            [chain(&["LEAD", "ANALYST"])]
        );
        assert_eq!(g.inherited_roles("LEAD"), ["ANALYST"]);
        assert_eq!(g.inheriting_roles("ANALYST"), ["LEAD"]);
        // Inheritance is one-way: the child does not gain the parent's grants.
        g.add_warehouse_privilege("LEAD", "WH2", "USAGE");
        assert_eq!(
            g.access(&chain(&["ANALYST"]), "WH2", "USAGE"),
            Access::NoKnownAccess
        );
    }

    #[test]
    fn multiple_paths_are_all_listed_without_repeating_roles() {
        let mut g = Graph::default();
        g.add_role_edge("TOP", "LEFT");
        g.add_role_edge("TOP", "RIGHT");
        g.add_role_edge("LEFT", "BASE");
        g.add_role_edge("RIGHT", "BASE");
        g.add_warehouse_privilege("BASE", "WH", "USAGE");
        let p = paths(g.access(&chain(&["TOP"]), "WH", "USAGE"));
        assert_eq!(
            p,
            [
                chain(&["TOP", "LEFT", "BASE"]),
                chain(&["TOP", "RIGHT", "BASE"])
            ]
        );
    }

    #[test]
    fn cycles_terminate() {
        let mut g = Graph::default();
        g.add_role_edge("A", "B");
        g.add_role_edge("B", "A");
        assert_eq!(
            g.access(&chain(&["A"]), "WH", "USAGE"),
            Access::NoKnownAccess
        );
        assert_eq!(g.inherited_roles("A"), ["B"]);
        assert_eq!(g.inheriting_roles("A"), ["B"]);
    }

    #[test]
    fn public_is_an_implicit_role() {
        let mut g = Graph::default();
        g.add_warehouse_privilege(PUBLIC, "WH", "USAGE");
        let Access::Granted { paths, .. } = g.access(&[], "WH", "USAGE") else {
            panic!("expected access");
        };
        assert_eq!(
            paths,
            [AccessPath {
                implicit: true,
                roles: chain(&[PUBLIC])
            }]
        );
    }

    #[test]
    fn privilege_kinds_are_distinct() {
        let mut g = Graph::default();
        g.add_warehouse_privilege("OPS", "WH", "MONITOR");
        assert_eq!(
            g.access(&chain(&["OPS"]), "WH", "USAGE"),
            Access::NoKnownAccess
        );
    }

    #[test]
    fn complete_data_without_a_path_is_no_known_access() {
        let g = Graph::default();
        assert_eq!(
            g.access(&chain(&["ANALYST"]), "WH", "USAGE"),
            Access::NoKnownAccess
        );
    }

    #[test]
    fn failed_dataset_makes_a_missing_path_unknown() {
        let mut g = Graph::default();
        g.mark_incomplete("warehouse_privileges");
        g.mark_incomplete("role_edges");
        g.mark_incomplete("users");
        assert_eq!(
            g.access(&chain(&["ANALYST"]), "WH", "USAGE"),
            Access::Unknown {
                missing: chain(&["role_edges", "warehouse_privileges"])
            }
        );
    }

    #[test]
    fn a_found_path_stays_definitive_when_data_is_incomplete() {
        let mut g = Graph::default();
        g.add_warehouse_privilege("ANALYST", "WH", "USAGE");
        g.mark_incomplete("role_edges");
        assert!(matches!(
            g.access(&chain(&["ANALYST"]), "WH", "USAGE"),
            Access::Granted { .. }
        ));
    }

    // 2^24 simple paths: an exhaustive walk would not finish.
    fn layered(g: &mut Graph) {
        for l in 0..24 {
            for a in 0..2 {
                for b in 0..2 {
                    g.add_role_edge(&format!("L{l}_{a}"), &format!("L{}_{b}", l + 1));
                }
            }
        }
    }

    #[test]
    fn dense_hierarchy_without_access_is_fast() {
        let mut g = Graph::default();
        layered(&mut g);
        assert_eq!(
            g.access(&chain(&["L0_0"]), "WH", "USAGE"),
            Access::NoKnownAccess
        );
    }

    #[test]
    fn dense_hierarchy_with_access_stops_at_the_cap() {
        let mut g = Graph::default();
        layered(&mut g);
        g.add_warehouse_privilege("L24_0", "WH", "USAGE");
        let Access::Granted { paths, truncated } = g.access(&chain(&["L0_0"]), "WH", "USAGE")
        else {
            panic!("expected access");
        };
        assert_eq!(paths.len(), MAX_PATHS);
        assert!(truncated);
    }

    #[test]
    fn path_listing_is_capped() {
        let mut g = Graph::default();
        for i in 0..(MAX_PATHS + 20) {
            let mid = format!("MID_{i:03}");
            g.add_role_edge("TOP", &mid);
            g.add_warehouse_privilege(&mid, "WH", "USAGE");
        }
        let Access::Granted { paths, truncated } = g.access(&chain(&["TOP"]), "WH", "USAGE") else {
            panic!("expected access");
        };
        assert_eq!(paths.len(), MAX_PATHS);
        assert!(truncated);
    }
}
