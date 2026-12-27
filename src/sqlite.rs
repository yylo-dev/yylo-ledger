//! Safe RAII wrapper around system `libsqlite3` (zero external Cargo crates).

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::marker::PhantomData;
use std::path::Path;
use std::ptr;

#[repr(C)]
struct Sqlite3Raw {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3StmtRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3ContextRaw {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3ValueRaw {
    _private: [u8; 0],
}

type SqliteDestructor = Option<unsafe extern "C" fn(*mut c_void)>;
type SqliteExecCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;
type SqliteScalarFunc =
    Option<unsafe extern "C" fn(*mut Sqlite3ContextRaw, c_int, *mut *mut Sqlite3ValueRaw)>;

const SQLITE_OK: c_int = 0;
const SQLITE_BUSY: c_int = 5;
const SQLITE_LOCKED: c_int = 6;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_NULL: c_int = 5;

const SQLITE_UTF8: c_int = 1;
const SQLITE_DETERMINISTIC: c_int = 0x0000_0800;

const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;

const MAX_BUSY_RETRIES: usize = 8;

#[cfg_attr(
    any(target_os = "windows", target_env = "musl"),
    link(name = "sqlite3", kind = "static")
)]
#[cfg_attr(
    not(any(target_os = "windows", target_env = "musl")),
    link(name = "sqlite3")
)]
extern "C" {
    fn sqlite3_open_v2(
        filename: *const c_char,
        pp_db: *mut *mut Sqlite3Raw,
        flags: c_int,
        z_vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close_v2(db: *mut Sqlite3Raw) -> c_int;
    fn sqlite3_errmsg(db: *mut Sqlite3Raw) -> *const c_char;
    fn sqlite3_exec(
        db: *mut Sqlite3Raw,
        sql: *const c_char,
        callback: SqliteExecCallback,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_prepare_v2(
        db: *mut Sqlite3Raw,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut Sqlite3StmtRaw,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut Sqlite3StmtRaw) -> c_int;
    fn sqlite3_reset(stmt: *mut Sqlite3StmtRaw) -> c_int;
    fn sqlite3_finalize(stmt: *mut Sqlite3StmtRaw) -> c_int;
    fn sqlite3_busy_timeout(db: *mut Sqlite3Raw, ms: c_int) -> c_int;
    fn sqlite3_create_function_v2(
        db: *mut Sqlite3Raw,
        z_function_name: *const c_char,
        n_arg: c_int,
        e_text_rep: c_int,
        p_app: *mut c_void,
        x_func: SqliteScalarFunc,
        x_step: SqliteScalarFunc,
        x_final: Option<unsafe extern "C" fn(*mut Sqlite3ContextRaw)>,
        x_destroy: SqliteDestructor,
    ) -> c_int;
    fn sqlite3_value_type(val: *mut Sqlite3ValueRaw) -> c_int;
    fn sqlite3_value_text(val: *mut Sqlite3ValueRaw) -> *const u8;
    fn sqlite3_value_bytes(val: *mut Sqlite3ValueRaw) -> c_int;
    fn sqlite3_result_null(ctx: *mut Sqlite3ContextRaw);
    fn sqlite3_result_text(
        ctx: *mut Sqlite3ContextRaw,
        val: *const c_char,
        n_bytes: c_int,
        destructor: SqliteDestructor,
    );
    fn sqlite3_changes(db: *mut Sqlite3Raw) -> c_int;
    fn sqlite3_bind_null(stmt: *mut Sqlite3StmtRaw, idx: c_int) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut Sqlite3StmtRaw, idx: c_int, val: i64) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut Sqlite3StmtRaw,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: SqliteDestructor,
    ) -> c_int;
    fn sqlite3_column_count(stmt: *mut Sqlite3StmtRaw) -> c_int;
    fn sqlite3_column_type(stmt: *mut Sqlite3StmtRaw, col: c_int) -> c_int;
    fn sqlite3_column_text(stmt: *mut Sqlite3StmtRaw, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut Sqlite3StmtRaw, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut Sqlite3StmtRaw, col: c_int) -> i64;
}

/// SQLite's `SQLITE_TRANSIENT` sentinel (`(void(*)(void*))-1`), instructing SQLite to copy bound
/// buffers immediately before returning.
#[inline]
fn sqlite_transient() -> SqliteDestructor {
    // SAFETY: Per SQLite C API contract, SQLITE_TRANSIENT is the sentinel pointer value -1
    // cast to the destructor function pointer type; SQLite checks pointer equality against -1
    // and never invokes it as a function.
    unsafe { std::mem::transmute::<isize, SqliteDestructor>(-1) }
}

/// Extract the latest SQLite error message safely (checking for null pointers).
fn last_error(db: *mut Sqlite3Raw, rc: c_int) -> String {
    if db.is_null() {
        return format!("sqlite error (code {rc})");
    }
    // SAFETY: `db` is a valid non-null sqlite3 handle; `sqlite3_errmsg` returns a UTF-8 C string
    // or NULL, and we guard against NULL before converting.
    let ptr = unsafe { sqlite3_errmsg(db) };
    if ptr.is_null() {
        return format!("sqlite error (code {rc})");
    }
    // SAFETY: `ptr` is non-null and NUL-terminated by SQLite.
    let msg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    format!("{msg} (code {rc})")
}

/// Parameter value bound to a prepared SQLite statement (`?1`, `?2`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlParam<'a> {
    Null,
    Int(i64),
    Text(&'a str),
}

/// RAII guard guaranteeing `sqlite3_finalize` is always invoked on statement drop.
struct StmtGuard {
    raw: *mut Sqlite3StmtRaw,
}

impl Drop for StmtGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was returned by `sqlite3_prepare_v2` and finalized exactly once.
            unsafe {
                sqlite3_finalize(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

/// Borrowed view over the current result row of a stepped SQLite statement.
pub struct SqlRow<'a> {
    stmt: *mut Sqlite3StmtRaw,
    _marker: PhantomData<&'a StmtGuard>,
}

impl<'a> SqlRow<'a> {
    fn col_in_bounds(&self, col: i32) -> bool {
        if col < 0 {
            return false;
        }
        // SAFETY: `self.stmt` is an active stepped statement held alive by `'a`.
        let count = unsafe { sqlite3_column_count(self.stmt) };
        col < count
    }

    /// Read a column as UTF-8 text, returning `None` for SQL `NULL` or out-of-bounds indices.
    pub fn get_text(&self, col: i32) -> Option<String> {
        if !self.col_in_bounds(col) {
            return None;
        }
        // SAFETY: `self.stmt` is valid and `col` is within `[0, column_count)`.
        unsafe {
            if sqlite3_column_type(self.stmt, col) == SQLITE_NULL {
                return None;
            }
            // SQLite requires calling `sqlite3_column_text` before `sqlite3_column_bytes`.
            let ptr = sqlite3_column_text(self.stmt, col);
            if ptr.is_null() {
                return None;
            }
            let len = sqlite3_column_bytes(self.stmt, col);
            if len <= 0 {
                return Some(String::new());
            }
            let bytes = std::slice::from_raw_parts(ptr, len as usize);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    /// Read a column as a signed 64-bit integer (returns `0` for `NULL` or out-of-bounds).
    pub fn get_i64(&self, col: i32) -> i64 {
        if !self.col_in_bounds(col) {
            return 0;
        }
        // SAFETY: `self.stmt` is valid and `col` is within `[0, column_count)`.
        unsafe { sqlite3_column_int64(self.stmt, col) }
    }

    /// Read a column as an unsigned 64-bit integer (negative values clamp to `0`).
    pub fn get_u64(&self, col: i32) -> u64 {
        let v = self.get_i64(col);
        if v < 0 {
            0
        } else {
            v as u64
        }
    }
}

/// Owned SQLite database connection with automatic `sqlite3_close_v2` cleanup on `Drop`.
pub struct SqliteDb {
    raw: *mut Sqlite3Raw,
}

impl Drop for SqliteDb {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` was opened by `sqlite3_open_v2` and closed once on Drop.
            unsafe {
                sqlite3_close_v2(self.raw);
            }
            self.raw = ptr::null_mut();
        }
    }
}

fn path_to_cstring(path: &Path) -> Result<CString, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("database path contains interior NUL byte: {}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let s = path
            .to_str()
            .ok_or_else(|| format!("database path is not valid UTF-8: {}", path.display()))?;
        CString::new(s)
            .map_err(|_| format!("database path contains interior NUL byte: {}", path.display()))
    }
}

#[inline]
fn is_busy_or_locked(rc: c_int) -> bool {
    let primary = rc & 0xFF;
    primary == SQLITE_BUSY || primary == SQLITE_LOCKED
}

#[inline]
fn busy_backoff(attempt: usize) {
    let millis = (5u64 << attempt.min(4)).min(80);
    std::thread::sleep(std::time::Duration::from_millis(millis));
}

/// Custom deterministic SQLite scalar function `yylo_lower(x)` performing full Unicode
/// case folding via Rust's `str::to_lowercase()` (SQLite's built-in `LOWER` is ASCII-only).
unsafe extern "C" fn yylo_lower_udf(
    ctx: *mut Sqlite3ContextRaw,
    argc: c_int,
    argv: *mut *mut Sqlite3ValueRaw,
) {
    if argc != 1 || argv.is_null() {
        sqlite3_result_null(ctx);
        return;
    }
    let arg0 = *argv;
    if arg0.is_null() || sqlite3_value_type(arg0) == SQLITE_NULL {
        sqlite3_result_null(ctx);
        return;
    }
    let ptr = sqlite3_value_text(arg0);
    if ptr.is_null() {
        sqlite3_result_text(ctx, b"\0".as_ptr() as *const c_char, 0, sqlite_transient());
        return;
    }
    let len = sqlite3_value_bytes(arg0);
    if len <= 0 {
        sqlite3_result_text(ctx, b"\0".as_ptr() as *const c_char, 0, sqlite_transient());
        return;
    }
    let bytes = std::slice::from_raw_parts(ptr, len as usize);
    let lowered = String::from_utf8_lossy(bytes).to_lowercase();
    let out_len = c_int::try_from(lowered.len()).unwrap_or(c_int::MAX);
    let out_ptr = if lowered.is_empty() {
        b"\0".as_ptr() as *const c_char
    } else {
        lowered.as_ptr() as *const c_char
    };
    sqlite3_result_text(ctx, out_ptr, out_len, sqlite_transient());
}

impl SqliteDb {
    fn open_raw(filename: &CString) -> Result<Self, String> {
        let mut raw: *mut Sqlite3Raw = ptr::null_mut();
        // SAFETY: `filename` is a valid NUL-terminated C string; `raw` receives the handle.
        let rc = unsafe {
            sqlite3_open_v2(
                filename.as_ptr(),
                &mut raw,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let err = last_error(raw, rc);
            if !raw.is_null() {
                // SAFETY: SQLite may allocate a handle even when open fails; close to avoid leaks.
                unsafe {
                    sqlite3_close_v2(raw);
                }
            }
            return Err(format!("failed to open sqlite db: {err}"));
        }
        if raw.is_null() {
            return Err("sqlite3_open_v2 returned null handle".to_string());
        }
        let db = Self { raw };
        // Configure busy_timeout immediately via C API before any PRAGMA/DDL executes.
        unsafe {
            sqlite3_busy_timeout(db.raw, 5000);
        }
        let fn_name = CString::new("yylo_lower").expect("static literal has no NUL");
        let udf_rc = unsafe {
            sqlite3_create_function_v2(
                db.raw,
                fn_name.as_ptr(),
                1,
                SQLITE_UTF8 | SQLITE_DETERMINISTIC,
                ptr::null_mut(),
                Some(yylo_lower_udf),
                None,
                None,
                None,
            )
        };
        if udf_rc != SQLITE_OK {
            return Err(format!(
                "failed to register yylo_lower sqlite function: {}",
                last_error(db.raw, udf_rc)
            ));
        }
        Ok(db)
    }

    /// Open (or create) a SQLite database at `path` and configure WAL mode, normal sync,
    /// 5-second busy timeout, and foreign key enforcement.
    pub fn open(path: &Path) -> Result<Self, String> {
        if path.as_os_str().is_empty() {
            return Err("database path must not be empty".to_string());
        }
        if path.as_os_str() != ":memory:" {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "failed to create parent directory '{}': {e}",
                            parent.display()
                        )
                    })?;
                }
            }
        }
        let existed_nonempty = std::fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false);
        // Pre-create with 0o600 atomically at open time on Unix (no brief 0o644 TOCTOU window).
        #[cfg(unix)]
        if !existed_nonempty && path.as_os_str() != ":memory:" {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .mode(0o600)
                .open(path);
        }
        let c_path = path_to_cstring(path)?;
        let db = Self::open_raw(&c_path)?;
        if !existed_nonempty {
            db.exec_batch(
                "PRAGMA busy_timeout=5000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA foreign_keys=ON;",
            )?;
        } else {
            db.exec_batch(
                "PRAGMA busy_timeout=5000;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA foreign_keys=ON;",
            )?;
        }
        Ok(db)
    }

    /// Open an isolated in-memory SQLite database (primarily for tests).
    pub fn open_in_memory() -> Result<Self, String> {
        let c_mem = CString::new(":memory:").expect("static literal has no NUL");
        let db = Self::open_raw(&c_mem)?;
        db.exec_batch("PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON;")?;
        Ok(db)
    }

    /// Execute one or more semicolon-separated SQL statements without parameters.
    /// Automatically retries boundedly on transient `SQLITE_BUSY` / `SQLITE_LOCKED`.
    pub fn exec_batch(&self, sql: &str) -> Result<(), String> {
        let c_sql =
            CString::new(sql).map_err(|_| "SQL batch contains interior NUL byte".to_string())?;
        for attempt in 0..=MAX_BUSY_RETRIES {
            let mut errmsg: *mut c_char = ptr::null_mut();
            // SAFETY: `self.raw` is a valid open connection; `c_sql` is NUL-terminated.
            let rc =
                unsafe { sqlite3_exec(self.raw, c_sql.as_ptr(), None, ptr::null_mut(), &mut errmsg) };
            if rc == SQLITE_OK {
                if !errmsg.is_null() {
                    // SAFETY: defensive free if SQLite populated errmsg despite SQLITE_OK.
                    unsafe {
                        sqlite3_free(errmsg as *mut c_void);
                    }
                }
                return Ok(());
            }
            let msg = if !errmsg.is_null() {
                // SAFETY: `errmsg` was allocated by SQLite and must be freed with `sqlite3_free`.
                let s = unsafe { CStr::from_ptr(errmsg) }.to_string_lossy().into_owned();
                unsafe {
                    sqlite3_free(errmsg as *mut c_void);
                }
                s
            } else {
                last_error(self.raw, rc)
            };
            if is_busy_or_locked(rc) && attempt < MAX_BUSY_RETRIES {
                busy_backoff(attempt);
                continue;
            }
            return Err(format!("sqlite exec_batch failed: {msg}"));
        }
        Err("sqlite exec_batch failed: busy retry budget exhausted".to_string())
    }

    fn prepare_and_bind(&self, sql: &str, params: &[SqlParam<'_>]) -> Result<StmtGuard, String> {
        if sql.as_bytes().contains(&0) {
            return Err("SQL statement contains interior NUL byte".to_string());
        }
        let n_byte = c_int::try_from(sql.len())
            .map_err(|_| "SQL statement length exceeds i32::MAX".to_string())?;
        let sql_ptr = if sql.is_empty() {
            b"\0".as_ptr() as *const c_char
        } else {
            sql.as_ptr() as *const c_char
        };

        let mut stmt_raw: *mut Sqlite3StmtRaw = ptr::null_mut();
        for attempt in 0..=MAX_BUSY_RETRIES {
            stmt_raw = ptr::null_mut();
            // SAFETY: `self.raw` is valid, `sql_ptr` points to `n_byte` readable bytes.
            let rc = unsafe {
                sqlite3_prepare_v2(self.raw, sql_ptr, n_byte, &mut stmt_raw, ptr::null_mut())
            };
            if rc == SQLITE_OK {
                break;
            }
            if !stmt_raw.is_null() {
                unsafe {
                    sqlite3_finalize(stmt_raw);
                }
            }
            if is_busy_or_locked(rc) && attempt < MAX_BUSY_RETRIES {
                busy_backoff(attempt);
                continue;
            }
            return Err(format!(
                "sqlite prepare failed: {}",
                last_error(self.raw, rc)
            ));
        }

        let guard = StmtGuard { raw: stmt_raw };
        if guard.raw.is_null() {
            return Ok(guard);
        }

        for (i, param) in params.iter().enumerate() {
            let idx = c_int::try_from(i + 1)
                .map_err(|_| "parameter index exceeds i32::MAX".to_string())?;
            // SAFETY: `guard.raw` is a valid prepared statement; `SQLITE_TRANSIENT` copies text.
            let bind_rc = unsafe {
                match param {
                    SqlParam::Null => sqlite3_bind_null(guard.raw, idx),
                    SqlParam::Int(v) => sqlite3_bind_int64(guard.raw, idx, *v),
                    SqlParam::Text(s) => {
                        let len = c_int::try_from(s.len())
                            .map_err(|_| "text parameter length exceeds i32::MAX".to_string())?;
                        let ptr = if s.is_empty() {
                            b"\0".as_ptr() as *const c_char
                        } else {
                            s.as_ptr() as *const c_char
                        };
                        sqlite3_bind_text(guard.raw, idx, ptr, len, sqlite_transient())
                    }
                }
            };
            if bind_rc != SQLITE_OK {
                return Err(format!(
                    "sqlite bind param {idx} failed: {}",
                    last_error(self.raw, bind_rc)
                ));
            }
        }

        Ok(guard)
    }

    /// Execute a parameterized DML/DDL statement and return the number of rows modified.
    /// Automatically retries boundedly on transient `SQLITE_BUSY` / `SQLITE_LOCKED`.
    pub fn execute(&self, sql: &str, params: &[SqlParam<'_>]) -> Result<usize, String> {
        let guard = self.prepare_and_bind(sql, params)?;
        if guard.raw.is_null() {
            return Ok(0);
        }
        let mut busy_attempts = 0usize;
        loop {
            // SAFETY: `guard.raw` is a valid prepared statement.
            let rc = unsafe { sqlite3_step(guard.raw) };
            match rc {
                SQLITE_DONE => break,
                SQLITE_ROW => continue,
                _ if is_busy_or_locked(rc) && busy_attempts < MAX_BUSY_RETRIES => {
                    unsafe {
                        sqlite3_reset(guard.raw);
                    }
                    busy_backoff(busy_attempts);
                    busy_attempts += 1;
                }
                _ => {
                    return Err(format!(
                        "sqlite execute failed: {}",
                        last_error(self.raw, rc)
                    ));
                }
            }
        }
        // SAFETY: `self.raw` is valid; returns modified row count for most recent statement.
        let changes = unsafe { sqlite3_changes(self.raw) };
        Ok(if changes < 0 { 0 } else { changes as usize })
    }

    /// Execute a parameterized query and map every result row with `f`.
    /// Automatically retries boundedly on transient `SQLITE_BUSY` / `SQLITE_LOCKED` before rows yield.
    pub fn query_rows<T, F>(
        &self,
        sql: &str,
        params: &[SqlParam<'_>],
        mut f: F,
    ) -> Result<Vec<T>, String>
    where
        F: FnMut(&SqlRow<'_>) -> Result<T, String>,
    {
        let guard = self.prepare_and_bind(sql, params)?;
        if guard.raw.is_null() {
            return Ok(Vec::new());
        }
        let mut results = Vec::new();
        let mut busy_attempts = 0usize;
        loop {
            // SAFETY: `guard.raw` is a valid prepared statement.
            let rc = unsafe { sqlite3_step(guard.raw) };
            match rc {
                SQLITE_ROW => {
                    let row = SqlRow {
                        stmt: guard.raw,
                        _marker: PhantomData,
                    };
                    results.push(f(&row)?);
                }
                SQLITE_DONE => break,
                _ if is_busy_or_locked(rc)
                    && results.is_empty()
                    && busy_attempts < MAX_BUSY_RETRIES =>
                {
                    unsafe {
                        sqlite3_reset(guard.raw);
                    }
                    busy_backoff(busy_attempts);
                    busy_attempts += 1;
                }
                _ => {
                    return Err(format!(
                        "sqlite query failed: {}",
                        last_error(self.raw, rc)
                    ));
                }
            }
        }
        Ok(results)
    }
}

/// Escape raw user search text into an FTS5 phrase-quoted query string.
///
/// Strips embedded NUL (`\0`) characters, splits on Unicode whitespace, wraps each non-empty
/// token in `"..."` with internal `"` characters doubled (`""`), and joins tokens with single
/// spaces. Returns `""` if no tokens remain.
pub fn escape_fts5_query(raw: &str) -> String {
    let cleaned: std::borrow::Cow<'_, str> = if raw.contains('\0') {
        std::borrow::Cow::Owned(raw.replace('\0', ""))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let mut out = String::new();
    for token in cleaned.split_whitespace() {
        if token.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push('"');
        for ch in token.chars() {
            if ch == '"' {
                out.push_str("\"\"");
            } else {
                out.push(ch);
            }
        }
        out.push('"');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_db(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        std::env::temp_dir()
            .join(format!("yylo_sqlite_test_{label}_{pid}_{nanos}"))
            .join("ledger.sqlite")
    }

    #[test]
    fn wal_mode_and_drop_cleanup() {
        let db_path = unique_temp_db("wal");
        let dir = db_path.parent().unwrap().to_path_buf();
        {
            let db = SqliteDb::open(&db_path).expect("open file db");
            let modes = db
                .query_rows("PRAGMA journal_mode;", &[], |row| {
                    Ok(row.get_text(0).unwrap_or_default())
                })
                .expect("query journal_mode");
            assert_eq!(modes.len(), 1);
            assert_eq!(modes[0].to_ascii_lowercase(), "wal");

            let fk = db
                .query_rows("PRAGMA foreign_keys;", &[], |row| Ok(row.get_i64(0)))
                .expect("query foreign_keys");
            assert_eq!(fk, vec![1]);

            db.exec_batch("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT);")
                .expect("create table");
            let n = db
                .execute(
                    "INSERT INTO kv (k, v) VALUES (?1, ?2);",
                    &[SqlParam::Text("hello"), SqlParam::Text("world")],
                )
                .expect("insert");
            assert_eq!(n, 1);
        }
        // Reopen after Drop to confirm clean close, persisted WAL header without re-setting,
        // and readable data.
        {
            let db = SqliteDb::open(&db_path).expect("reopen file db");
            let modes = db
                .query_rows("PRAGMA journal_mode;", &[], |row| {
                    Ok(row.get_text(0).unwrap_or_default())
                })
                .expect("query journal_mode after reopen");
            assert_eq!(modes, vec!["wal".to_string()]);
            let vals = db
                .query_rows("SELECT v FROM kv WHERE k = ?1;", &[SqlParam::Text("hello")], |r| {
                    Ok(r.get_text(0))
                })
                .expect("select after reopen");
            assert_eq!(vals, vec![Some("world".to_string())]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parameterized_inserts_nulls_and_embedded_nul_bytes() {
        let db = SqliteDb::open_in_memory().expect("open memory db");
        db.exec_batch("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, note TEXT, score INTEGER);")
            .expect("create table");

        // Embedded NUL byte in bound text must never panic.
        let with_nul = "before\0after";
        let changed = db
            .execute(
                "INSERT INTO items (id, name, note, score) VALUES (?1, ?2, ?3, ?4);",
                &[
                    SqlParam::Int(7),
                    SqlParam::Text(with_nul),
                    SqlParam::Null,
                    SqlParam::Int(-5),
                ],
            )
            .expect("insert with nul and null");
        assert_eq!(changed, 1);

        let rows = db
            .query_rows(
                "SELECT id, name, note, score FROM items WHERE id = ?1;",
                &[SqlParam::Int(7)],
                |r| {
                    Ok((
                        r.get_u64(0),
                        r.get_text(1),
                        r.get_text(2),
                        r.get_i64(3),
                        r.get_u64(3),
                        r.get_text(99), // out-of-bounds must safely return None
                    ))
                },
            )
            .expect("query row");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, 7);
        assert_eq!(rows[0].1.as_deref(), Some(with_nul));
        assert_eq!(rows[0].2, None);
        assert_eq!(rows[0].3, -5);
        assert_eq!(rows[0].4, 0);
        assert_eq!(rows[0].5, None);

        // Interior NUL in SQL text itself must return Err cleanly, not panic.
        assert!(db.exec_batch("SELECT 1;\0SELECT 2;").is_err());
        assert!(db.execute("SELECT \0;", &[]).is_err());
    }

    #[test]
    fn escape_fts5_query_handles_special_tokens() {
        assert_eq!(escape_fts5_query(""), "");
        assert_eq!(escape_fts5_query("   \t\n  "), "");
        assert_eq!(escape_fts5_query("v0.3"), r#""v0.3""#);
        assert_eq!(escape_fts5_query("foo-bar"), r#""foo-bar""#);
        assert_eq!(escape_fts5_query("a:b"), r#""a:b""#);
        assert_eq!(escape_fts5_query(r#""quoted""#), r#""""quoted""""#);
        assert_eq!(
            escape_fts5_query(r#"  v0.3   foo-bar  a:b  "quoted" "#),
            r#""v0.3" "foo-bar" "a:b" """quoted""""#
        );
        assert_eq!(escape_fts5_query("\0\0"), "");
        assert_eq!(escape_fts5_query("abc\0def"), r#""abcdef""#);
    }

    #[test]
    fn fts5_trigram_search_strips_nul_bytes_cleanly() {
        let db = SqliteDb::open_in_memory().expect("open memory db");
        db.exec_batch(
            "CREATE VIRTUAL TABLE docs_fts USING fts5(id UNINDEXED, body, tokenize='trigram');",
        )
        .expect("create fts5 trigram table");
        db.execute(
            "INSERT INTO docs_fts (id, body) VALUES (?1, ?2);",
            &[SqlParam::Text("d_nul"), SqlParam::Text("prefix abcdef suffix")],
        )
        .expect("insert doc");

        let escaped = escape_fts5_query("abc\0def");
        assert!(!escaped.contains('\0'));
        assert_eq!(escaped, r#""abcdef""#);

        let hits = db
            .query_rows(
                "SELECT id FROM docs_fts WHERE docs_fts MATCH ?1;",
                &[SqlParam::Text(&escaped)],
                |r| Ok(r.get_text(0).unwrap_or_default()),
            )
            .expect("FTS5 query with stripped NUL must not error");
        assert_eq!(hits, vec!["d_nul".to_string()]);
    }

    #[test]
    fn fts5_trigram_search_with_special_characters() {
        let db = SqliteDb::open_in_memory().expect("open memory db");
        db.exec_batch(
            "CREATE VIRTUAL TABLE docs_fts USING fts5(id UNINDEXED, body, tokenize='trigram');",
        )
        .expect("create fts5 trigram table");

        let samples = [
            ("d1", "Release v0.3 ships fast indexing"),
            ("d2", "Service foo-bar handles retries"),
            ("d3", "Key-value mapping a:b in config"),
            ("d4", r#"She said "quoted" literally"#),
        ];
        for (id, body) in samples {
            db.execute(
                "INSERT INTO docs_fts (id, body) VALUES (?1, ?2);",
                &[SqlParam::Text(id), SqlParam::Text(body)],
            )
            .expect("insert fts doc");
        }

        for (raw_q, expected_id) in [
            ("v0.3", "d1"),
            ("foo-bar", "d2"),
            ("a:b", "d3"),
            (r#""quoted""#, "d4"),
        ] {
            let escaped = escape_fts5_query(raw_q);
            let hits = db
                .query_rows(
                    "SELECT id FROM docs_fts WHERE docs_fts MATCH ?1;",
                    &[SqlParam::Text(&escaped)],
                    |r| Ok(r.get_text(0).unwrap_or_default()),
                )
                .unwrap_or_else(|e| panic!("FTS5 query failed for {raw_q} ({escaped}): {e}"));
            assert_eq!(
                hits,
                vec![expected_id.to_string()],
                "unexpected hits for query {raw_q}"
            );
        }
    }

    #[test]
    fn fts5_escape_handles_all_adversarial_operators_without_syntax_errors() {
        let db = SqliteDb::open_in_memory().expect("open memory db");
        db.exec_batch(
            "CREATE VIRTUAL TABLE docs_fts USING fts5(id UNINDEXED, body, tokenize='trigram case_sensitive 0');",
        )
        .expect("create fts5 table");
        db.execute(
            "INSERT INTO docs_fts (id, body) VALUES (?1, ?2);",
            &[
                SqlParam::Text("d1"),
                SqlParam::Text("foo-bar a:b a^b (foo) NOT OR AND NEAR/2 ' OR 1=1-- ***"),
            ],
        )
        .expect("insert");

        for q in [
            "foo-bar",
            "a:b",
            "\"unclosed",
            "***",
            "NOT",
            "NEAR/2",
            "(foo",
            "foo)",
            "a^b",
            "' OR 1=1--",
            "\"\"\"",
        ] {
            let escaped = escape_fts5_query(q);
            assert!(!escaped.is_empty());
            let res = db.query_rows(
                "SELECT id FROM docs_fts WHERE docs_fts MATCH ?1;",
                &[SqlParam::Text(&escaped)],
                |r| Ok(r.get_text(0).unwrap_or_default()),
            );
            assert!(res.is_ok(), "FTS5 crashed on query {q:?} ({escaped}): {res:?}");
        }
    }

    #[test]
    fn yylo_lower_unicode_udf_and_0600_permissions_and_busy_retry() {
        let db_path = unique_temp_db("unicode_busy");
        let dir = db_path.parent().unwrap().to_path_buf();
        {
            let db = SqliteDb::open(&db_path).expect("open db");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "sqlite db file must be created with 0o600");
            }

            let lowered = db
                .query_rows(
                    "SELECT yylo_lower(?1), yylo_lower(?2), yylo_lower(NULL);",
                    &[SqlParam::Text("ÜBER CAFÉ Ω"), SqlParam::Text("")],
                    |r| Ok((r.get_text(0), r.get_text(1), r.get_text(2))),
                )
                .expect("query yylo_lower");
            assert_eq!(
                lowered,
                vec![(Some("über café ω".to_string()), Some(String::new()), None)]
            );

            db.exec_batch("CREATE TABLE counters (id INTEGER PRIMARY KEY, v INTEGER);")
                .expect("create table");
        }

        // Concurrent multi-threaded writers contend on the same DB file; busy_timeout + retry
        // must allow every writer to commit cleanly without SQLITE_BUSY errors.
        let mut handles = Vec::new();
        for tid in 0..4i64 {
            let p = db_path.clone();
            handles.push(std::thread::spawn(move || {
                let db = SqliteDb::open(&p).expect("open concurrent db");
                for step in 0..15i64 {
                    let id = tid * 100 + step;
                    db.execute(
                        "INSERT INTO counters (id, v) VALUES (?1, ?2);",
                        &[SqlParam::Int(id), SqlParam::Int(step)],
                    )
                    .expect("concurrent insert");
                }
            }));
        }
        for h in handles {
            h.join().expect("join writer thread");
        }

        let db = SqliteDb::open(&db_path).expect("reopen");
        let count = db
            .query_rows("SELECT COUNT(*) FROM counters;", &[], |r| Ok(r.get_i64(0)))
            .expect("count");
        assert_eq!(count, vec![60]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
