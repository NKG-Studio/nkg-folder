//! Disk-backed search. Only bounded scan batches and the first 500 hits enter Rust memory.
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::{borrow::Cow, ffi::OsStr};

const APPLICATION_ID: i64 = 0x4e4b4753;
const VERSION: i64 = 2;
const BLOCK: i64 = 128;
const FILTER_BITS: u32 = 13;
const FILTER_BYTES: usize = 1 << (FILTER_BITS - 3);
const SCHEMA: &str = "
CREATE TABLE state(id INTEGER PRIMARY KEY CHECK(id=1), count INTEGER NOT NULL CHECK(count>=0),
 revision INTEGER NOT NULL, generation INTEGER NOT NULL, dirty INTEGER NOT NULL,
 roots TEXT NOT NULL, checkpoints TEXT NOT NULL);
INSERT INTO state VALUES(1,0,0,0,1,'[]','[]');
CREATE TABLE parents(id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE);
CREATE TABLE files(id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name BLOB NOT NULL,
 directory INTEGER NOT NULL, seen INTEGER NOT NULL, UNIQUE(parent,name));
CREATE TABLE filters(id INTEGER PRIMARY KEY, bits BLOB NOT NULL);
CREATE TABLE blocks(id INTEGER PRIMARY KEY, data BLOB NOT NULL);
";

pub(super) struct Location {
    pub path: PathBuf,
    temporary: Option<tempfile::TempDir>,
}

#[cfg(test)]
impl Location {
    pub fn persistent(path: PathBuf) -> Self {
        Self {
            path,
            temporary: None,
        }
    }
}

impl Drop for Location {
    fn drop(&mut self) {
        if let Some(dir) = self.temporary.take() {
            let _ = crate::backend::user_io(|| dir.close().map_err(|e| e.to_string()));
        }
    }
}

// SQLite may open a WAL/journal or checkpoint on close, not just on Connection::open.
// Keep every SQLite operation (including destructors) at the GUI user's privilege level.
struct Db(Option<Connection>);

impl Db {
    fn open(path: &Path, reader: bool) -> Result<Self, String> {
        crate::backend::user_io(|| {
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | if reader {
                    OpenFlags::empty()
                } else {
                    OpenFlags::SQLITE_OPEN_CREATE
                };
            let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            conn.execute_batch(
                "PRAGMA cache_size=-65536; PRAGMA mmap_size=0; PRAGMA temp_store=FILE;",
            )
            .map_err(|e| e.to_string())?;
            if reader {
                conn.execute_batch("PRAGMA query_only=ON;")
                    .map_err(|e| e.to_string())?;
            }
            Ok(Self(Some(conn)))
        })
    }

    fn run<T>(
        &mut self,
        operation: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        crate::backend::user_io(|| operation(self.0.as_mut().unwrap()).map_err(|e| e.to_string()))
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            let _ = crate::backend::user_io(|| {
                drop(conn);
                Ok(())
            });
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub count: usize,
    pub revision: u64,
    pub dirty: bool,
    pub roots: String,
    pub checkpoints: String,
}

fn state(conn: &Connection) -> rusqlite::Result<State> {
    conn.query_row(
        "SELECT count,revision,dirty,roots,checkpoints FROM state WHERE id=1",
        [],
        |r| {
            Ok(State {
                count: r.get::<_, i64>(0)? as usize,
                revision: r.get::<_, i64>(1)? as u64,
                dirty: r.get(2)?,
                roots: r.get(3)?,
                checkpoints: r.get(4)?,
            })
        },
    )
}

pub(super) fn key(path: &Path) -> Vec<u8> {
    native(path.components().collect::<PathBuf>().as_os_str())
}

fn native(name: &OsStr) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        name.encode_wide().flat_map(u16::to_le_bytes).collect()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
}

fn path(bytes: Vec<u8>) -> rusqlite::Result<PathBuf> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        if !bytes.len().is_multiple_of(2) {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Blob,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid UTF-16 path",
                )),
            ));
        }
        Ok(OsString::from_wide(
            &bytes
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        )
        .into())
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes).into())
    }
}

pub(super) fn roots_key(roots: &[PathBuf]) -> String {
    serde_json::to_string(&roots.iter().map(|p| key(p)).collect::<Vec<_>>()).unwrap()
}

// Store the separator with the parent, including the special cases of drive roots,
// drive-relative paths and a path without a parent. Concatenation then needs no parsing.
fn parts(path: &Path) -> (&Path, Cow<'_, OsStr>) {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => (parent, Cow::Borrowed(name)),
        _ => (
            Path::new(""),
            Cow::Owned(path.components().collect::<PathBuf>().into_os_string()),
        ),
    }
}

fn parent_path(parent: &Path) -> PathBuf {
    let mut normalized: PathBuf = parent.components().collect();
    normalized.push("");
    normalized
}

fn prefix(parent: &Path) -> Vec<u8> {
    native(parent_path(parent).as_os_str())
}

#[cfg(test)]
fn join(mut parent: Vec<u8>, name: &[u8]) -> rusqlite::Result<PathBuf> {
    parent.extend_from_slice(name);
    path(parent)
}

fn fold(text: &str) -> String {
    if text.contains('\\') {
        text.replace('\\', "/").to_lowercase()
    } else {
        text.to_lowercase()
    }
}

// A byte trigram covers even one CJK character. Include the two windows spanning
// the parent/name boundary; a negative filter result must always be conclusive.
fn probes(trigram: &[u8]) -> [usize; 2] {
    let key = u32::from_le_bytes([trigram[0], trigram[1], trigram[2], 0]);
    let hash = key.wrapping_mul(0x9e37_79b1);
    [
        (hash >> (32 - FILTER_BITS)) as usize,
        (hash.rotate_left(FILTER_BITS) >> (32 - FILTER_BITS)) as usize,
    ]
}

// Only the current block is assembled in memory. Each run stores its folded
// parent once, then (slot, folded name) pairs. Deletions can leave holes in a run.
#[derive(Default)]
struct Block {
    data: Vec<u8>,
    bits: Vec<u8>,
    parent: i64,
    count_at: usize,
    tail: [u8; 2],
    tail_len: usize,
}

impl Block {
    fn index(&mut self, bytes: &[u8]) {
        for triple in bytes.windows(3) {
            for bit in probes(triple) {
                self.bits[bit / 8] |= 1 << (bit % 8);
            }
        }
    }

    fn text(&mut self, text: &str) {
        self.data
            .extend_from_slice(&(text.len() as u32).to_le_bytes());
        self.data.extend_from_slice(text.as_bytes());
        self.index(text.as_bytes());
    }

    fn push(&mut self, id: i64, parent: i64, prefix: &str, name: &str) {
        if self.data.is_empty() {
            self.bits.resize(FILTER_BYTES, 0);
        }
        if self.parent != parent || self.data.is_empty() {
            self.parent = parent;
            self.text(prefix);
            self.count_at = self.data.len();
            self.data.push(0);
            self.tail_len = prefix.len().min(2);
            self.tail[..self.tail_len]
                .copy_from_slice(&prefix.as_bytes()[prefix.len() - self.tail_len..]);
        }
        self.data[self.count_at] += 1;
        self.data.push(((id - 1) % BLOCK) as u8);
        self.text(name);
        let mut bridge = [0; 4];
        let len = self.tail_len + name.len().min(2);
        bridge[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
        bridge[self.tail_len..len].copy_from_slice(&name.as_bytes()[..len - self.tail_len]);
        self.index(&bridge[..len]);
    }

    fn load(conn: &Connection, number: i64) -> rusqlite::Result<Self> {
        let mut block = Self::default();
        let mut rows = conn.prepare_cached(
            "SELECT id,parent,name FROM files WHERE id>?1 AND id<=?2 ORDER BY id",
        )?;
        let mut rows = rows.query(params![number * BLOCK, (number + 1) * BLOCK])?;
        let mut prefix = String::new();
        while let Some(row) = rows.next()? {
            let parent = row.get(1)?;
            if parent != block.parent {
                let raw = conn
                    .prepare_cached("SELECT path FROM parents WHERE id=?1")?
                    .query_row([parent], |r| r.get(0))?;
                prefix = fold(&path(raw)?.to_string_lossy());
            }
            let name = path(row.get(2)?)?;
            block.push(row.get(0)?, parent, &prefix, &fold(&name.to_string_lossy()));
        }
        Ok(block)
    }

    fn save(&self, conn: &Connection, number: i64) -> rusqlite::Result<()> {
        if self.data.is_empty() {
            conn.prepare_cached("DELETE FROM filters WHERE id=?1")?
                .execute([number])?;
            conn.prepare_cached("DELETE FROM blocks WHERE id=?1")?
                .execute([number])?;
        } else {
            conn.prepare_cached("INSERT OR REPLACE INTO filters VALUES(?1,?2)")?
                .execute(params![number, self.bits])?;
            conn.prepare_cached("INSERT OR REPLACE INTO blocks VALUES(?1,?2)")?
                .execute(params![number, self.data])?;
        }
        Ok(())
    }
}

pub(super) struct Writer {
    db: Db,
    pub location: Arc<Location>,
    rescan: bool,
    // Full scans mark existing row IDs in RAM instead of rewriting every SQLite page.
    // A crash leaves dirty=1; the next scan starts with a new bitmap.
    seen: Option<Vec<u64>>,
}

impl Writer {
    pub fn open(cache: Option<PathBuf>, stop: Arc<AtomicBool>) -> Result<Self, String> {
        let location = Arc::new(crate::backend::user_io(|| match cache {
            Some(path) => Ok(Location {
                path,
                temporary: None,
            }),
            None => {
                let dir = tempfile::Builder::new()
                    .prefix(".nkg-index-")
                    .tempdir()
                    .map_err(|e| e.to_string())?;
                Ok(Location {
                    path: dir.path().join(CACHE_NAME),
                    temporary: Some(dir),
                })
            }
        })?);
        let mut db = Db::open(&location.path, false)?;
        db.run(|conn| {
            let id: i64 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
            let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
            if tables == 0 && id == 0 && version == 0 {
                let tx = conn.transaction()?;
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)?;
                tx.pragma_update(None, "user_version", VERSION)?;
                tx.commit()?;
            } else if id != APPLICATION_ID || version != VERSION {
                return Err(rusqlite::Error::InvalidParameterName("不支持的搜索数据库版本；请保留原文件并更换索引路径".into()));
            }
            conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=1000;")?;
            conn.progress_handler(10_000, Some(move || stop.load(Ordering::Relaxed)))?;
            Ok(())
        })?;
        Ok(Self {
            db,
            location,
            rescan: false,
            seen: None,
        })
    }

    pub fn state(&mut self) -> Result<State, String> {
        self.db.run(|conn| state(conn))
    }

    pub fn begin_scan(&mut self, full: bool) -> Result<i64, String> {
        let (generation, rescan) = self.db.run(|conn| {
            conn.query_row("UPDATE state SET dirty=1,generation=generation+1 WHERE id=1 RETURNING generation,count>0", [], |r| Ok((r.get(0)?, r.get(1)?)))
        })?;
        self.rescan = rescan;
        self.seen = if full && rescan {
            let last: i64 = self.db.run(|conn| {
                conn.query_row("SELECT coalesce(max(id),0) FROM files", [], |r| r.get(0))
            })?;
            // Sparse IDs can survive a large cleanup. Bound memory and use the
            // ordinary generation sweep instead for unusually large row IDs.
            (1..=512 * 1024 * 1024)
                .contains(&last)
                .then(|| vec![0; (last as usize).div_ceil(64)])
        } else {
            None
        };
        Ok(generation)
    }

    pub fn insert(&mut self, items: Vec<Item>, generation: i64) -> Result<State, String> {
        let rescan = self.rescan;
        let seen = &mut self.seen;
        self.db.run(|conn| {
            let tx = conn.transaction()?;
            let mut added = 0i64;
            let mut changed = false;
            {
                let mut lookup = tx.prepare_cached("SELECT id FROM parents WHERE path=?1")?;
                let mut create = tx.prepare_cached("INSERT INTO parents(path) VALUES(?1)")?;
                let mut insert = tx.prepare_cached("INSERT INTO files(parent,name,directory,seen) VALUES(?1,?2,?3,?4) ON CONFLICT(parent,name) DO NOTHING")?;
                let mut mark = tx.prepare_cached("UPDATE files SET seen=?4 WHERE parent=?1 AND name=?2 AND directory=?3")?;
                let mut existing = tx.prepare_cached("SELECT id,directory FROM files WHERE parent=?1 AND name=?2")?;
                let mut update = tx.prepare_cached("UPDATE files SET directory=?3,seen=?4 WHERE parent=?1 AND name=?2")?;
                let mut last_parent = None;
                let mut parent = 0;
                let mut folded_parent = String::new();
                let mut normalized = PathBuf::new();
                let mut pending: Option<(i64, Block)> = None;
                for item in &items {
                    let (dir, name) = parts(&item.path);
                    if last_parent != Some(dir.as_os_str()) {
                        normalized = parent_path(dir);
                        let raw = native(normalized.as_os_str());
                        parent = match lookup.query_row([&raw], |r| r.get::<_,i64>(0)).optional()? {
                            Some(id) => id,
                            None => create.insert([&raw])?,
                        };
                        last_parent = Some(dir.as_os_str());
                        folded_parent.clear();
                    }
                    let bytes = native(&name);
                    let args = params![parent, bytes, item.directory, generation];
                    if let Some(bits) = seen {
                        if let Some((id, directory)) = existing.query_row(params![parent, bytes], |row| Ok((row.get::<_,i64>(0)? as usize, row.get::<_,bool>(1)?))).optional()? {
                            if let Some(word) = bits.get_mut((id - 1) / 64) {
                                *word |= 1 << ((id - 1) % 64);
                            }
                            if directory != item.directory {
                                update.execute(args)?;
                                changed = true;
                            }
                            continue;
                        }
                    } else if rescan && mark.execute(args)? != 0 {
                        continue;
                    }
                    if insert.execute(args)? == 0 {
                        if rescan || mark.execute(args)? == 0 {
                            update.execute(args)?;
                            changed = true;
                        }
                        continue;
                    }
                    added += 1;
                    let id = tx.last_insert_rowid();
                    let number = (id - 1) / BLOCK;
                    if pending.as_ref().is_none_or(|(n, _)| *n != number) {
                        if let Some((n, block)) = pending.take() {
                            block.save(&tx, n)?;
                        }
                        if (id - 1) % BLOCK != 0 {
                            // A batch or a previous deletion left a partially filled block.
                            // Its SQL snapshot already includes this row.
                            pending = Some((number, Block::load(&tx, number)?));
                            continue;
                        }
                        pending = Some((number, Block::default()));
                    }
                    if folded_parent.is_empty() {
                        folded_parent = fold(&normalized.to_string_lossy());
                    }
                    pending.as_mut().unwrap().1.push(id, parent, &folded_parent, &fold(&name.to_string_lossy()));
                }
                if let Some((n, block)) = pending {
                    block.save(&tx, n)?;
                }
            }
            if added != 0 || changed {
                tx.execute("UPDATE state SET count=count+?1,revision=revision+1 WHERE id=1", [added])?;
            }
            let result = state(&tx)?;
            tx.commit()?;
            Ok(result)
        })
    }

    // Mark-and-sweep in disk transactions: keep existing search results during a rescan,
    // and remove stale entries only after enumeration finishes. A crash leaves dirty=1.
    pub fn prune(
        &mut self,
        roots: &[PathBuf],
        generation: i64,
        all: bool,
        mut publish: impl FnMut(State),
    ) -> Result<(), String> {
        // A fresh database contains only rows from this generation.
        if !self.rescan {
            return Ok(());
        }
        // Group independent changes into the same transaction. A rename storm in one
        // directory should rebuild each affected search block once, not once per name.
        let seen = self.seen.take();
        let mut cursor = 0usize;
        let mut last_id = 0i64;
        let mut scope = 0;
        let mut resume = None;
        while all || scope < roots.len() {
            let result = self.db.run(|conn| {
                let tx = conn.transaction()?;
                let mut rows = Vec::new();
                let collect = |r: &rusqlite::Row<'_>| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?));
                if let Some(bits) = &seen {
                    let mut select = tx.prepare_cached("SELECT id,parent FROM files WHERE id>?1 AND id<=?2 AND seen<>?3 ORDER BY id")?;
                    while cursor < bits.len() && rows.len() < 4096 {
                        if bits[cursor] == u64::MAX {
                            cursor += 1;
                            continue;
                        }
                        let start = cursor;
                        while cursor < bits.len() && bits[cursor] != u64::MAX && cursor - start < 64 {
                            cursor += 1;
                        }
                        for row in select.query_map(params![start as i64 * 64, cursor as i64 * 64, generation],collect)? {
                            let (id,parent) = row?;
                            let slot = id as usize - 1;
                            if bits[slot/64] & (1 << (slot%64)) == 0 {
                                rows.push((id,parent));
                            }
                        }
                    }
                } else if all {
                    let mut select = tx.prepare_cached("SELECT id,parent FROM files WHERE id>?1 AND seen<>?2 ORDER BY id LIMIT 4096")?;
                    for row in select.query_map(params![last_id,generation],collect)? {
                        rows.push(row?);
                    }
                    if let Some(&(last, _)) = rows.last() { last_id = last; }
                } else {
                    let mut exact = tx.prepare_cached(
                        "SELECT id,parent FROM files WHERE parent=(SELECT id FROM parents WHERE path=?1)
                         AND name=?2 AND seen<>?3",
                    )?;
                    let mut children = tx.prepare_cached(
                        "SELECT f.id,f.parent FROM parents p CROSS JOIN files f ON f.parent=p.id
                         WHERE p.path>=?1 AND p.path<?2 AND f.seen<>?3 ORDER BY p.path,f.name LIMIT ?4",
                    )?;
                    while scope < roots.len() && rows.len() < 4096 {
                        let root = &roots[scope];
                        let mut upper = prefix(root);
                        let lower = if let Some(lower) = resume.take() {
                            lower
                        } else {
                            let (dir, name) = parts(root);
                            if let Some(row) = exact.query_row(params![prefix(dir),native(&name),generation],collect).optional()? {
                                rows.push(row);
                            }
                            upper.clone()
                        };
                        // The terminating separator excludes siblings such as a vs ab.
                        if let Some(last) = upper.last_mut() { *last += 1; }
                        let before = rows.len();
                        let limit = (4096 - before) as i64;
                        for row in children.query_map(params![lower,upper,generation,limit],collect)? {
                            rows.push(row?);
                        }
                        if rows.len() == 4096 {
                            resume = Some(if limit == 0 { lower } else {
                                tx.query_row("SELECT path FROM parents WHERE id=?1", [rows.last().unwrap().1], |r| r.get::<_, Vec<u8>>(0))?
                            });
                        } else {
                            scope += 1;
                        }
                    }
                }
                if rows.is_empty() { return Ok(None); }
                remove_rows(&tx, &mut rows)?;
                let result = state(&tx)?;
                tx.commit()?;
                Ok(Some(result))
            })?;
            let Some(result) = result else { break };
            publish(result);
        }
        Ok(())
    }

    pub fn finish(
        &mut self,
        roots: &[PathBuf],
        checkpoints: &[Checkpoint],
    ) -> Result<State, String> {
        let checkpoints = serde_json::to_string(checkpoints).map_err(|e| e.to_string())?;
        self.db.run(|conn| {
            conn.execute(
                "UPDATE state SET roots=?1,checkpoints=?2,dirty=0 WHERE id=1 AND (dirty<>0 OR roots<>?1 OR checkpoints<>?2)",
                params![roots_key(roots), checkpoints],
            )?;
            state(conn)
        })
    }
}

fn remove_rows(conn: &Connection, rows: &mut Vec<(i64, i64)>) -> rusqlite::Result<()> {
    rows.sort_unstable_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    let count = rows.len() as i64;
    // A directory is often inserted in consecutive runs. Delete each run in
    // one statement, never crossing an unrelated row or a survivor of a retry.
    let mut remove = conn.prepare_cached("DELETE FROM files WHERE id BETWEEN ?1 AND ?2")?;
    for run in rows.chunk_by(|a, b| b.0 - a.0 == 1) {
        remove.execute([run[0].0, run[run.len() - 1].0])?;
    }
    for group in rows.chunk_by(|a, b| (a.0 - 1) / BLOCK == (b.0 - 1) / BLOCK) {
        let number = (group[0].0 - 1) / BLOCK;
        let block = if group.len() == BLOCK as usize {
            Block::default()
        } else {
            Block::load(conn, number)?
        };
        block.save(conn, number)?;
    }
    rows.sort_unstable_by_key(|r| r.1);
    rows.dedup_by_key(|r| r.1);
    let mut clean = conn.prepare_cached(
        "DELETE FROM parents WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM files WHERE parent=?1)",
    )?;
    for &(_, parent) in rows.iter() {
        clean.execute([parent])?;
    }
    conn.execute(
        "UPDATE state SET count=count-?1,revision=revision+1 WHERE id=1",
        [count],
    )?;
    Ok(())
}

fn corrupt() -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Blob,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "损坏的搜索索引块",
        )),
    )
}

fn blob<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<&'a [u8]> {
    row.get_ref(column)?.as_blob().map_err(|_| corrupt())
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> rusqlite::Result<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n).ok_or_else(corrupt)?;
    *input = tail;
    Ok(head)
}

fn take_text<'a>(input: &mut &'a [u8]) -> rusqlite::Result<&'a str> {
    let len = u32::from_le_bytes(take(input, 4)?.try_into().map_err(|_| corrupt())?);
    std::str::from_utf8(take(input, len as usize)?).map_err(|_| corrupt())
}

// Borrow one block at a time directly from SQLite. Resolve native paths only for
// hits in the first page. The remaining count uses the same cursor and transaction.
struct Matcher<'a> {
    words: Vec<&'a str>,
    required: Vec<&'a str>,
    joined: String,
}

impl Matcher<'_> {
    fn scan(
        &mut self,
        number: i64,
        mut data: &[u8],
        mut hit: impl FnMut(i64) -> rusqlite::Result<bool>,
    ) -> rusqlite::Result<()> {
        if data.is_empty() {
            return Err(corrupt());
        }
        let mut previous = None;
        while !data.is_empty() {
            let prefix = take_text(&mut data)?;
            let count = take(&mut data, 1)?[0];
            if count == 0 {
                return Err(corrupt());
            }
            self.required.clear();
            self.required.extend(
                self.words
                    .iter()
                    .copied()
                    .filter(|word| !prefix.contains(word)),
            );
            let crossing = self.required.iter().any(|word| word.contains('/'));
            if crossing {
                self.joined.clear();
                self.joined.push_str(prefix);
            }
            for _ in 0..count {
                let slot = take(&mut data, 1)?[0] as i64;
                if slot >= BLOCK || previous.is_some_and(|p| p >= slot) {
                    return Err(corrupt());
                }
                previous = Some(slot);
                let name = take_text(&mut data)?;
                let candidate = if crossing {
                    self.joined.truncate(prefix.len());
                    self.joined.push_str(name);
                    self.joined.as_str()
                } else {
                    name
                };
                if self.required.iter().all(|word| candidate.contains(word))
                    && !hit(number * BLOCK + slot + 1)?
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

// Common words often match hundreds of consecutive files. A range cursor avoids
// doing two independent primary-key lookups for every first-page result.
fn load_hits(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Vec<Hit>> {
    let mut fetch = conn.prepare_cached(
        "SELECT f.id,f.parent,f.name,f.directory FROM files f WHERE f.id BETWEEN ?1 AND ?2 ORDER BY f.id",
    )?;
    let mut lookup = conn.prepare_cached("SELECT path FROM parents WHERE id=?1")?;
    let mut previous = None;
    let mut parent = PathBuf::new();
    let mut hits = Vec::with_capacity(ids.len());
    let mut start = 0;
    while start < ids.len() {
        let mut end = start;
        while end + 1 < ids.len() && ids[end + 1] == ids[end] + 1 {
            end += 1;
        }
        let mut rows = fetch.query([ids[start], ids[end]])?;
        for &id in &ids[start..=end] {
            let row = rows.next()?.ok_or_else(corrupt)?;
            if row.get::<_, i64>(0)? != id {
                return Err(corrupt());
            }
            let key = row.get::<_, i64>(1)?;
            if previous != Some(key) {
                parent = lookup.query_row([key], |r| path(r.get(0)?))?;
                previous = Some(key);
            }
            let name = path(row.get(2)?)?;
            hits.push(Hit::new(parent.join(name), row.get(3)?));
        }
        start = end + 1;
    }
    Ok(hits)
}

// Only a completed search is safe to narrow. Keep block numbers, never native
// paths or a full copy of the per-block Bloom filters. Cap at 2 MiB per reader.
struct Candidates {
    revision: u64,
    words: Vec<String>,
    blocks: Vec<i64>,
}

pub(super) struct Reader {
    db: Db,
    _location: Arc<Location>,
    candidates: Option<Candidates>,
}

impl Reader {
    pub fn open(location: Arc<Location>) -> Result<Self, String> {
        Ok(Self {
            db: Db::open(&location.path, true)?,
            _location: location,
            candidates: None,
        })
    }

    pub fn find(
        &mut self,
        text: &str,
        ticket: u64,
        current: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
        mut emit: impl FnMut(Results),
    ) -> Result<(), String> {
        let start = Instant::now();
        let is_current =
            || current.load(Ordering::Relaxed) == ticket && !stop.load(Ordering::Relaxed);
        if !is_current() {
            return Ok(());
        }
        let normalized = fold(text);
        let mut words: Vec<_> = normalized.split_whitespace().collect();
        words.sort_unstable_by_key(|w| (std::cmp::Reverse(w.len()), *w));
        words.dedup();
        let mut bits: Vec<_> = words
            .iter()
            .flat_map(|w| w.as_bytes().windows(3).flat_map(probes))
            .collect();
        bits.sort_unstable();
        bits.dedup();
        let mut matcher = Matcher {
            words,
            required: Vec::new(),
            joined: String::new(),
        };
        let cache = &mut self.candidates;
        let result = self.db.run(|conn| {
            let cancel = current.clone();
            let stopped = stop.clone();
            conn.progress_handler(
                10_000,
                Some(move || {
                    cancel.load(Ordering::Relaxed) != ticket || stopped.load(Ordering::Relaxed)
                }),
            )?;
            let result = (|| {
                let tx = conn.transaction()?;
                let snapshot =
                    tx.query_row("SELECT revision,count FROM state WHERE id=1", [], |r| {
                        Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)?))
                    })?;
                let mut result = Results {
                    ticket,
                    revision: snapshot.0,
                    ..Results::default()
                };
                if !matcher.words.is_empty() {
                    let narrower = cache.as_ref().filter(|previous| {
                        previous.revision == result.revision
                            && (previous.blocks.len() as i64 * BLOCK * 4 <= snapshot.1
                                || bits.is_empty())
                            && previous
                                .words
                                .iter()
                                .all(|old| matcher.words.iter().any(|word| word.contains(old)))
                    });
                    let mut matched = Vec::new();
                    const MAX_BLOCKS: usize = 262_144;
                    let mut cacheable = true;
                    let mut page = Vec::new();
                    let mut hit = |id: i64| {
                        let number = (id - 1) / BLOCK;
                        if cacheable && matched.last() != Some(&number) {
                            if matched.len() == MAX_BLOCKS {
                                cacheable = false;
                            } else {
                                matched.push(number);
                            }
                        }
                        result.total += 1;
                        if result.total <= LIMIT {
                            page.push(id);
                            if result.total == LIMIT && is_current() {
                                result.hits = load_hits(&tx, &page)?;
                                result.elapsed = start.elapsed();
                                emit(result.clone());
                                return Ok(is_current());
                            }
                        }
                        Ok(true)
                    };
                    let mut read = tx.prepare_cached("SELECT data FROM blocks WHERE id=?1")?;
                    if let Some(previous) = narrower {
                        for &number in &previous.blocks {
                            if !is_current() {
                                return Ok(());
                            }
                            read.query_row([number], |r| {
                                matcher.scan(number, blob(r, 0)?, &mut hit)
                            })?;
                        }
                    } else {
                        let mut scan = tx.prepare_cached(if bits.is_empty() {
                            "SELECT id,data FROM blocks ORDER BY id"
                        } else {
                            "SELECT id,bits FROM filters ORDER BY id"
                        })?;
                        let mut rows = scan.query([])?;
                        while is_current()
                            && let Some(row) = rows.next()?
                        {
                            let number = row.get::<_, i64>(0)?;
                            if !(0..i64::MAX / BLOCK).contains(&number) {
                                return Err(corrupt());
                            }
                            let data = blob(row, 1)?;
                            if bits.is_empty() {
                                matcher.scan(number, data, &mut hit)?;
                            } else if data.len() != FILTER_BYTES {
                                return Err(corrupt());
                            } else if bits.iter().all(|bit| data[bit / 8] & (1 << (bit % 8)) != 0) {
                                read.query_row([number], |r| {
                                    matcher.scan(number, blob(r, 0)?, &mut hit)
                                })?;
                            }
                        }
                    }
                    if is_current() && result.total < LIMIT && !page.is_empty() {
                        result.hits = load_hits(&tx, &page)?;
                    }
                    if is_current() && cacheable {
                        *cache = Some(Candidates {
                            revision: result.revision,
                            words: matcher.words.into_iter().map(str::to_owned).collect(),
                            blocks: matched,
                        });
                    }
                }
                tx.commit()?;
                if is_current() {
                    result.elapsed = start.elapsed();
                    result.complete = true;
                    emit(result);
                }
                Ok(())
            })();
            conn.progress_handler(0, None::<fn() -> bool>)?;
            result
        });
        if is_current() { result } else { Ok(()) }
    }

    #[cfg(test)]
    pub fn paths(&mut self) -> Vec<PathBuf> {
        self.db
            .run(|conn| {
                conn.prepare("SELECT p.path,f.name FROM files f JOIN parents p ON f.parent=p.id ORDER BY p.path,f.name")?
                    .query_map([], |r| join(r.get(0)?,blob(r,1)?))?
                    .collect()
            })
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(reader: &mut Reader, text: &str) -> Results {
        let mut result = None;
        reader
            .find(
                text,
                1,
                Arc::new(AtomicU64::new(1)),
                Arc::new(AtomicBool::new(false)),
                |r| result = Some(r),
            )
            .unwrap();
        let result = result.unwrap();
        assert!(result.complete);
        result
    }

    #[test]
    fn sqlite_exact_queries_native_names_snapshot_and_cancellation() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut writer = Writer::open(None, stop.clone()).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        let mut items: Vec<_> = (0..8000)
            .map(|i| {
                Item::new(
                    PathBuf::from(format!(
                        "C:/项目/Assets/group-{}/配置-file-{i}.meta",
                        i / 100
                    )),
                    false,
                )
            })
            .collect();
        for name in [
            "100%_done[1].txt",
            "a'bc.txt",
            "İSTANBUL.txt",
            "😀emoji.txt",
            "résumé.txt",
        ] {
            items.push(Item::new(PathBuf::from("C:/项目").join(name), false));
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let mut name: Vec<u16> = "C:/项目/native-".encode_utf16().collect();
            name.push(0xd800);
            name.extend(".txt".encode_utf16());
            items.push(Item::new(PathBuf::from(OsString::from_wide(&name)), false));
        }
        writer.insert(items.clone(), generation).unwrap();
        writer.finish(&[], &[]).unwrap();
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        for text in [
            "",
            "  ",
            "配",
            "配置",
            "配置-file",
            ".meta",
            "ASSETS .META",
            "group-79/配置-file-7999",
            "C:\\项目\\Assets",
            "%_",
            "[1]",
            "a'bc",
            "İSTANBUL",
            "😀",
            "résumé",
            "native-",
            "不存在",
            "\" OR *",
        ] {
            let normalized = text.replace('\\', "/").to_lowercase();
            let words: Vec<_> = normalized.split_whitespace().collect();
            let expected: Vec<_> = items
                .iter()
                .filter(|item| {
                    !words.is_empty()
                        && words.iter().all(|word| {
                            item.path
                                .to_string_lossy()
                                .replace('\\', "/")
                                .to_lowercase()
                                .contains(word)
                        })
                })
                .map(|i| i.path.clone())
                .collect();
            let result = query(&mut reader, text);
            assert_eq!(result.total, expected.len(), "{text}");
            assert_eq!(
                result
                    .hits
                    .iter()
                    .map(|h| h.path.clone())
                    .collect::<Vec<_>>(),
                expected.into_iter().take(LIMIT).collect::<Vec<_>>(),
                "{text}"
            );
        }
        // A write between the first page and count must not mix two database revisions.
        let mut stages = Vec::new();
        reader
            .find(".meta", 1, Arc::new(AtomicU64::new(1)), stop.clone(), |r| {
                if !r.complete {
                    writer
                        .insert(vec![Item::new("C:/new.meta".into(), false)], generation)
                        .unwrap();
                }
                stages.push((r.complete, r.total));
            })
            .unwrap();
        assert_eq!(stages, vec![(false, LIMIT), (true, 8000)]);
        assert_eq!(query(&mut reader, ".meta").total, 8001);
        let ticket = Arc::new(AtomicU64::new(1));
        let mut emitted = 0;
        reader
            .find(".meta", 1, ticket.clone(), stop.clone(), |r| {
                assert!(!r.complete);
                emitted += 1;
                ticket.store(2, Ordering::Relaxed);
            })
            .unwrap();
        assert_eq!(emitted, 1);
        reader
            .find("配置", 1, ticket, stop, |_| {
                panic!("stale query published")
            })
            .unwrap();
        assert_eq!(query(&mut reader, "配置").total, 8000);
    }

    #[test]
    fn sqlite_bounded_sweep_dirty_restart_and_version_guard() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("index.sqlite");
        let stop = Arc::new(AtomicBool::new(false));
        let roots = vec![PathBuf::from("C:/root")];
        let mut writer = Writer::open(Some(cache.clone()), stop.clone()).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        writer
            .insert(
                (0..9000)
                    .map(|i| Item::new(PathBuf::from(format!("C:/root/a/{i}.txt")), false))
                    .chain([Item::new("C:/root/ab/keep.txt".into(), false)])
                    .collect(),
                generation,
            )
            .unwrap();
        writer.finish(&roots, &[]).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        writer
            .insert(
                vec![Item::new("C:/root/a/keep.txt".into(), false)],
                generation,
            )
            .unwrap();
        let mut batches = 0;
        writer
            .prune(&["C:/root/a".into()], generation, false, |_| batches += 1)
            .unwrap();
        assert!(batches >= 3);
        assert_eq!(writer.state().unwrap().count, 2);
        let location = writer.location.clone();
        drop(writer); // Interrupted before finish: next start must not trust the journal cursor.
        let mut reopened = Writer::open(Some(cache), stop).unwrap();
        assert!(reopened.state().unwrap().dirty);
        let mut reader = Reader::open(location).unwrap();
        assert_eq!(query(&mut reader, "ab/keep").total, 1);
        assert_eq!(query(&mut reader, "a/keep").total, 1);
        let generation = reopened.begin_scan(true).unwrap();
        reopened.prune(&[], generation, true, |_| {}).unwrap();
        reopened.finish(&roots, &[]).unwrap();
        assert_eq!(query(&mut reader, "keep").total, 0);
        assert!(!reopened.state().unwrap().dirty);
        let foreign = temp.path().join("foreign.sqlite");
        let db = Connection::open(&foreign).unwrap();
        db.execute_batch(
            "CREATE TABLE important(value TEXT); INSERT INTO important VALUES('keep');",
        )
        .unwrap();
        drop(db);
        assert!(Writer::open(Some(foreign.clone()), Arc::new(AtomicBool::new(false))).is_err());
        let db = Connection::open(foreign).unwrap();
        assert_eq!(
            db.query_row("SELECT value FROM important", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "keep"
        );
    }

    #[test]
    fn full_rebuild_keeps_survivors_and_new_rows_across_the_last_bitmap_word() {
        let mut writer = Writer::open(None, Arc::new(AtomicBool::new(false))).unwrap();
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        let entries = |n| {
            (0..n)
                .map(|i| Item::new(format!("C:/bulk/{i}.txt").into(), false))
                .collect::<Vec<_>>()
        };
        let first = writer.begin_scan(true).unwrap();
        writer.insert(entries(130), first).unwrap();
        writer.finish(&[], &[]).unwrap();
        let next = writer.begin_scan(true).unwrap();
        let mut files = entries(210);
        files[64].directory = true;
        files.remove(129);
        files.remove(63);
        files.reverse();
        writer.insert(files, next).unwrap();
        writer.prune(&[], next, true, |_| {}).unwrap();
        assert_eq!(writer.finish(&[], &[]).unwrap().count, 208);
        assert_eq!(query(&mut reader, "/129.txt").total, 0);
        assert_eq!(query(&mut reader, "/63.txt").total, 0);
        assert!(query(&mut reader, "/64.txt").hits[0].directory);
        assert_eq!(query(&mut reader, "/209.txt").total, 1);
    }

    #[test]
    fn sqlite_damaged_block_fails_without_publishing_incomplete_count() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut writer = Writer::open(None, stop.clone()).unwrap();
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        writer
            .insert(
                vec![Item::new("C:/项目/file.txt".into(), false)],
                generation,
            )
            .unwrap();
        writer
            .db
            .run(|conn| conn.execute("UPDATE blocks SET data=x'ffffff7f00'", []))
            .unwrap();
        let error = reader.find("项目", 1, Arc::new(AtomicU64::new(1)), stop, |_| {
            panic!("damaged index returned results")
        });
        assert!(error.is_err());
        assert_eq!(writer.state().unwrap().count, 1);
    }
    #[test]
    fn sqlite_rescan_type_changes_block_holes_and_scoped_removal() {
        let mut writer = Writer::open(None, Arc::new(AtomicBool::new(false))).unwrap();
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        let items: Vec<_> = (0..300)
            .map(|i| Item::new(format!("C:/项目/{i}/配置.meta").into(), false))
            .collect();
        for batch in items.chunks(17) {
            writer.insert(batch.to_vec(), generation).unwrap();
        }
        let revision = writer.finish(&[], &[]).unwrap().revision;
        let generation = writer.begin_scan(false).unwrap();
        let unchanged = writer.insert(items.clone(), generation).unwrap();
        assert_eq!(unchanged.revision, revision);
        assert_eq!(writer.finish(&[], &[]).unwrap().revision, revision);
        let generation = writer.begin_scan(false).unwrap();
        let mut changed = items[129].clone();
        changed.directory = true;
        assert!(
            writer
                .insert(vec![changed.clone()], generation)
                .unwrap()
                .revision
                > revision
        );
        assert!(query(&mut reader, "129/配置").hits[0].directory);
        writer
            .prune(
                &[
                    items[0].path.clone(),
                    "C:/项目/128".into(),
                    "C:/项目/299".into(),
                ],
                generation,
                false,
                |_| {},
            )
            .unwrap();
        writer
            .insert(
                vec![Item::new("C:/项目/添加.txt".into(), false)],
                generation,
            )
            .unwrap();
        let result = query(&mut reader, "项目/ 配置");
        assert_eq!(result.total, 297);
        assert_eq!(result.hits[127].path, changed.path);
        assert_eq!(query(&mut reader, "目/添").total, 1);
        assert_eq!(query(&mut reader, "299/配置").total, 0);
    }

    #[test]
    fn narrowing_never_reuses_deleted_or_incomplete_hits() {
        let stop = Arc::new(AtomicBool::new(false));
        let mut writer = Writer::open(None, stop.clone()).unwrap();
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        let generation = writer.begin_scan(false).unwrap();
        let mut items: Vec<_> = (0..1024)
            .map(|i| Item::new(format!("C:/bulk/{i}.txt").into(), false))
            .collect();
        let removed: Vec<_> = items.iter().map(|i| i.path.clone()).collect();
        items.push(Item::new("C:/bulk/rare-first.bin".into(), false));
        writer.insert(items, generation).unwrap();
        assert_eq!(query(&mut reader, "rare").total, 1);
        assert_eq!(query(&mut reader, "rare-first").total, 1);
        assert_eq!(query(&mut reader, "missing").total, 0);
        let generation = writer.begin_scan(false).unwrap();
        writer
            .insert(
                vec![Item::new("C:/bulk/missing-new.bin".into(), false)],
                generation,
            )
            .unwrap();
        assert_eq!(query(&mut reader, "missing-new").total, 1);
        let ticket = Arc::new(AtomicU64::new(1));
        reader
            .find(".txt", 1, ticket.clone(), stop, |_| {
                ticket.store(2, Ordering::Relaxed)
            })
            .unwrap();
        assert_eq!(query(&mut reader, "1023.txt").total, 1);
        writer.prune(&removed, generation, false, |_| {}).unwrap();
        assert_eq!(query(&mut reader, "1023.txt").total, 0);
        assert_eq!(query(&mut reader, ".bin").total, 2);
        assert_eq!(writer.state().unwrap().count, 2);
    }

    #[test]
    #[ignore = "manual SQLite comparison benchmark"]
    fn sqlite_20000_entries() {
        measure(20_000);
    }

    #[test]
    #[ignore = "manual bounded-memory SQLite benchmark"]
    fn sqlite_million_entries() {
        measure(1_000_000);
    }

    fn measure(count: usize) {
        let stop = Arc::new(AtomicBool::new(false));
        let mut writer = Writer::open(None, stop.clone()).unwrap();
        let scan = |writer: &mut Writer, generation| {
            for batch in 0..count / 4000 {
                writer
                    .insert(
                        (batch * 4000..(batch + 1) * 4000)
                            .map(|i| {
                                Item::new(
                                    PathBuf::from(format!(
                                        "C:/项目/Assets/group-{}/配置-file-{i}.meta",
                                        i / 100
                                    )),
                                    false,
                                )
                            })
                            .collect(),
                        generation,
                    )
                    .unwrap();
            }
        };
        let generation = writer.begin_scan(false).unwrap();
        let started = Instant::now();
        scan(&mut writer, generation);
        let initial = writer.finish(&[], &[]).unwrap();
        println!(
            "{count} SQLite build: {:?}, count={}",
            started.elapsed(),
            initial.count
        );
        assert_eq!(initial.count, count);
        let mut reader = Reader::open(writer.location.clone()).unwrap();
        let last = count - 1;
        for (text, expected) in [
            ("配".to_owned(), count),
            ("配置".to_owned(), count),
            (".meta".to_owned(), count),
            (format!("file-{last}"), 1),
            (format!("group-{}/配置-file-{last}", last / 100), 1),
        ] {
            let mut first = None;
            let mut total = None;
            reader
                .find(&text, 1, Arc::new(AtomicU64::new(1)), stop.clone(), |r| {
                    first.get_or_insert(r.elapsed);
                    if r.complete {
                        total = Some(r);
                    }
                })
                .unwrap();
            let result = total.unwrap();
            println!(
                "{text}: count={}, first={:?}, total={:?}",
                result.total,
                first.unwrap(),
                result.elapsed
            );
            assert_eq!(result.total, expected);
        }
        let started = Instant::now();
        let generation = writer.begin_scan(true).unwrap();
        scan(&mut writer, generation);
        writer.prune(&[], generation, true, |_| {}).unwrap();
        let repeated = writer.finish(&[], &[]).unwrap();
        println!("{count} SQLite rescan: {:?}", started.elapsed());
        assert_eq!(repeated.count, count);
        assert_eq!(repeated.revision, initial.revision);
    }
}
