//! QQ 续期日志只接受固定事件和接口状态码。写入失败时不影响登录、续期或播放。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: u64 = 128 * 1024;
const FILE_NAME: &str = "qq-renewal.log";
static LOG: OnceLock<Mutex<PathBuf>> = OnceLock::new();

// 不添加携带数据的变体，避免错误详情、账号或票据被 Debug 输出。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Event {
    LoginWithToken,
    LoginWithoutToken,
    LoginSaveFailed,
    RefreshStarted,
    RefreshSucceeded,
    RefreshRejected,
    RefreshNetworkError,
    RefreshInvalidResponse,
    RefreshValidationFailed,
    RefreshSaveFailed,
    SessionExpired,
    SessionNeedsLogin,
    SessionValid,
    RefreshDiscarded,
    SchedulerStarted,
}

pub(crate) fn init(directory: &Path) {
    if fs::create_dir_all(directory).is_ok() {
        let _ = LOG.set(Mutex::new(directory.join(FILE_NAME)));
    }
}

pub(crate) fn event(name: Event, code: Option<i64>) {
    let Some(path) = LOG.get().and_then(|log| log.lock().ok()) else {
        return;
    };
    let _ = append(&path, name, code);
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true);
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            options.create_new(true);
        }
        Err(e) => return Err(e),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let file = options.mode(0o600).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if meta.mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

fn append(path: &Path, name: Event, code: Option<i64>) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let line = match code {
        Some(code @ -999_999..=999_999) => format!("{now} {name:?} code={code}\n"),
        _ => format!("{now} {name:?}\n"),
    };

    let mut file = open_private(path)?;
    if file.metadata()?.len() + line.len() as u64 > LIMIT {
        drop(file);
        let previous = path.with_extension("log.1");
        if let Err(e) = fs::rename(&previous, path.with_extension("log.2")) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e);
            }
        }
        fs::rename(path, previous)?;
        file = open_private(path)?;
    }
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempLog(PathBuf);

    impl TempLog {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("qq-renewal-{}-{stamp}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            Self(dir.join(FILE_NAME))
        }
    }

    impl Drop for TempLog {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    #[test]
    fn records_only_timestamp_event_and_bounded_status() {
        let log = TempLog::new();
        append(&log.0, Event::RefreshRejected, Some(104401)).unwrap();
        append(&log.0, Event::RefreshStarted, Some(i64::MIN)).unwrap();
        let content = fs::read_to_string(&log.0).unwrap();
        let events: Vec<_> = content
            .lines()
            .map(|line| {
                let (timestamp, event) = line.split_once(' ').unwrap();
                assert!(timestamp.parse::<u64>().is_ok());
                event
            })
            .collect();
        assert_eq!(events, ["RefreshRejected code=104401", "RefreshStarted"]);
    }

    #[test]
    fn rotates_before_overflow_and_keeps_two_backups() {
        let log = TempLog::new();
        for i in 1..=4 {
            if i > 1 {
                open_private(&log.0).unwrap().set_len(LIMIT - 1).unwrap();
            }
            append(&log.0, Event::RefreshRejected, Some(i)).unwrap();
        }
        let dir = log.0.parent().unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
        for (suffix, code) in [("log", 4), ("log.1", 3), ("log.2", 2)] {
            let path = log.0.with_extension(suffix);
            let content = fs::read_to_string(&path).unwrap();
            assert!(content.len() as u64 <= LIMIT);
            assert!(content.contains(&format!("code={code}\n")));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_and_hard_links() {
        let log = TempLog::new();
        let target = log.0.with_extension("other");
        fs::write(&target, "unchanged").unwrap();
        std::os::unix::fs::symlink(&target, &log.0).unwrap();
        assert!(append(&log.0, Event::RefreshStarted, None).is_err());
        fs::remove_file(&log.0).unwrap();
        fs::hard_link(&target, &log.0).unwrap();
        assert!(append(&log.0, Event::RefreshStarted, None).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "unchanged");
    }
}
