//! SQLite 数据库连接与本地缓存/下载目录管理。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tauri::{AppHandle, Manager};

use crate::storage::migrations::run_migrations;

const DB_NAME: &str = "qqmusic-lite.db";

/// Linux 下仅收紧应用自己的目录和 SQLite 文件。打开 SQLite 之前处理旧文件，
/// 新库以 0600 创建，SQLite 新建的 WAL 和 SHM 会继承主库权限。
#[cfg(target_os = "linux")]
fn prepare_private_database(data_dir: &Path, app_id: &str) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    fn restrict(path: &Path, directory: bool) -> std::io::Result<()> {
        let before = fs::symlink_metadata(path)?;
        if (directory && !before.is_dir()) || (!directory && !before.is_file()) {
            return Err(Error::other("数据库路径包含符号链接或非预期文件"));
        }
        // 通过已校验的描述符修改权限，不跟随被替换的路径或修改其他硬链接。
        let file = fs::File::open(path)?;
        let metadata = file.metadata()?;
        if (before.dev(), before.ino()) != (metadata.dev(), metadata.ino())
            || (!directory && metadata.nlink() != 1)
        {
            return Err(Error::other("数据库路径已变化或具有多个硬链接"));
        }
        let mode = metadata.mode() & if directory { 0o700 } else { 0o600 };
        if metadata.mode() & 0o7777 != mode {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    if data_dir.file_name() != Some(std::ffi::OsStr::new(app_id)) {
        return Err(Error::other("应用数据目录与应用标识不匹配"));
    }
    restrict(data_dir, true)?;
    for suffix in ["", "-wal", "-shm"] {
        let path = data_dir.join(format!("{DB_NAME}{suffix}"));
        match restrict(&path, false) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if suffix.is_empty() {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(path)?;
                }
            }
            result => result?,
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct StorageDb {
    conn: Arc<Mutex<Connection>>,
    audio_cache_dir: PathBuf,
    covers_cache_dir: PathBuf,
    downloads_dir: PathBuf,
}

impl StorageDb {
    /// 在 Tauri 标准应用数据目录初始化 SQLite，并创建音频/封面缓存及本地下载目录
    pub fn open_for_app(app: &AppHandle) -> Result<Self, String> {
        let data_dir = app
            .path()
            .app_data_dir()
            .map_err(|e| format!("获取应用数据目录失败: {e}"))?;
        let cache_dir = app
            .path()
            .app_cache_dir()
            .map_err(|e| format!("获取应用缓存目录失败: {e}"))?;

        fs::create_dir_all(&data_dir)
            .map_err(|e| format!("创建应用数据目录失败: {e}"))?;
        #[cfg(target_os = "linux")]
        prepare_private_database(&data_dir, &app.config().identifier)
            .map_err(|e| format!("设置数据库私有权限失败: {e}"))?;

        let audio_cache_dir = cache_dir.join("audio");
        let covers_cache_dir = cache_dir.join("covers");
        let downloads_dir = data_dir.join("downloads");
        fs::create_dir_all(&audio_cache_dir)
            .map_err(|e| format!("创建音频缓存目录失败: {e}"))?;
        fs::create_dir_all(&covers_cache_dir)
            .map_err(|e| format!("创建封面缓存目录失败: {e}"))?;
        fs::create_dir_all(&downloads_dir)
            .map_err(|e| format!("创建本地下载目录失败: {e}"))?;

        let db_path = data_dir.join(DB_NAME);
        Self::open_at_path(&db_path, audio_cache_dir, covers_cache_dir, downloads_dir)
    }

    pub fn open_at_path(
        db_path: &Path,
        audio_cache_dir: PathBuf,
        covers_cache_dir: PathBuf,
        downloads_dir: PathBuf,
    ) -> Result<Self, String> {
        let conn = Connection::open(db_path)
            .map_err(|e| format!("打开 SQLite 数据库 {} 失败: {e}", db_path.display()))?;
        run_migrations(&conn)?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            audio_cache_dir,
            covers_cache_dir,
            downloads_dir,
        })
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("创建内存 SQLite 数据库失败: {e}"))?;
        run_migrations(&conn)?;
        let temp = std::env::temp_dir().join("qqmusic-lite-test");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            audio_cache_dir: temp.join("audio"),
            covers_cache_dir: temp.join("covers"),
            downloads_dir: temp.join("downloads"),
        })
    }

    pub fn with_conn<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce(&Connection) -> Result<T, rusqlite::Error>,
    {
        let guard = self
            .conn
            .lock()
            .map_err(|_| "SQLite 连接锁异常".to_string())?;
        f(&guard).map_err(|e| format!("SQLite 查询/写入失败: {e}"))
    }

    pub fn audio_cache_dir(&self) -> &Path {
        &self.audio_cache_dir
    }

    pub fn covers_cache_dir(&self) -> &Path {
        &self.covers_cache_dir
    }

    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }

    /// 优雅退出前强制执行 SQLite WAL 截断刷盘，防止意外残留 `-wal` / `-shm`
    pub fn checkpoint_wal(&self) {
        if let Err(err) = self.with_conn(|conn| conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")) {
            eprintln!("[storage] wal_checkpoint failed on shutdown: {err}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn sqlite_permissions_cover_new_and_existing_files_only() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("test.app");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let parent_mode = mode(&root);
        prepare_private_database(&dir, "test.app").unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&root), parent_mode);
        {
            let conn = Connection::open(dir.join(DB_NAME)).unwrap();
            run_migrations(&conn).unwrap();
            for suffix in ["", "-wal", "-shm"] {
                assert_eq!(mode(&dir.join(format!("{DB_NAME}{suffix}"))), 0o600);
            }
        }
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.join(format!("{DB_NAME}{suffix}"));
            fs::write(&path, b"test").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        prepare_private_database(&dir, "test.app").unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.join(format!("{DB_NAME}{suffix}"));
            assert_eq!(mode(&path), 0o600);
            assert_eq!(fs::read(&path).unwrap(), b"test");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_links_and_unrelated_paths_without_changing_their_targets() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("test.app");
        let other = root.join("other");
        fs::create_dir_all(&other).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&other, &dir).unwrap();
        assert!(prepare_private_database(&dir, "test.app").is_err());
        assert!(prepare_private_database(&other, "test.app").is_err());
        assert_eq!(mode(&other), 0o755);
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        let target = other.join("target");
        let db = dir.join(DB_NAME);
        fs::write(&target, b"original").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&target, &db).unwrap();
        assert!(prepare_private_database(&dir, "test.app").is_err());
        fs::remove_file(&db).unwrap();
        fs::hard_link(&target, &db).unwrap();
        assert!(prepare_private_database(&dir, "test.app").is_err());
        assert_eq!(mode(&target), 0o644);
        fs::remove_dir_all(root).unwrap();
    }
}
