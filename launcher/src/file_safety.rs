//! Small file helpers for the launcher's backend: unique temporary files.
use std::path::{Path, PathBuf};

/// Where to copy `name` into `dir` before renaming it into place: its own name per copy, so two
/// threads completing the same file never write into the one the other just renamed.
pub(crate) fn unique_partial(dir: &Path, name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COPIES: AtomicUsize = AtomicUsize::new(0);
    let n = COPIES.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.partial-{}-{n}", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_partials_differ_per_call() {
        let dir = Path::new("reports");
        assert_ne!(
            unique_partial(dir, "a.json"),
            unique_partial(dir, "a.json")
        );
    }
}
