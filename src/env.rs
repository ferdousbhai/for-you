//! An environment as a value, so a test hands in its own and nothing reads
//! the process's behind a caller's back.
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub type Env = BTreeMap<String, String>;

const WHICH_CACHE_TTL: Duration = Duration::from_secs(60);

/// The process's own environment; variables that are not UTF-8 are left out.
pub fn current() -> Env {
    std::env::vars_os().filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))).collect()
}

/// A variable's trimmed value, when it has one.
pub(crate) fn var<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(|value| value.trim()).filter(|value| !value.is_empty())
}

/// The owner's home: `$HOME`, as every process of theirs has it.
pub fn home(env: &Env) -> PathBuf {
    PathBuf::from(var(env, "HOME").unwrap_or("/"))
}

/// The executable `name` resolves to on `env`'s `PATH`, or None.
pub(crate) fn which(name: &str, env: &Env) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    env.get("PATH")?.split(':').filter(|dir| !dir.is_empty()).map(|dir| PathBuf::from(dir).join(name)).find(|path| {
        // What `access(X_OK)` would say for the owner: a file with an execute bit.
        std::fs::metadata(path).is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
    })
}

struct WhichCacheState {
    path_env: Option<String>,
    entries: HashMap<String, (Option<PathBuf>, Instant)>,
}

/// Cached `$PATH` lookup table that avoids repeated directory stat scans on hot paths.
pub(crate) struct WhichCache {
    ttl: Duration,
    state: Mutex<WhichCacheState>,
}

impl Default for WhichCache {
    fn default() -> Self {
        Self::new()
    }
}

impl WhichCache {
    pub(crate) fn new() -> Self {
        Self::with_ttl(WHICH_CACHE_TTL)
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self { ttl, state: Mutex::new(WhichCacheState { path_env: None, entries: HashMap::new() }) }
    }

    pub(crate) fn resolve(&self, name: &str, env: &Env) -> Option<PathBuf> {
        let path_now = env.get("PATH");
        {
            let mut st = self.state.lock().unwrap();
            if st.path_env.as_deref() != path_now.map(String::as_str) {
                st.path_env = path_now.cloned();
                st.entries.clear();
            } else if let Some((cached, at)) = st.entries.get(name)
                && at.elapsed() < self.ttl
            {
                return cached.clone();
            }
        }
        let found = which(name, env);
        let mut st = self.state.lock().unwrap();
        if st.path_env.as_deref() == path_now.map(String::as_str) {
            st.entries.insert(name.to_string(), (found.clone(), Instant::now()));
        }
        found
    }

    pub(crate) fn invalidate(&self) {
        self.state.lock().unwrap().entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn which_cache_caches_hits_misses_invalidates_and_tracks_path_changes() {
        let dir = std::env::temp_dir().join(format!("for-you-which-cache-{}", crate::random::uuid()));
        let bin_a = dir.join("a");
        let bin_b = dir.join("b");
        std::fs::create_dir_all(&bin_a).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();

        let mut env = Env::new();
        env.insert("PATH".into(), bin_a.to_string_lossy().into_owned());
        let cache = WhichCache::with_ttl(Duration::from_secs(60));

        // Initial miss is cached even if binary is created right after.
        assert_eq!(cache.resolve("demo-tool", &env), None);
        let exe_a = bin_a.join("demo-tool");
        std::fs::write(&exe_a, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe_a, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(cache.resolve("demo-tool", &env), None, "cached miss should avoid rescanning until invalidated/TTL");

        // Explicit invalidate refreshes immediately.
        cache.invalidate();
        assert_eq!(cache.resolve("demo-tool", &env), Some(exe_a.clone()));

        // Deleting binary while cached still returns cached entry until invalidated or PATH changes.
        std::fs::remove_file(&exe_a).unwrap();
        assert_eq!(cache.resolve("demo-tool", &env), Some(exe_a));

        // Changing PATH resets the cache automatically.
        let exe_b = bin_b.join("demo-tool");
        std::fs::write(&exe_b, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe_b, std::fs::Permissions::from_mode(0o755)).unwrap();
        env.insert("PATH".into(), bin_b.to_string_lossy().into_owned());
        assert_eq!(cache.resolve("demo-tool", &env), Some(exe_b));

        // Expired TTL also re-scans.
        let fast_cache = WhichCache::with_ttl(Duration::from_millis(1));
        assert!(fast_cache.resolve("demo-tool", &env).is_some());
        std::fs::remove_file(bin_b.join("demo-tool")).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(fast_cache.resolve("demo-tool", &env), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
