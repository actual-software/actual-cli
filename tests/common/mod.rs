// ── Shared mutex for env-var serialization ───────────────────────────

/// Global mutex used by integration tests to serialize access to
/// environment variables. Integration tests cannot access
/// `actual_cli::testutil::ENV_MUTEX` from within the same process
/// context when it matters most, so we provide one here for
/// `tests/` modules that need it.
// Not every test binary uses ENV_MUTEX; suppress the warning for binaries
// that don't need it.
#[allow(dead_code)]
pub static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ── RAII env-var guard ───────────────────────────────────────────────

/// RAII guard that saves and restores (or removes) an environment variable.
///
/// On construction, saves the previous value and sets the new one.
/// On drop, restores the previous value (or removes the variable if it
/// was absent before). Requires `ENV_MUTEX` to be held by the caller.
// EnvGuard and its methods are only needed by some test binaries (e.g.
// lib_test). Suppress dead_code warnings for the binaries that don't use it.
#[allow(dead_code)]
pub struct EnvGuard {
    key: String,
    old: Option<String>,
}

impl EnvGuard {
    /// Set `key` to `val`, saving the previous value for restoration on drop.
    ///
    /// The `_lock` parameter must be a guard obtained from `ENV_MUTEX` (or
    /// equivalent). Requiring it here makes it a **compile error** to call
    /// this function without holding the mutex, preventing silent data races.
    #[allow(dead_code)]
    pub fn set(key: &str, val: &str, _lock: &std::sync::MutexGuard<'_, ()>) -> Self {
        let old = std::env::var(key).ok();
        #[allow(deprecated)]
        unsafe {
            std::env::set_var(key, val)
        };
        Self {
            key: key.to_string(),
            old,
        }
    }

    /// Remove `key`, saving the previous value for restoration on drop.
    ///
    /// The `_lock` parameter must be a guard obtained from `ENV_MUTEX` (or
    /// equivalent). Requiring it here makes it a **compile error** to call
    /// this function without holding the mutex, preventing silent data races.
    #[allow(dead_code)]
    pub fn remove(key: &str, _lock: &std::sync::MutexGuard<'_, ()>) -> Self {
        let old = std::env::var(key).ok();
        #[allow(deprecated)]
        unsafe {
            std::env::remove_var(key)
        };
        Self {
            key: key.to_string(),
            old,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => {
                #[allow(deprecated)]
                unsafe {
                    std::env::set_var(&self.key, v)
                }
            }
            None => {
                #[allow(deprecated)]
                unsafe {
                    std::env::remove_var(&self.key)
                }
            }
        }
    }
}
