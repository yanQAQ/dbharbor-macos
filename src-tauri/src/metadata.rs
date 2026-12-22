//! 只服务于工作区浏览。实时内省与本机预览分开，后者不能作为执行 SQL 或生成新图的依据。
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{
    drivers::{DbDriver, DbObject},
    er::ErDiagram,
    error::{AppError, ErrorCode},
    vault::ConnectionConfig,
};

const LIVE_FOR: Duration = Duration::from_secs(120);
const PREVIEW_FOR: i64 = 24 * 60 * 60;
const MAX_ENTRY: usize = 2 * 1024 * 1024;
const MAX_TOTAL: i64 = 32 * 1024 * 1024;

struct List {
    revision: u32,
    started: Instant,
    objects: Arc<Vec<DbObject>>,
}

/// 每次建连创建，锁只串行化同一连接上的对象枚举。直接 IPC、写入校验和安全闸门不走这里。
pub struct Catalog {
    target: i64,
    closed: AtomicBool,
    list: tokio::sync::Mutex<Option<List>>,
}

impl Catalog {
    pub fn new(config: &ConnectionConfig) -> Self {
        // 目标、用户、隧道或只读方式变更均不沿用旧预览。文件被替换时也要识别。
        let mut key = DefaultHasher::new();
        serde_json::to_vec(&config.target)
            .unwrap_or_default()
            .hash(&mut key);
        config.read_only.hash(&mut key);
        config.created_at.hash(&mut key);
        #[cfg(any(unix, windows))]
        if let crate::vault::ConnectionTarget::Sqlite { path } = &config.target {
            if let Ok(meta) = fs::metadata(path) {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    (meta.dev(), meta.ino()).hash(&mut key);
                }
                #[cfg(windows)]
                meta.created().ok().hash(&mut key);
            }
        }
        Self {
            target: key.finish() as i64,
            closed: AtomicBool::new(false),
            list: Default::default(),
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub async fn objects(
        &self,
        driver: &dyn DbDriver,
        revision: u32,
    ) -> Result<Arc<Vec<DbObject>>, AppError> {
        let mut slot = self.list.lock().await;
        if let Some(entry) = slot.as_ref() {
            if entry.revision == revision && entry.started.elapsed() < LIVE_FOR {
                return Ok(Arc::clone(&entry.objects));
            }
        }
        let started = Instant::now();
        let objects = Arc::new(driver.list_objects().await?);
        *slot = Some(List {
            revision,
            started,
            objects: Arc::clone(&objects),
        });
        Ok(objects)
    }
}

#[derive(Debug, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum PreviewKind {
    Objects,
    Diagram,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Preview {
    Objects(Vec<DbObject>),
    Diagram(ErDiagram),
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Status,
    Enable,
    Disable,
    Clear,
}

#[derive(Serialize, Debug)]
pub struct Usage {
    pub enabled: bool,
    pub entries: i64,
    pub bytes: i64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn unavailable(_: rusqlite::Error) -> AppError {
    AppError::new(ErrorCode::Io, "无法读写结构缓存，可关闭缓存后重新启用")
}

struct Disk {
    enabled: bool,
    epoch: u64,
}

/// 单独的可丢弃文件。文件存在即表示用户启用过；默认连空文件都不建。
/// 清理与发布共用一把锁，清理前开始的读取即使稍后才返回，也不能写回。
pub struct MetadataStore {
    path: PathBuf,
    disk: Mutex<Disk>,
}

impl MetadataStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            disk: Mutex::new(Disk {
                enabled: path.is_file(),
                epoch: 0,
            }),
            path,
        }
    }

    pub fn ticket(&self) -> Option<u64> {
        let disk = self.disk.lock().ok()?;
        disk.enabled.then_some(disk.epoch)
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        // macOS 的 /var 和 /tmp 本身是符号链接。只解析父目录，缓存文件仍须通过 NOFOLLOW。
        let path = self
            .path
            .parent()
            .and_then(|dir| dir.canonicalize().ok())
            .and_then(|dir| Some(dir.join(self.path.file_name()?)))
            .unwrap_or_else(|| self.path.clone());
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(150))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;")?;
        Ok(db)
    }

    fn prune(db: &Connection) -> rusqlite::Result<()> {
        let time = now();
        db.execute(
            "DELETE FROM previews WHERE saved NOT BETWEEN ?1 AND ?2 OR version != 1",
            params![time - PREVIEW_FOR, time],
        )?;
        Ok(())
    }

    pub fn manage(&self, action: Action) -> Result<Usage, AppError> {
        let mut disk = self
            .disk
            .lock()
            .map_err(|_| AppError::internal("结构缓存不可用"))?;
        let enable = action == Action::Enable || (action == Action::Clear && disk.enabled);
        if action == Action::Disable || action == Action::Clear {
            disk.epoch += 1;
            if disk.enabled {
                match fs::remove_file(&self.path) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
                disk.enabled = false;
            }
        }
        if !disk.enabled && enable {
            if let Some(dir) = self.path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&self.path)?;
            let created = self.open().and_then(|db| {
                db.execute_batch(
                    "PRAGMA auto_vacuum=FULL;
                 CREATE TABLE previews (
                    id TEXT NOT NULL, kind INTEGER NOT NULL, target INTEGER NOT NULL,
                    version INTEGER NOT NULL, saved INTEGER NOT NULL, payload BLOB NOT NULL,
                    PRIMARY KEY (id,kind)
                 );",
                )
            });
            if let Err(error) = created {
                let _ = fs::remove_file(&self.path);
                return Err(unavailable(error));
            }
            disk.enabled = true;
        }
        if !disk.enabled {
            return Ok(Usage {
                enabled: false,
                entries: 0,
                bytes: 0,
            });
        }
        let db = self.open().map_err(unavailable)?;
        Self::prune(&db).map_err(unavailable)?;
        db.query_row(
            "SELECT count(*), coalesce(sum(length(payload)),0) FROM previews",
            [],
            |row| {
                Ok(Usage {
                    enabled: true,
                    entries: row.get(0)?,
                    bytes: row.get(1)?,
                })
            },
        )
        .map_err(unavailable)
    }

    pub fn forget(&self, id: &str) -> Result<(), AppError> {
        let mut disk = self
            .disk
            .lock()
            .map_err(|_| AppError::internal("结构缓存不可用"))?;
        disk.epoch += 1;
        if disk.enabled {
            self.open()
                .and_then(|db| db.execute("DELETE FROM previews WHERE id=?1", [id]))
                .map_err(unavailable)?;
        }
        Ok(())
    }

    pub fn preview(&self, id: &str, catalog: &Catalog, kind: PreviewKind) -> Option<Preview> {
        let disk = self.disk.lock().ok()?;
        if !disk.enabled || catalog.closed.load(Ordering::Acquire) {
            return None;
        }
        let time = now();
        let payload: Vec<u8> = self
            .open()
            .ok()?
            .query_row(
                "SELECT payload FROM previews WHERE id=?1 AND kind=?2 AND target=?3 AND version=1
             AND saved BETWEEN ?4 AND ?5 AND length(payload) <= ?6",
                params![
                    id,
                    kind as u8,
                    catalog.target,
                    time - PREVIEW_FOR,
                    time,
                    MAX_ENTRY as i64
                ],
                |row| row.get(0),
            )
            .optional()
            .ok()??;
        match kind {
            PreviewKind::Objects => serde_json::from_slice(&payload).ok().map(Preview::Objects),
            PreviewKind::Diagram => serde_json::from_slice(&payload).ok().map(Preview::Diagram),
        }
    }

    pub fn save_objects(
        &self,
        ticket: Option<u64>,
        id: &str,
        catalog: &Catalog,
        objects: &[DbObject],
    ) {
        self.save(ticket, id, catalog, PreviewKind::Objects, objects);
    }

    pub fn save_diagram(
        &self,
        ticket: Option<u64>,
        id: &str,
        catalog: &Catalog,
        diagram: &ErDiagram,
    ) {
        if diagram.filter.is_none() {
            self.save(ticket, id, catalog, PreviewKind::Diagram, diagram);
        }
    }

    fn save<T: Serialize + ?Sized>(
        &self,
        ticket: Option<u64>,
        id: &str,
        catalog: &Catalog,
        kind: PreviewKind,
        value: &T,
    ) {
        let Some(epoch) = ticket else { return };
        let Ok(payload) = serde_json::to_vec(value) else {
            return;
        };
        let Ok(disk) = self.disk.lock() else { return };
        if !disk.enabled || disk.epoch != epoch || catalog.closed.load(Ordering::Acquire) {
            return;
        }
        // 预览失败不影响实时读取。
        let _ = self.write(id, catalog.target, kind, &payload);
    }

    fn write(
        &self,
        id: &str,
        target: i64,
        kind: PreviewKind,
        payload: &[u8],
    ) -> rusqlite::Result<()> {
        let mut db = self.open()?;
        let tx = db.transaction()?;
        Self::prune(&tx)?;
        tx.execute(
            "DELETE FROM previews WHERE id=?1 AND (kind=?2 OR target<>?3)",
            params![id, kind as u8, target],
        )?;
        if payload.len() <= MAX_ENTRY {
            tx.execute(
                "INSERT INTO previews VALUES(?1,?2,?3,1,?4,?5)",
                params![id, kind as u8, target, now(), payload],
            )?;
        }
        tx.execute("DELETE FROM previews WHERE rowid IN (
            SELECT rowid FROM (
                SELECT rowid, sum(length(payload)) OVER (ORDER BY saved DESC,rowid DESC) AS total FROM previews
            ) WHERE total > ?1)", [MAX_TOTAL])?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{drivers::ObjectKind, vault::ConnectionTarget};

    fn catalog(path: &str) -> Catalog {
        Catalog::new(&ConnectionConfig {
            id: "a".into(),
            name: "test".into(),
            color: None,
            favorite: false,
            read_only: true,
            created_at: 42,
            target: ConnectionTarget::Sqlite { path: path.into() },
        })
    }

    fn objects() -> Vec<DbObject> {
        vec![DbObject {
            kind: ObjectKind::Table,
            name: "items".into(),
            table: None,
            signature: None,
        }]
    }

    #[test]
    fn previews_are_opt_in_bound_to_the_target_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let store = MetadataStore::new(path.clone());
        let source = catalog("first");
        assert!(!store.manage(Action::Status).unwrap().enabled);
        assert!(!store.manage(Action::Clear).unwrap().enabled);
        store.save_objects(store.ticket(), "a", &source, &objects());
        assert!(!path.exists());

        store.manage(Action::Enable).unwrap();
        store.save_objects(store.ticket(), "a", &source, &objects());
        let store = MetadataStore::new(path.clone());
        assert_eq!(store.manage(Action::Status).unwrap().entries, 1);
        assert!(
            matches!(store.preview("a",&source,PreviewKind::Objects),Some(Preview::Objects(list)) if list == objects())
        );
        assert!(store.preview("b", &source, PreviewKind::Objects).is_none());
        assert!(store
            .preview("a", &catalog("second"), PreviewKind::Objects)
            .is_none());
        store
            .open()
            .unwrap()
            .execute("UPDATE previews SET saved=?1", [now() - PREVIEW_FOR - 1])
            .unwrap();
        assert!(store.preview("a", &source, PreviewKind::Objects).is_none());
        assert_eq!(store.manage(Action::Status).unwrap().entries, 0);
        store.manage(Action::Disable).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn late_results_cannot_recreate_cleared_previews_or_replace_a_new_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetadataStore::new(dir.path().join("cache.db"));
        let source = catalog("first");
        store.manage(Action::Enable).unwrap();
        let ticket = store.ticket();
        store.save_objects(ticket, "b", &source, &objects());
        store.forget("a").unwrap();
        store.save_objects(ticket, "a", &source, &objects());
        assert!(store.preview("a", &source, PreviewKind::Objects).is_none());
        assert!(store.preview("b", &source, PreviewKind::Objects).is_some());
        let ticket = store.ticket();
        assert!(store.manage(Action::Clear).unwrap().enabled);
        store.save_objects(ticket, "a", &source, &objects());
        assert_eq!(store.manage(Action::Status).unwrap().entries, 0);
        source.close();
        store.save_objects(store.ticket(), "a", &source, &objects());
        assert_eq!(store.manage(Action::Status).unwrap().entries, 0);
    }

    #[test]
    fn corrupt_or_oversized_entries_are_misses_and_an_invalid_file_can_be_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.db");
        let store = MetadataStore::new(path.clone());
        let source = catalog("first");
        store.manage(Action::Enable).unwrap();
        store.save_objects(store.ticket(), "a", &source, &objects());
        store
            .open()
            .unwrap()
            .execute("UPDATE previews SET payload=x'11'", [])
            .unwrap();
        assert!(store.preview("a", &source, PreviewKind::Objects).is_none());
        let mut large = objects();
        large[0].name = "t".repeat(MAX_ENTRY);
        store.save_objects(store.ticket(), "a", &source, &large);
        assert_eq!(store.manage(Action::Status).unwrap().entries, 0);
        fs::write(&path, b"not SQLite").unwrap();
        assert!(store.preview("a", &source, PreviewKind::Objects).is_none());
        store.save_objects(store.ticket(), "a", &source, &objects());
        assert!(store.manage(Action::Status).is_err());
        assert!(!store.manage(Action::Disable).unwrap().enabled);
        assert!(!path.exists());
    }
}
