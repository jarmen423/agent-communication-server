//! Wave task validation — disjoint write scopes and dependency checks.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use super::ids::validate_id;

/// Task definition from a `tasks.json` file passed to `hub-wave create`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WaveTaskInput {
    pub task_id: String,
    pub worker: String,
    pub goal: String,
    #[serde(default)]
    pub write_scope: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<String>,
    #[serde(default)]
    pub handoff_path: Option<String>,
    #[serde(default)]
    pub verify_cmd: Option<String>,
}

/// Most tasks one wave may define.
pub const MAX_TASKS: usize = 1000;
/// Most write scopes one task may declare.
pub const MAX_SCOPES_PER_TASK: usize = 1024;
/// Longest write scope, in bytes.
pub const MAX_SCOPE_LEN: usize = 1024;

/// Validate task definitions before persisting a wave.
///
/// Two scopes of different tasks overlap when they are the same path or one
/// is a parent of the other (`src` and `src/lib`). Any agent may send this
/// list (`wave.create`), and it is checked on the async runtime, so the check
/// must stay linear: comparing every pair of scopes took ~445 s of CPU for
/// one 1 MB request (1000 tasks × 110 scopes) and pinned a runtime worker.
pub fn validate_tasks(tasks: &[WaveTaskInput]) -> Result<()> {
    if tasks.is_empty() {
        bail!("tasks list must not be empty");
    }
    if tasks.len() > MAX_TASKS {
        bail!(
            "a wave may have at most {MAX_TASKS} tasks ({} given)",
            tasks.len()
        );
    }

    for task in tasks {
        validate_id("task_id", &task.task_id)?;
    }

    let ids: std::collections::HashSet<&str> = tasks.iter().map(|t| t.task_id.as_str()).collect();
    if ids.len() != tasks.len() {
        bail!("duplicate task_id values in tasks list");
    }

    for task in tasks {
        for dep in &task.dependencies {
            if !ids.contains(dep.as_str()) {
                bail!(
                    "task '{}' depends on unknown task_id '{}'",
                    task.task_id,
                    dep
                );
            }
            if dep == &task.task_id {
                bail!("task '{}' cannot depend on itself", task.task_id);
            }
        }
    }

    check_scopes(tasks)?;
    check_dependency_cycles(tasks)?;

    Ok(())
}

/// Reject write scopes of different tasks that overlap: the same path, or one
/// a `/`-parent of the other. Linear in the total scope length: every scope
/// is indexed once, then each scope looks up its own `/`-prefixes, which
/// finds every parent/child pair from the child's side.
fn check_scopes(tasks: &[WaveTaskInput]) -> Result<()> {
    use std::collections::HashMap;

    let mut owner: HashMap<&str, usize> = HashMap::new();
    for (i, task) in tasks.iter().enumerate() {
        if task.write_scope.len() > MAX_SCOPES_PER_TASK {
            bail!(
                "task '{}' declares {} write scopes (at most {MAX_SCOPES_PER_TASK})",
                task.task_id,
                task.write_scope.len()
            );
        }
        for scope in &task.write_scope {
            if scope.len() > MAX_SCOPE_LEN {
                bail!(
                    "task '{}' has a write scope longer than {MAX_SCOPE_LEN} bytes",
                    task.task_id
                );
            }
            if let Some(&j) = owner.get(scope.as_str()).filter(|&&j| j != i) {
                return overlap(tasks, j, scope, i, scope);
            }
            owner.insert(scope, i);
        }
    }
    for (i, task) in tasks.iter().enumerate() {
        for scope in &task.write_scope {
            for (k, _) in scope.match_indices('/') {
                let parent = &scope[..k];
                if let Some(&j) = owner.get(parent).filter(|&&j| j != i) {
                    return overlap(tasks, j, parent, i, scope);
                }
            }
        }
    }
    Ok(())
}

/// The overlap error, naming the earlier task first.
fn overlap(
    tasks: &[WaveTaskInput],
    a: usize,
    scope_a: &str,
    b: usize,
    scope_b: &str,
) -> Result<()> {
    let ((a, scope_a), (b, scope_b)) = if a <= b {
        ((a, scope_a), (b, scope_b))
    } else {
        ((b, scope_b), (a, scope_a))
    };
    bail!(
        "overlapping write scopes: task '{}' ({scope_a}) vs task '{}' ({scope_b})",
        tasks[a].task_id,
        tasks[b].task_id
    )
}

/// Reject dependency cycles. A cycle means tasks wait on each other forever —
/// the old client-side orchestrator hung silently in that case.
fn check_dependency_cycles(tasks: &[WaveTaskInput]) -> Result<()> {
    use std::collections::{HashMap, HashSet};

    // Kahn's algorithm: repeatedly resolve tasks with no unsatisfied deps.
    // Dependencies are deduplicated (`["root", "root"]` is one edge), and a
    // task counts as resolved only when its last dependency is actually
    // removed — so a repeated dependency can't resolve a node twice and mask
    // a cycle elsewhere.
    let mut unresolved: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut dependents: HashMap<&str, HashSet<&str>> = HashMap::new();
    for task in tasks {
        unresolved.insert(
            task.task_id.as_str(),
            task.dependencies.iter().map(|d| d.as_str()).collect(),
        );
        for dep in &task.dependencies {
            dependents
                .entry(dep.as_str())
                .or_default()
                .insert(task.task_id.as_str());
        }
    }

    let mut queue: Vec<&str> = unresolved
        .iter()
        .filter(|(_, deps)| deps.is_empty())
        .map(|(id, _)| *id)
        .collect();
    let mut resolved: HashSet<&str> = HashSet::new();
    while let Some(id) = queue.pop() {
        if !resolved.insert(id) {
            continue;
        }
        for dependent in dependents.get(id).into_iter().flatten() {
            if let Some(deps) = unresolved.get_mut(dependent) {
                if deps.remove(id) && deps.is_empty() {
                    queue.push(dependent);
                }
            }
        }
    }

    if resolved.len() != tasks.len() {
        let mut stuck: Vec<&str> = unresolved
            .iter()
            .filter(|(_, deps)| !deps.is_empty())
            .map(|(id, _)| *id)
            .collect();
        stuck.sort_unstable();
        bail!(
            "dependency cycle detected among tasks: {}",
            stuck.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, scopes: &[&str], deps: &[&str]) -> WaveTaskInput {
        WaveTaskInput {
            task_id: id.to_string(),
            worker: "worker-1".to_string(),
            goal: "do work".to_string(),
            write_scope: scopes.iter().map(|s| s.to_string()).collect(),
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            handoff_path: None,
            verify_cmd: None,
        }
    }

    #[test]
    fn accepts_disjoint_scopes() {
        let tasks = vec![task("a", &["src/foo"], &[]), task("b", &["src/bar"], &[])];
        assert!(validate_tasks(&tasks).is_ok());
    }

    #[test]
    fn rejects_overlapping_scopes() {
        let tasks = vec![task("a", &["src"], &[]), task("b", &["src/lib"], &[])];
        assert!(validate_tasks(&tasks).is_err());
    }

    #[test]
    fn rejects_unknown_dependency() {
        let tasks = vec![task("a", &["src/a"], &["missing"])];
        assert!(validate_tasks(&tasks).is_err());
    }

    #[test]
    fn rejects_direct_cycle() {
        // A → B and B → A: the old orchestrator hung forever on this.
        let tasks = vec![task("a", &["src/a"], &["b"]), task("b", &["src/b"], &["a"])];
        let err = validate_tasks(&tasks).unwrap_err();
        assert!(format!("{err}").contains("cycle"), "{err}");
    }

    #[test]
    fn rejects_indirect_cycle() {
        let tasks = vec![
            task("a", &["src/a"], &["b"]),
            task("b", &["src/b"], &["c"]),
            task("c", &["src/c"], &["a"]),
        ];
        assert!(validate_tasks(&tasks).is_err());
    }

    #[test]
    fn accepts_dag_with_partial_cycle_free_branch() {
        // A resolvable branch plus a cyclic pair still rejects, and the error
        // names only the stuck tasks.
        let tasks = vec![
            task("root", &["src/r"], &[]),
            task("a", &["src/a"], &["b", "root"]),
            task("b", &["src/b"], &["a"]),
        ];
        let err = validate_tasks(&tasks).unwrap_err();
        assert!(format!("{err}").contains("a"), "{err}");
        assert!(format!("{err}").contains("b"), "{err}");
        assert!(!format!("{err}").contains("root"), "{err}");
    }

    #[test]
    fn duplicate_dependencies_do_not_mask_a_cycle() {
        // Regression: `x` listing `root` three times used to be counted as
        // resolved three times, which made up for the stuck A↔B pair.
        let tasks = vec![
            task("root", &["src/r"], &[]),
            task("x", &["src/x"], &["root", "root", "root"]),
            task("a", &["src/a"], &["b"]),
            task("b", &["src/b"], &["a"]),
        ];
        let err = validate_tasks(&tasks).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("cycle"), "{msg}");
        assert!(msg.contains("a, b"), "{msg}");
    }

    #[test]
    fn duplicate_dependencies_alone_are_fine() {
        let tasks = vec![
            task("root", &["src/r"], &[]),
            task("x", &["src/x"], &["root", "root", "root"]),
        ];
        validate_tasks(&tasks).unwrap();
    }

    #[test]
    fn overlap_rules_match_the_pairwise_definition() {
        for (a, b, overlap) in [
            ("src", "src/lib", true),
            ("src/lib", "src", true),
            ("src", "src", true),
            ("src", "srcx", false),
            ("src", "src-x/y", false),
            ("src/a", "src/b", false),
            ("x//y", "x/", true),
            ("/abs", "", true),
            ("a/b/c", "a/b", true),
        ] {
            let tasks = vec![task("a", &[a], &[]), task("b", &[b], &[])];
            assert_eq!(validate_tasks(&tasks).is_err(), overlap, "{a:?} vs {b:?}");
        }
        // Within one task, overlapping or repeated scopes are fine.
        validate_tasks(&[task("a", &["src", "src/lib", "src"], &[])]).unwrap();
    }

    #[test]
    fn large_disjoint_scope_sets_validate_quickly() {
        // Regression: the pairwise check ran 6e9 comparisons (~445 s of CPU
        // in a release build) for this 1 MB request, on the async runtime.
        let tasks: Vec<WaveTaskInput> = (0..MAX_TASKS)
            .map(|t| {
                let scopes: Vec<String> = (0..110).map(|s| format!("{}", t * 110 + s)).collect();
                let refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
                task(&format!("t{t}"), &refs, &[])
            })
            .collect();
        let started = std::time::Instant::now();
        validate_tasks(&tasks).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn oversized_wave_definitions_are_refused() {
        let many: Vec<WaveTaskInput> = (0..=MAX_TASKS)
            .map(|t| task(&format!("t{t}"), &[], &[]))
            .collect();
        assert!(validate_tasks(&many).is_err());
        let scopes: Vec<String> = (0..=MAX_SCOPES_PER_TASK).map(|s| s.to_string()).collect();
        let refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
        assert!(validate_tasks(&[task("a", &refs, &[])]).is_err());
        let long = "x".repeat(MAX_SCOPE_LEN + 1);
        assert!(validate_tasks(&[task("a", &[&long], &[])]).is_err());
    }

    #[test]
    fn rejects_task_ids_that_are_not_one_token() {
        for bad in ["a.b", "a--b", "", "a b"] {
            let tasks = vec![task(bad, &["src/a"], &[])];
            assert!(validate_tasks(&tasks).is_err(), "{bad:?}");
        }
    }
}
