//! Self-contained WAL SQLite wrapper (`state.sqlite`) over the system's `libsqlite3`.
//!
//! Consolidates `for-you.json`, `scores.json`, `dup_pairs.json`, `decision_audit.jsonl`,
//! `outbound.jsonl`, `inbox.json`, and `waits.json` into one mode-`0600` WAL database
//! (`$XDG_DATA_HOME/for-you/state.sqlite`) queryable via `sqlite3 -readonly -json`
//! without adding any external Rust crates.
use crate::private_file;
use std::ffi::{CStr, CString, c_char, c_double, c_int, c_void};
use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;

pub const STATE_DB_FILENAME: &str = "state.sqlite";

#[repr(C)]
struct RawDb {
    _opaque: [u8; 0],
}

#[repr(C)]
struct RawStmt {
    _opaque: [u8; 0],
}

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(filename: *const c_char, pp_db: *mut *mut RawDb, flags: c_int, z_vfs: *const c_char) -> c_int;
    fn sqlite3_close_v2(db: *mut RawDb) -> c_int;
    fn sqlite3_busy_timeout(db: *mut RawDb, ms: c_int) -> c_int;
    fn sqlite3_errmsg(db: *mut RawDb) -> *const c_char;
    fn sqlite3_exec(
        db: *mut RawDb,
        sql: *const c_char,
        callback: Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_prepare_v2(db: *mut RawDb, z_sql: *const c_char, n_byte: c_int, pp_stmt: *mut *mut RawStmt, pz_tail: *mut *const c_char) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut RawStmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_bind_double(stmt: *mut RawStmt, idx: c_int, val: c_double) -> c_int;
    fn sqlite3_bind_null(stmt: *mut RawStmt, idx: c_int) -> c_int;
    fn sqlite3_bind_text(stmt: *mut RawStmt, idx: c_int, val: *const c_char, n: c_int, destructor: usize) -> c_int;
    fn sqlite3_step(stmt: *mut RawStmt) -> c_int;
    fn sqlite3_column_type(stmt: *mut RawStmt, i_col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut RawStmt, i_col: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut RawStmt, i_col: c_int) -> c_double;
    fn sqlite3_column_text(stmt: *mut RawStmt, i_col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut RawStmt, i_col: c_int) -> c_int;
    fn sqlite3_finalize(stmt: *mut RawStmt) -> c_int;
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_NULL: c_int = 5;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;
/// `SQLITE_STATIC` (`0`): borrowed slices stay alive through `step` + `finalize` in `StmtGuard`.
const SQLITE_STATIC: usize = 0;

const SCHEMA_SQL: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;

CREATE TABLE IF NOT EXISTS kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS items (
    pos INTEGER PRIMARY KEY,
    id TEXT NOT NULL,
    kind TEXT NOT NULL,
    source TEXT NOT NULL,
    action TEXT NOT NULL,
    from_who TEXT NOT NULL,
    title TEXT NOT NULL,
    snippet TEXT NOT NULL,
    due TEXT,
    at INTEGER NOT NULL,
    json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS actions (
    pos INTEGER PRIMARY KEY,
    id TEXT NOT NULL,
    item_id TEXT NOT NULL,
    source TEXT NOT NULL,
    action TEXT NOT NULL,
    from_who TEXT NOT NULL,
    title TEXT NOT NULL,
    confidence REAL NOT NULL,
    dry_run INTEGER NOT NULL,
    undone INTEGER NOT NULL,
    at INTEGER NOT NULL,
    json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS scores (
    fingerprint TEXT PRIMARY KEY,
    keep REAL NOT NULL,
    action TEXT NOT NULL,
    scored_at INTEGER NOT NULL,
    json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS dup_pairs (
    pair_key TEXT PRIMARY KEY,
    is_dup INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS decision_audit (
    fingerprint TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    kept INTEGER NOT NULL,
    keep REAL NOT NULL,
    action TEXT NOT NULL,
    outcome TEXT,
    scored_at INTEGER NOT NULL,
    outcome_at INTEGER,
    title TEXT NOT NULL,
    json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_decision_audit_seq ON decision_audit(seq DESC);

CREATE TABLE IF NOT EXISTS decision_overrides (
    fingerprint TEXT PRIMARY KEY,
    item_id TEXT NOT NULL,
    source TEXT NOT NULL,
    kind TEXT NOT NULL,
    from_address TEXT NOT NULL,
    state_json TEXT NOT NULL,
    model_scores_json TEXT NOT NULL,
    outcome TEXT NOT NULL,
    at INTEGER NOT NULL,
    consolidated_run_id TEXT
);
CREATE INDEX IF NOT EXISTS idx_decision_overrides_at ON decision_overrides(at DESC);

CREATE TABLE IF NOT EXISTS outbound (
    id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    source TEXT NOT NULL,
    at INTEGER NOT NULL,
    json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_outbound_seq ON outbound(seq DESC);

CREATE TABLE IF NOT EXISTS inbox (
    pos INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    id TEXT NOT NULL,
    at INTEGER NOT NULL,
    from_who TEXT NOT NULL,
    line TEXT NOT NULL,
    json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS waits (
    pos INTEGER PRIMARY KEY,
    id TEXT NOT NULL,
    status TEXT NOT NULL,
    when_cond TEXT NOT NULL,
    repeat INTEGER NOT NULL,
    fire_count INTEGER NOT NULL,
    expires_at INTEGER,
    updated_at INTEGER NOT NULL,
    json TEXT NOT NULL
);
";

/// Resolve the `state.sqlite` file path for either a `.sqlite` file or a data directory.
pub fn db_path_for(path: &Path) -> PathBuf {
    if path.extension().and_then(|e| e.to_str()) == Some("sqlite") { path.to_path_buf() } else { path.join(STATE_DB_FILENAME) }
}

/// What for-youd 0.5.0 and older kept its state in, beside where `state.sqlite` is now.
const OLD_STATE_FILES: [&str; 7] =
    ["for-you.json", "scores.json", "dup_pairs.json", "decision_audit.jsonl", "outbound.jsonl", "inbox.json", "waits.json"];

/// Refuse a data directory that still holds the old state files and no `state.sqlite`: starting there would
/// look like every done, dismissed and snoozed item, wait and override had been lost.
pub fn refuse_unconverted(dir: &Path) -> Result<(), String> {
    if dir.join(STATE_DB_FILENAME).exists() {
        return Ok(());
    }
    let old: Vec<&str> = OLD_STATE_FILES.into_iter().filter(|name| dir.join(name).exists()).collect();
    if old.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} holds state of an older for-you ({}) and no {STATE_DB_FILENAME}. Convert it once with for-you's commit e267f21, or move those files away to start empty.",
        dir.display(),
        old.join(", ")
    ))
}

/// Parse one stored JSON value. One that does not read is an error, so a later save never writes over it.
pub fn parse_row<T: serde::de::DeserializeOwned>(what: &str, raw: &str) -> io::Result<T> {
    serde_json::from_str(raw)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("{what} in {STATE_DB_FILENAME} does not read: {error}")))
}

#[derive(Clone, Copy)]
pub enum Param<'a> {
    Null,
    Int(i64),
    Float(f64),
    Text(&'a str),
}

pub struct Row<'a> {
    stmt: *mut RawStmt,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl Row<'_> {
    pub fn int(&self, col: usize) -> i64 {
        unsafe { sqlite3_column_int64(self.stmt, col as c_int) }
    }

    pub fn opt_int(&self, col: usize) -> Option<i64> {
        let ty = unsafe { sqlite3_column_type(self.stmt, col as c_int) };
        if ty == SQLITE_NULL { None } else { Some(self.int(col)) }
    }

    pub fn float(&self, col: usize) -> f64 {
        unsafe { sqlite3_column_double(self.stmt, col as c_int) }
    }

    pub fn text(&self, col: usize) -> String {
        unsafe {
            let ptr = sqlite3_column_text(self.stmt, col as c_int);
            if ptr.is_null() {
                return String::new();
            }
            let len = sqlite3_column_bytes(self.stmt, col as c_int).max(0) as usize;
            let bytes = std::slice::from_raw_parts(ptr, len);
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    pub fn opt_text(&self, col: usize) -> Option<String> {
        let ty = unsafe { sqlite3_column_type(self.stmt, col as c_int) };
        if ty == SQLITE_NULL { None } else { Some(self.text(col)) }
    }
}

struct DbHandle(*mut RawDb);

// Access to `*mut RawDb` is serialized through `SqliteDb::conn: Mutex<DbHandle>`.
unsafe impl Send for DbHandle {}

impl Drop for DbHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sqlite3_close_v2(self.0);
            }
        }
    }
}

struct StmtGuard(*mut RawStmt);

impl Drop for StmtGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sqlite3_finalize(self.0);
            }
        }
    }
}

pub struct SqliteDb {
    path: PathBuf,
    conn: Mutex<DbHandle>,
}

pub struct Conn<'a> {
    path: &'a Path,
    guard: std::sync::MutexGuard<'a, DbHandle>,
}

fn ensure_private_db_file(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        private_file::ensure_private_dir(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("refusing symlink sqlite path {}", path.display())));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn enforce_wal_sidecar_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let base = path.as_os_str().to_string_lossy();
        for suffix in ["-wal", "-shm"] {
            let sidecar = PathBuf::from(format!("{base}{suffix}"));
            if let Ok(meta) = std::fs::symlink_metadata(&sidecar)
                && meta.file_type().is_file()
            {
                let _ = std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

fn db_error(raw: *mut RawDb, context: &str) -> io::Error {
    let detail = if raw.is_null() {
        "null handle".to_string()
    } else {
        unsafe {
            let msg = sqlite3_errmsg(raw);
            if msg.is_null() { "unknown sqlite error".to_string() } else { CStr::from_ptr(msg).to_string_lossy().into_owned() }
        }
    };
    io::Error::other(format!("{context}: {detail}"))
}

impl SqliteDb {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        ensure_private_db_file(&path)?;
        let c_path =
            CString::new(path.to_string_lossy().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sqlite path contains NUL"))?;
        let mut raw: *mut RawDb = ptr::null_mut();
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX;
        let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &raw mut raw, flags, ptr::null()) };
        let handle = DbHandle(raw);
        if rc != SQLITE_OK || handle.0.is_null() {
            return Err(db_error(handle.0, &format!("open {}", path.display())));
        }
        unsafe {
            sqlite3_busy_timeout(handle.0, 5_000);
        }
        let db = Self { path, conn: Mutex::new(handle) };
        {
            let conn = db.lock();
            conn.exec_batch(SCHEMA_SQL)?;
        }
        enforce_wal_sidecar_permissions(&db.path);
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn lock(&self) -> Conn<'_> {
        Conn { path: &self.path, guard: self.conn.lock().unwrap() }
    }
}

impl Conn<'_> {
    pub fn exec_batch(&self, sql: &str) -> io::Result<()> {
        let c_sql = CString::new(sql).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL contains NUL"))?;
        let mut errmsg: *mut c_char = ptr::null_mut();
        let rc = unsafe { sqlite3_exec(self.guard.0, c_sql.as_ptr(), None, ptr::null_mut(), &raw mut errmsg) };
        if rc != SQLITE_OK {
            let text = if errmsg.is_null() {
                db_error(self.guard.0, "sqlite3_exec").to_string()
            } else {
                let s = unsafe { CStr::from_ptr(errmsg) }.to_string_lossy().into_owned();
                unsafe { sqlite3_free(errmsg.cast()) };
                s
            };
            return Err(io::Error::other(format!("sqlite exec in {}: {text}", self.path.display())));
        }
        Ok(())
    }

    pub fn with_tx<T>(&self, f: impl FnOnce(&Self) -> io::Result<T>) -> io::Result<T> {
        self.exec_batch("BEGIN IMMEDIATE;")?;
        match f(self) {
            Ok(val) => {
                self.exec_batch("COMMIT;")?;
                enforce_wal_sidecar_permissions(self.path);
                Ok(val)
            }
            Err(err) => {
                let _ = self.exec_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    fn prepare_and_bind(&self, sql: &str, params: &[Param<'_>]) -> io::Result<StmtGuard> {
        let mut raw_stmt: *mut RawStmt = ptr::null_mut();
        let len = c_int::try_from(sql.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SQL too long"))?;
        let rc = unsafe { sqlite3_prepare_v2(self.guard.0, sql.as_ptr().cast(), len, &raw mut raw_stmt, ptr::null_mut()) };
        let guard = StmtGuard(raw_stmt);
        if rc != SQLITE_OK || guard.0.is_null() {
            return Err(db_error(self.guard.0, "sqlite3_prepare_v2"));
        }
        for (i, param) in params.iter().enumerate() {
            let idx = (i + 1) as c_int;
            let brc = unsafe {
                match *param {
                    Param::Null => sqlite3_bind_null(guard.0, idx),
                    Param::Int(v) => sqlite3_bind_int64(guard.0, idx, v),
                    Param::Float(v) => sqlite3_bind_double(guard.0, idx, v),
                    Param::Text(s) => {
                        let slen = c_int::try_from(s.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "text param too large"))?;
                        let ptr = if s.is_empty() { c"".as_ptr() } else { s.as_ptr().cast::<c_char>() };
                        sqlite3_bind_text(guard.0, idx, ptr, slen, SQLITE_STATIC)
                    }
                }
            };
            if brc != SQLITE_OK {
                return Err(db_error(self.guard.0, "sqlite3_bind"));
            }
        }
        Ok(guard)
    }

    pub fn execute(&self, sql: &str, params: &[Param<'_>]) -> io::Result<()> {
        let stmt = self.prepare_and_bind(sql, params)?;
        let rc = unsafe { sqlite3_step(stmt.0) };
        if rc != SQLITE_DONE && rc != SQLITE_ROW {
            return Err(db_error(self.guard.0, "sqlite3_step"));
        }
        Ok(())
    }

    pub fn query<T>(&self, sql: &str, params: &[Param<'_>], mut map: impl FnMut(&Row<'_>) -> T) -> io::Result<Vec<T>> {
        let stmt = self.prepare_and_bind(sql, params)?;
        let mut out = Vec::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let row = Row { stmt: stmt.0, _marker: std::marker::PhantomData };
                    out.push(map(&row));
                }
                SQLITE_DONE => break,
                _ => return Err(db_error(self.guard.0, "sqlite3_step")),
            }
        }
        Ok(out)
    }

    pub fn get_kv(&self, key: &str) -> io::Result<Option<String>> {
        let mut rows = self.query("SELECT value FROM kv WHERE key = ?1;", &[Param::Text(key)], |r| r.text(0))?;
        Ok(rows.pop())
    }

    pub fn set_kv(&self, key: &str, value: &str) -> io::Result<()> {
        self.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value;",
            &[Param::Text(key), Param::Text(value)],
        )
    }
}
