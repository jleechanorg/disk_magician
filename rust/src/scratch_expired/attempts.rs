//! Operator-approved, producer-released build attempts. A parent is never a
//! deletion candidate while any of its attempts are registered.
use super::*;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Outcome {
    Success,
    Failed,
    Active,
    Evidence,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    #[serde(default, rename = "series")]
    _series: String,
    path: PathBuf,
    dev: u64,
    ino: u64,
    outcome: Outcome,
}

impl Attempt {
    fn matches(&self, actual: &Path, run: &Run) -> bool {
        self.dev == run.device
            && fs::symlink_metadata(actual).is_ok_and(|m| {
                m.is_dir() && m.uid() == uid(run) && (m.dev(), m.ino()) == (self.dev, self.ino)
            })
    }
}

#[derive(Default, Deserialize)]
pub(super) struct Groups(Vec<Vec<Attempt>>);

impl Groups {
    pub(super) fn load(run: &Run) -> io::Result<Self> {
        if run.system_tmp
            || run.home_cache_candidates.is_some()
            || !run.holds.ends_with("evidence-holds.json")
        {
            return Ok(Self::default());
        }
        let file = run.holds.with_file_name("build-attempts.json");
        let Some(m) = existing(&file)? else {
            return Ok(Self::default());
        };
        let invalid = || io::Error::other("invalid build-attempts.json");
        if !m.is_file() || m.uid() != uid(run) || m.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        let groups: Self = serde_json::from_slice(&fs::read(file)?).map_err(io::Error::other)?;
        let (mut seen, mut ids) = (BTreeSet::new(), BTreeSet::new());
        for group in &groups.0 {
            for a in group {
                if a.path.parent() != group[0].path.parent()
                    || a._series != group[0]._series
                    || !ids.insert((a.dev, a.ino))
                    || !a.path.starts_with(&run.root)
                    || a.path
                        .components()
                        .any(|c| matches!(c, Component::ParentDir))
                    || !seen.insert(&a.path)
                {
                    return Err(invalid());
                }
            }
        }
        if seen
            .iter()
            .any(|p| p.ancestors().skip(1).any(|a| seen.contains(&a.to_owned())))
        {
            return Err(invalid());
        }
        Ok(groups)
    }

    pub(super) fn protects(&self, path: &Path) -> bool {
        self.0.iter().flatten().any(|a| a.path.starts_with(path))
    }

    pub(super) fn released(&self, run: &Run, path: &Path, actual: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        if crate::preview::check_path(&run.root, parent, run.device).is_some()
            || crate::preview::protected_scope(&run.root, path)
        {
            return false;
        }
        // Only a specifically released build child may be reclaimed. The
        // surrounding lease (including an evidence run) stays intact.
        let Ok(rel) = path.strip_prefix(&run.root) else {
            return false;
        };
        if rel.starts_with("runs")
            && crate::scratch_target::build_bundle(&run.root, rel)
                .ok()
                .and_then(|b| scratch_lease::lookup_bundle_under_root(&b, &run.root).ok())
                .is_none()
        {
            return false;
        }
        self.0.iter().any(|group| {
            let Some(i) = group
                .iter()
                .rposition(|a| matches!(a.outcome, Outcome::Success))
            else {
                return false;
            };
            let last = &group[i];
            last.matches(&last.path, run)
                && group[..i].iter().any(|a| {
                    a.path == path
                        && matches!(a.outcome, Outcome::Success | Outcome::Failed)
                        && a.matches(actual, run)
                        && (a.dev, a.ino) != (last.dev, last.ino)
                })
        })
    }

    pub(super) fn expand(&self, run: &Run, found: &mut Vec<PathBuf>, plan: &mut Plan) {
        let mut released = BTreeSet::new();
        found.retain(|p| {
            if !self.protects(p) {
                return true;
            }
            for a in self.0.iter().flatten().filter(|a| a.path.starts_with(p)) {
                if a.path != *p && self.released(run, &a.path, &a.path) {
                    released.insert(a.path.clone());
                } else if run.paths.is_empty() {
                    plan.kept
                        .push((a.path.clone(), "kept:retained-attempt".into()));
                    plan.units.push(
                        json!({"path":a.path,"disposition":"kept:retained-attempt","parent":p,"gaps":[]}),
                    );
                }
            }
            false
        });
        found.extend(released.iter().cloned());
        plan.attempts = released;
    }
}
