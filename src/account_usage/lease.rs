//! Poll lease and demand marker shared by every session of one install
//! (spec 0.3.1 §5.4).
//!
//! The worker that holds `poll.lock` polls the sources and writes the state
//! files; every other worker follows. The OS drops the lock when the holder
//! exits, so a follower takes over on its next retry.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::history::{check_regular_file, open_private};

pub const LOCK_FILE: &str = "poll.lock";
pub const DEMAND_FILE: &str = "demand";
/// A follower re-reads state, retries the lease and touches demand this often.
pub const FOLLOWER_INTERVAL: Duration = Duration::from_secs(60);
/// A demand marker touched within this long means someone is watching.
pub const DEMAND_FRESH: Duration = Duration::from_secs(180);

/// The held poll lease; dropping it releases the lock.
#[derive(Debug)]
pub struct Lease {
    _file: File,
}

/// Takes the lease when no other worker holds it.
pub fn try_acquire(dir: &Path) -> std::io::Result<Option<Lease>> {
    let file = open_private(&dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lease { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Marks that this follower has subscribers, stamped when the file is
/// touched so a delayed follower never writes an older time over a newer one.
pub fn touch_demand(dir: &Path) -> std::io::Result<()> {
    touch(dir, DEMAND_FILE)
}

/// True when a follower touched the demand marker recently.
pub fn demand_is_fresh(dir: &Path, now: SystemTime) -> bool {
    is_fresh(dir, DEMAND_FILE, now)
}

/// Marks that a follower has a pane running `agent` (`usage.active_agents_only`).
pub fn touch_active(dir: &Path, agent: &str) -> std::io::Result<()> {
    touch(dir, &format!("active-{agent}"))
}

/// True when a follower reported a pane running `agent` recently.
pub fn active_is_fresh(dir: &Path, agent: &str, now: SystemTime) -> bool {
    is_fresh(dir, &format!("active-{agent}"), now)
}

fn touch(dir: &Path, name: &str) -> std::io::Result<()> {
    open_private(&dir.join(name))?.set_modified(SystemTime::now())
}

/// A marker dated in the future (clock change) counts only within the same
/// window.
fn is_fresh(dir: &Path, name: &str, now: SystemTime) -> bool {
    let path = dir.join(name);
    if !matches!(check_regular_file(&path), Ok(true)) {
        return false;
    }
    let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
        return false;
    };
    match now.duration_since(modified) {
        Ok(age) => age < DEMAND_FRESH,
        Err(ahead) => ahead.duration() < DEMAND_FRESH,
    }
}

/// The holder keeps polling at the normal rate while anyone watches.
pub fn someone_watching(own_subscribers: usize, demand_fresh: bool) -> bool {
    own_subscribers > 0 || demand_fresh
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_usage::history::prepare_dir;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kelpie-usage-lease-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        prepare_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn usage_lease_only_one_worker_holds_it_and_it_hands_over() {
        let dir = temp_dir("hold");
        let holder = try_acquire(&dir)
            .unwrap()
            .expect("first worker takes the lease");
        assert!(try_acquire(&dir).unwrap().is_none());
        drop(holder);
        // Windows may release a closed handle's lock a moment later.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut taken = try_acquire(&dir).unwrap();
        while taken.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            taken = try_acquire(&dir).unwrap();
        }
        assert!(taken.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_lease_demand_is_fresh_for_three_minutes() {
        let dir = temp_dir("demand");
        assert!(!demand_is_fresh(&dir, SystemTime::now()));
        touch_demand(&dir).unwrap();
        let now = SystemTime::now();
        assert!(demand_is_fresh(&dir, now + Duration::from_secs(179)));
        assert!(!demand_is_fresh(&dir, now + Duration::from_secs(181)));
        assert!(demand_is_fresh(&dir, now - Duration::from_secs(60)));
        assert!(!demand_is_fresh(&dir, now - Duration::from_secs(600)));
        assert!(someone_watching(1, false));
        assert!(someone_watching(0, true));
        assert!(!someone_watching(0, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn usage_lease_refuses_a_symlinked_lock() {
        let dir = temp_dir("link");
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join(LOCK_FILE)).unwrap();
        assert!(try_acquire(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
