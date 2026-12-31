use std::fs::Metadata;

use std::time::UNIX_EPOCH;

pub(crate) fn allocated_bytes(metadata: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    allocation_from_blocks(metadata.blocks())
}

pub(crate) fn allocation_from_blocks(blocks: u64) -> u64 {
    blocks.saturating_mul(512)
}

pub(crate) fn time_epoch_nanos(value: std::time::SystemTime) -> Option<i64> {
    i64::try_from(value.duration_since(UNIX_EPOCH).ok()?.as_nanos()).ok()
}

pub(crate) fn created_epoch_nanos(metadata: &Metadata) -> Option<i64> {
    time_epoch_nanos(metadata.created().ok()?)
}

/// Run independent work concurrently while preserving input order.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    jobs: Option<usize>,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    if std::env::var_os("DISKM_BACKGROUND").is_some() {
        return items.iter().map(work).collect();
    }
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let next = AtomicUsize::new(0);
    let slots: Vec<_> = items.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..jobs.unwrap_or(cores.min(8)).min(items.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(item) = items.get(i) else { break };
                *slots[i].lock().unwrap() = Some(work(item));
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap().unwrap())
        .collect()
}
