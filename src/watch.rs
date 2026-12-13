//! Watches the directory of the open file so LaTeX-style "write a temp file
//! and rename it over the PDF" updates are noticed.
//!
//! Some file systems never report changes (WSL paths such as
//! `\\wsl.localhost\...` seen from Windows, network shares), so the file's
//! modification time and size are also checked once a second.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crossbeam_channel::{unbounded, Receiver, Sender};
use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, Debouncer};

const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub struct Watcher {
    _debouncer: Option<Debouncer<notify::RecommendedWatcher>>,
    stop: Arc<AtomicBool>,
    pub rx: Receiver<()>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Start watching `file`. Returns `None` only if no polling thread can be
/// started; without change events the file is still polled.
pub fn watch(file: &Path, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Watcher> {
    watch_with(file, wake, true)
}

fn watch_with(file: &Path, wake: Arc<dyn Fn() + Send + Sync>, events: bool) -> Option<Watcher> {
    let target: PathBuf = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let (tx, rx) = unbounded();
    // What was last reported, shared so a change seen by both the events and
    // the polling is reported once.
    let seen = Arc::new(Mutex::new(stamp(&target)));
    let debouncer = if events {
        watch_events(&target, tx.clone(), wake.clone(), seen.clone())
    } else {
        None
    };
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    std::thread::Builder::new()
        .name("watch-poll".into())
        .spawn(move || poll(&target, &s2, &seen, &tx, &*wake))
        .ok()?;
    Some(Watcher {
        _debouncer: debouncer,
        stop,
        rx,
    })
}

fn watch_events(
    target: &Path,
    tx: Sender<()>,
    wake: Arc<dyn Fn() + Send + Sync>,
    seen: Arc<Mutex<Option<Stamp>>>,
) -> Option<Debouncer<notify::RecommendedWatcher>> {
    let dir = target.parent()?.to_path_buf();
    let t2 = target.to_path_buf();
    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        move |res: notify_debouncer_mini::DebounceEventResult| {
            if let Ok(events) = res {
                let hit = events.iter().any(|e| {
                    e.path == t2
                        || std::fs::canonicalize(&e.path)
                            .map(|p| p == t2)
                            .unwrap_or_else(|_| e.path.file_name() == t2.file_name())
                });
                if hit {
                    *seen.lock().unwrap() = stamp(&t2);
                    let _ = tx.send(());
                    wake();
                }
            }
        },
    )
    .ok()?;
    debouncer
        .watcher()
        .watch(&dir, RecursiveMode::NonRecursive)
        .ok()?;
    Some(debouncer)
}

type Stamp = (SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn poll(
    path: &Path,
    stop: &AtomicBool,
    seen: &Mutex<Option<Stamp>>,
    tx: &Sender<()>,
    wake: &(dyn Fn() + Send + Sync),
) {
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL_INTERVAL);
        // A missing file is mid-replace; wait for it to come back.
        let Some(now) = stamp(path) else { continue };
        let changed = {
            let mut last = seen.lock().unwrap();
            let changed = *last != Some(now);
            *last = Some(now);
            changed
        };
        if changed {
            if tx.send(()).is_err() {
                return;
            }
            wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn polling_notices_in_place_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.pdf");
        std::fs::write(&file, b"one").unwrap();
        let w = watch_with(&file, Arc::new(|| {}), false).expect("watcher");
        // Like typst: rewrite the file in place.
        std::fs::write(&file, b"second version").unwrap();
        w.rx.recv_timeout(POLL_INTERVAL * 4)
            .expect("no event after an in-place write");
        // Nothing more without another change.
        assert!(w.rx.recv_timeout(POLL_INTERVAL * 2).is_err());
    }

    #[test]
    fn notices_rename_over_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.pdf");
        std::fs::write(&file, b"one").unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let w = watch(
            &file,
            Arc::new(move || {
                h.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .expect("watcher");
        std::thread::sleep(Duration::from_millis(300));
        // LaTeX style: write a new file, rename it over the old one.
        let tmp = dir.path().join("doc.pdf.tmp");
        std::fs::write(&tmp, b"two").unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        w.rx.recv_timeout(Duration::from_secs(5))
            .expect("no event after rename");
        // The event is sent before `wake` is called, so give it a moment.
        let woken_by = std::time::Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::SeqCst) == 0 {
            assert!(std::time::Instant::now() < woken_by, "wake was not called");
            std::thread::sleep(Duration::from_millis(10));
        }
        // FSEvents (macOS) can deliver the rename in more than one debounced
        // batch, so wait until the watcher has gone quiet before checking
        // that unrelated files do not trigger.
        // The quiet window is longer than the polling interval.
        let quiet_by = std::time::Instant::now() + Duration::from_secs(5);
        while w
            .rx
            .recv_timeout(POLL_INTERVAL + Duration::from_millis(500))
            .is_ok()
        {
            assert!(
                std::time::Instant::now() < quiet_by,
                "watcher never went quiet"
            );
        }
        // Unrelated files do not trigger.
        std::fs::write(dir.path().join("other.txt"), b"x").unwrap();
        assert!(w.rx.recv_timeout(Duration::from_millis(800)).is_err());
    }
}
