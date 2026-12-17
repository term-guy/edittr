//! One immutable copy shared by readers of the current document revision.
//! Holding a single entry bounds retention even with hundreds of open tabs.
use crate::lsp::Revision;
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Snapshot(Option<(Revision, Arc<str>)>);

impl Snapshot {
    pub(super) fn get(&mut self, id: u64, version: u64, text: &str) -> Arc<str> {
        let key = (id, version);
        if let Some((revision, snapshot)) = &self.0
            && *revision == key
        {
            return Arc::clone(snapshot);
        }
        let snapshot: Arc<str> = Arc::from(text);
        self.0 = Some((key, Arc::clone(&snapshot)));
        snapshot
    }

    pub(super) fn retain(&mut self, active: Option<Revision>) {
        if self.0.as_ref().is_some_and(|(key, _)| Some(*key) != active) {
            self.0 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn readers_share_only_the_same_revision() {
        let mut cache = Snapshot::default();
        let old = cache.get(1, 0, "old");
        assert!(Arc::ptr_eq(&old, &cache.get(1, 0, "old")));
        let new = cache.get(1, 1, "new");
        assert_eq!(&*old, "old");
        assert_eq!(&*new, "new");
        assert_eq!(Arc::strong_count(&old), 1);
        let other = cache.get(2, 1, "other");
        assert_eq!(&*other, "other");
        cache.retain(Some((2, 1)));
        assert_eq!(Arc::strong_count(&other), 2);
        cache.retain(None);
        assert_eq!(Arc::strong_count(&other), 1);
    }

    #[test]
    #[ignore = "release performance benchmark"]
    fn benchmark_document_snapshots() {
        use std::{hint::black_box, time::Instant};
        for bytes in [64 * 1024, 2 * 1024 * 1024] {
            let text = "x".repeat(bytes);
            let rounds = 100;
            let start = Instant::now();
            for _ in 0..rounds {
                black_box(std::array::from_fn::<_, 4, _>(|_| black_box(&text).clone()));
            }
            let before = start.elapsed();
            let mut cache = Snapshot::default();
            let start = Instant::now();
            for version in 0..rounds {
                black_box(std::array::from_fn::<_, 4, _>(|_| cache.get(1, version, black_box(&text))));
            }
            let after = start.elapsed();
            eprintln!(
                "{bytes} bytes, four readers x {rounds} revisions: cloned {before:?}, shared {after:?}, text payload copied per revision {} -> {bytes} bytes",
                bytes * 4
            );
        }
    }
}
