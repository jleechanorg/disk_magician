//! Read-only per-unit reclaim accounting for the expired sweep preview.
use serde_json::{json, Value};
use std::{collections::HashSet, fs, os::unix::fs::MetadataExt};

/// Regular-file content in one unit; a file is old when its mtime is at or before `cutoff`.
#[derive(Default)]
pub struct Tally {
    pub cutoff: i64,
    pub content: i64,
    pub files: [u64; 2],
    pub bytes: [u64; 2],
    links: HashSet<u64>,
}

impl Tally {
    pub fn add(&mut self, info: &fs::Metadata) {
        let m = info.mtime() * 1_000_000_000 + info.mtime_nsec();
        self.content = self.content.max(m * i64::from(info.is_file())); // every link
        if !info.is_file() || (info.nlink() > 1 && !self.links.insert(info.ino())) {
            return;
        }
        let old = usize::from(m <= self.cutoff);
        for i in 0..=old {
            self.files[i] += 1;
            self.bytes[i] += crate::scan::allocated_bytes(info);
        }
    }
}

pub fn totals(units: &[Value]) -> Value {
    let sum = |k: &str| {
        units
            .iter()
            .map(|u| u[k].as_u64().unwrap_or(0))
            .sum::<u64>()
    };
    let gaps = units
        .iter()
        .filter(|u| !u["gaps"].as_array().is_some_and(Vec::is_empty));
    json!({"units": units.len(), "files": sum("files"), "old_files": sum("old_files"),
        "bytes": sum("bytes"), "old_bytes": sum("old_bytes"),
        "eligible_bytes": sum("eligible_bytes"), "gap_units": gaps.count()})
}
