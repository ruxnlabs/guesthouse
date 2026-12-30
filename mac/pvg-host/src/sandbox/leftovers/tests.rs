// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use std::os::unix::fs::symlink;

struct Cache(PathBuf);

impl Cache {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pvg-leftovers-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// A folder as macOS 27.3 leaves it.
    fn folder(&self, name: &str) -> PathBuf {
        let folder = self.0.join(name);
        for dir in ["air64_v29/ab", "applegpu_g18g/cd", "descriptor/ef", "reflection/01"] {
            fs::create_dir_all(folder.join(dir)).unwrap();
            fs::write(folder.join(dir).join("data"), b"x").unwrap();
        }
        fs::write(folder.join(STATE), b"state").unwrap();
        fs::write(folder.join(STATE_LOCK), b"").unwrap();
        folder
    }

    /// What a process that starts now and ends at once would remove.
    fn list(&self) -> Leftovers {
        claim(&self.0).unwrap().1
    }

    fn remove(&self) -> Outcome {
        self.list().remove(later())
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// When what the test makes now is old.
fn later() -> SystemTime {
    SystemTime::now() + QUIET + Duration::from_secs(60)
}

#[test]
fn what_an_ended_write_left_goes_and_the_rest_of_the_cache_stays() {
    let cache = Cache::new("ended");
    let gone = [cache.folder("gpuarchiver-0a1b2c"), cache.folder("gpuarchiver-ffffff")];
    let shaders = cache.0.join("16777235_451");
    fs::create_dir(&shaders).unwrap();
    fs::write(shaders.join("functions.data"), b"cache").unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 2, kept: 0 });
    assert!(gone.iter().all(|folder| !folder.exists()));
    assert_eq!(fs::read(shaders.join("functions.data")).unwrap(), b"cache");
    assert_eq!(fs::read_dir(&cache.0).unwrap().count(), 1);
}

#[test]
fn a_folder_somebody_works_in_stays() {
    let cache = Cache::new("locked");
    let folder = cache.folder("gpuarchiver-0a1b2c");
    let writer = File::open(folder.join(STATE_LOCK)).unwrap();
    writer.lock().unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 0, kept: 1 });
    assert!(folder.join("descriptor/ef/data").exists());
    writer.unlock().unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 1, kept: 0 });
}

#[test]
fn nothing_is_listed_while_another_process_has_the_cache() {
    let cache = Cache::new("claimed");
    let folder = cache.folder("gpuarchiver-0a1b2c");
    let (first, _) = claim(&cache.0).unwrap();
    let (second, list) = claim(&cache.0).unwrap();
    assert_eq!(list.remove(later()), Outcome::default());
    drop(first);
    assert_eq!(cache.remove(), Outcome::default()); // the second is still there
    drop(second);
    assert!(folder.join(STATE).exists());
    assert_eq!(cache.remove(), Outcome { removed: 1, kept: 0 });
}

#[test]
fn a_folder_that_changed_within_the_hour_stays() {
    let cache = Cache::new("fresh");
    cache.folder("gpuarchiver-0a1b2c");
    assert_eq!(cache.list().remove(SystemTime::now()), Outcome { removed: 0, kept: 1 });
    // a clock that was set back
    let past = SystemTime::now() - Duration::from_secs(86400);
    assert_eq!(cache.list().remove(past), Outcome { removed: 0, kept: 1 });
    // only one file of it is new
    let state = File::options().write(true).open(cache.0.join("gpuarchiver-0a1b2c").join(STATE)).unwrap();
    state.set_modified(later()).unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 0, kept: 1 });
}

#[test]
fn a_folder_made_after_metal_started_stays() {
    let cache = Cache::new("own");
    let old = cache.folder("gpuarchiver-000001");
    let list = cache.list();
    let own = cache.folder("gpuarchiver-000002");
    assert_eq!(list.remove(later()), Outcome { removed: 1, kept: 0 });
    assert!(!old.exists() && own.join(STATE).exists());
}

#[test]
fn other_names_and_other_contents_stay() {
    let cache = Cache::new("others");
    let names = ["gpuarchiver-0A1B2C", "gpuarchiver-0a1b2", "gpuarchiver-0a1b2c3", "gpuarchiver-0a1b2g"];
    let more = ["gpuarchiver-", "gpuarchiver", "my-gpuarchiver-0a1b2c", "gpuarchiver-0a1b2c.bak", "0a1b2c"];
    let others: Vec<_> = names.into_iter().chain(more).map(|name| cache.folder(name)).collect();
    assert_eq!(cache.remove(), Outcome::default());
    assert!(others.iter().all(|folder| folder.join(STATE).exists()));

    let extra = cache.folder("gpuarchiver-00000a");
    fs::write(extra.join("notes.txt"), b"mine").unwrap();
    let folder = cache.folder("gpuarchiver-00000b");
    fs::create_dir(folder.join("photos")).unwrap();
    let unlocked = cache.folder("gpuarchiver-00000c");
    fs::remove_file(unlocked.join(STATE_LOCK)).unwrap();
    fs::create_dir(cache.0.join("gpuarchiver-00000d")).unwrap();
    fs::write(cache.0.join("gpuarchiver-00000e"), b"a file").unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 0, kept: 5 });
    assert!(
        extra.join("notes.txt").exists() && folder.join("photos").exists() && unlocked.join(STATE).exists()
    );
}

#[test]
fn links_are_not_followed() {
    let cache = Cache::new("links");
    let outside = Cache::new("links-outside");
    let target = outside.folder("gpuarchiver-0a1b2c");
    symlink(&outside.0, cache.0.join("metal-cache")).unwrap();
    assert!(claim(&cache.0.join("metal-cache")).is_err());
    // the folder itself, its lock, and something further down
    symlink(&target, cache.0.join("gpuarchiver-0a1b2c")).unwrap();
    symlink(&target, cache.0.join("gpuarchiver-0a1b2c.gone")).unwrap();
    let lock = cache.folder("gpuarchiver-00000a").join(STATE_LOCK);
    fs::remove_file(&lock).unwrap();
    symlink(target.join(STATE_LOCK), &lock).unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 0, kept: 3 });
    symlink(&target, cache.folder("gpuarchiver-00000b").join("descriptor/link")).unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 1, kept: 3 });
    assert!(target.join("descriptor/ef/data").exists() && target.join(STATE_LOCK).exists());
}

#[test]
fn the_next_start_finishes_a_removal() {
    let cache = Cache::new("again");
    let half = cache.folder("gpuarchiver-0a1b2c.gone");
    fs::remove_file(half.join(STATE)).unwrap();
    fs::remove_file(half.join(STATE_LOCK)).unwrap();
    assert_eq!(cache.remove(), Outcome { removed: 1, kept: 0 });
    assert!(!half.exists());
}

#[test]
fn no_cache_is_nothing_to_do() {
    let cache = Cache::new("none");
    assert!(claim(&cache.0.join("metal-cache")).is_err());
    assert_eq!(cache.remove(), Outcome::default());
}
