//! 在用户会话总线上提供 MPRIS。媒体键由桌面环境分发，播放器不抢占键盘。
use std::{collections::HashMap, path::PathBuf};

use tauri::{AppHandle, Manager};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use zbus::{
    connection::Builder,
    fdo,
    object_server::{Interface, SignalEmitter},
    zvariant::{ObjectPath, Value},
};

use super::{existing_cached_cover_path, fnv1a_64, SmtcTrackMeta};
use crate::{
    core::state::{AppSnapshot, AppState, PlayerStatus},
    lyric::parser::{LyricDocument, LyricKind},
    platform::window,
    storage::db::StorageDb,
};

const PATH: &str = "/org/mpris/MediaPlayer2";
const BUS_NAME: &str = "org.mpris.MediaPlayer2.qqmusic_lite";

fn micros(ms: u64) -> i64 {
    ms.saturating_mul(1000).min(i64::MAX as u64) as i64
}

// 本地曲目的 ID 可能含有文件路径。仅向 D-Bus 导出符合对象路径语法的标识。
fn track_path(id: &str) -> ObjectPath<'static> {
    ObjectPath::try_from(format!("{PATH}/track/t{:016x}", fnv1a_64(id.as_bytes())))
        .expect("hexadecimal MPRIS track path")
}

type Metadata = HashMap<&'static str, Value<'static>>;

#[derive(Clone)]
struct Playback {
    status: PlayerStatus,
    volume: f32,
    has_queue: bool,
    track_loaded: bool,
    track: Option<SmtcTrackMeta>,
}

impl Playback {
    fn status_name(&self) -> &'static str {
        match self.status {
            PlayerStatus::Playing => "Playing",
            PlayerStatus::Paused => "Paused",
            PlayerStatus::Stopped => "Stopped",
        }
    }

    fn metadata(&self) -> Metadata {
        let mut data = Metadata::new();
        let Some(t) = &self.track else { return data };
        data.insert("mpris:trackid", track_path(&t.track_id).into());
        data.insert("mpris:length", micros(t.duration_ms).into());
        data.insert("xesam:title", t.title.clone().into());
        data.insert("xesam:artist", vec![t.artist.clone()].into());
        data.insert("xesam:album", t.album.clone().into());
        if let Some(url) = t
            .cover_path
            .as_ref()
            .and_then(|p| reqwest::Url::from_file_path(p).ok())
        {
            data.insert("mpris:artUrl", url.to_string().into());
        }
        data
    }

    fn can_seek(&self) -> bool {
        // 刚启动时队列已有试音曲，但尚未加载。此时调用 seek 会意外开始播放。
        self.track_loaded
            && self.status != PlayerStatus::Stopped
            && self.track.as_ref().is_some_and(|t| t.duration_ms > 0)
    }

    fn changes(&self, old: &Self) -> HashMap<&'static str, Value<'static>> {
        let mut changed = HashMap::new();
        if self.status != old.status {
            changed.insert("PlaybackStatus", self.status_name().into());
        }
        if self.volume != old.volume {
            changed.insert("Volume", f64::from(self.volume).into());
        }
        if self.track != old.track {
            changed.insert("Metadata", self.metadata().into());
        }
        if self.has_queue != old.has_queue {
            for key in ["CanGoNext", "CanGoPrevious", "CanPlay", "CanPause"] {
                changed.insert(key, self.has_queue.into());
            }
        }
        if self.can_seek() != old.can_seek() {
            changed.insert("CanSeek", self.can_seek().into());
        }
        changed
    }
}

#[derive(Clone)]
pub(super) struct MprisHandle {
    playback: watch::Sender<Playback>,
    seek: watch::Sender<u64>,
    lyrics: watch::Sender<()>,
    shutdown: CancellationToken,
}

impl MprisHandle {
    pub(super) fn start(app: AppHandle) -> Self {
        let snapshot = app.state::<AppState>().snapshot();
        let track = snapshot
            .current_index
            .and_then(|i| snapshot.queue.get(i))
            .map(|t| {
                let cover = existing_cached_cover_path(&app.state::<StorageDb>(), t);
                SmtcTrackMeta::new(t, cover)
            });
        let (playback, updates) = watch::channel(Playback {
            status: snapshot.status,
            volume: snapshot.volume,
            has_queue: !snapshot.queue.is_empty(),
            track_loaded: snapshot.track_loaded,
            track,
        });
        let (seek, seeks) = watch::channel(0);
        let (lyrics, lyric_changes) = watch::channel(());
        let shutdown = CancellationToken::new();
        let cancel = shutdown.clone();
        tauri::async_runtime::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => {},
                result = serve(app, updates, seeks, lyric_changes) => {
                    if let Err(err) = result {
                        eprintln!("[mpris] desktop media controls unavailable: {err}");
                    }
                }
            }
        });
        Self {
            playback,
            seek,
            lyrics,
            shutdown,
        }
    }

    pub(super) fn update_track(&self, meta: SmtcTrackMeta) {
        self.playback.send_modify(|s| {
            if s.track.as_ref().map(|t| &t.track_id) != Some(&meta.track_id) {
                s.track_loaded = false;
            }
            s.track = Some(meta);
        });
    }

    pub(super) fn update_cover(&self, track_id: String, path: PathBuf) {
        self.playback.send_if_modified(|s| {
            let Some(t) = s.track.as_mut().filter(|t| t.track_id == track_id) else {
                return false;
            };
            t.cover_path = Some(path);
            true
        });
    }

    pub(super) fn update_playback(&self, snapshot: &AppSnapshot) {
        self.playback.send_modify(|s| {
            s.status = snapshot.status;
            s.volume = snapshot.volume;
            s.has_queue = !snapshot.queue.is_empty();
            s.track_loaded = snapshot.track_loaded;
            if snapshot.current_track_id.is_none() {
                s.track = None;
            } else if let Some(t) = s
                .track
                .as_mut()
                .filter(|t| Some(&t.track_id) == snapshot.current_track_id.as_ref())
            {
                t.duration_ms = snapshot.duration_ms;
            }
        });
    }

    pub(super) fn seeked(&self, position_ms: u64) {
        let _ = self.seek.send(position_ms);
    }

    pub(super) fn lyrics_changed(&self) {
        // 相邻变更可合并。客户端始终读取最新快照，不通过广播传输歌词全文。
        let _ = self.lyrics.send(());
    }

    pub(super) fn shutdown(&self) {
        self.shutdown.cancel();
    }
}

// 不在音频线程上执行 D-Bus I/O。仅发送实际变动的属性，常规播放进度由客户端按需读取。
async fn serve(
    app: AppHandle,
    mut updates: watch::Receiver<Playback>,
    mut seeks: watch::Receiver<u64>,
    mut lyric_changes: watch::Receiver<()>,
) -> zbus::Result<()> {
    let mut previous = updates.borrow_and_update().clone();
    let connection = Builder::session()?
        .serve_at(PATH, Root(app.clone()))?
        .serve_at(PATH, Lyrics(app.clone()))?
        .serve_at(
            PATH,
            Player {
                app,
                playback: updates.clone(),
            },
        )?
        .name(BUS_NAME)?
        .build()
        .await?;
    let emitter = SignalEmitter::new(&connection, PATH)?;
    loop {
        tokio::select! {
            result = updates.changed() => {
                if result.is_err() { return Ok(()) }
                let current = updates.borrow_and_update().clone();
                let changed = current.changes(&previous);
                previous = current;
                if !changed.is_empty() {
                    fdo::Properties::properties_changed(&emitter, Player::name(), changed, Default::default()).await?;
                }
            }
            result = seeks.changed() => {
                if result.is_err() { return Ok(()) }
                let position = *seeks.borrow_and_update();
                Player::seeked(&emitter, micros(position)).await?;
            }
            result = lyric_changes.changed() => {
                if result.is_err() { return Ok(()) }
                if let Err(err) = Lyrics::lyrics_changed(&emitter).await {
                    eprintln!("[mpris] failed to notify lyrics change: {err}");
                }
            }
        }
    }
}

// 歌词沿用解析器的绝对毫秒时间轴。MPRIS Position / Seeked 仍按规范使用微秒。
type TimedWord = (u64, u64, String);
type TimedLine = (u64, u64, String, Vec<TimedWord>);

fn lyric_timeline(
    track: Option<&str>,
    doc: Option<LyricDocument>,
) -> (&'static str, Vec<TimedLine>) {
    let Some(doc) = doc.filter(|d| Some(d.track_id.as_str()) == track) else {
        return ("none", Vec::new());
    };
    let kind = match doc.kind {
        LyricKind::Qrc => "qrc",
        LyricKind::Lrc => "lrc",
        LyricKind::Plain => return ("plain", Vec::new()),
        LyricKind::Instrumental => return ("instrumental", Vec::new()),
    };
    let lines = doc
        .lines
        .into_iter()
        .map(|line| {
            let words = line
                .words
                .into_iter()
                .map(|w| (w.start_ms, w.duration_ms, w.text))
                .collect();
            (line.start_ms, line.duration_ms, line.text, words)
        })
        .collect();
    (kind, lines)
}

struct Lyrics(AppHandle);

#[zbus::interface(name = "com.personal.QQMusicLite.Lyrics1")]
impl Lyrics {
    // 与 MPRIS 共用同一个不含原始本地路径的曲目标识，只提供定时原文。
    #[zbus(out_args("track_id", "kind", "lines"))]
    fn get_current_lyrics(&self) -> (ObjectPath<'static>, &'static str, Vec<TimedLine>) {
        let state = self.0.state::<AppState>();
        let track = state.current_track_id();
        let (kind, lines) = lyric_timeline(track.as_deref(), state.current_lyric());
        let id = track.as_deref().map(track_path).unwrap_or_else(|| {
            ObjectPath::from_static_str("/org/mpris/MediaPlayer2/TrackList/NoTrack")
                .expect("valid MPRIS NoTrack path")
        });
        (id, kind, lines)
    }

    #[zbus(signal)]
    async fn lyrics_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct Root(AppHandle);

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {
        window::spawn_ensure_main_window(self.0.clone());
    }

    fn quit(&self) {
        crate::perform_graceful_shutdown(&self.0);
    }

    #[zbus(property)]
    fn identity(&self) -> &str {
        "QQ音乐 Lite"
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    app: AppHandle,
    playback: watch::Receiver<Playback>,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player", spawn = false)]
impl Player {
    fn play_pause(&self) {
        self.app.state::<AppState>().toggle_play(&self.app);
    }

    fn play(&self) {
        self.app.state::<AppState>().play_if_paused(&self.app);
    }

    fn pause(&self) {
        self.app.state::<AppState>().pause_if_playing(&self.app);
    }

    fn stop(&self) {
        self.app.state::<AppState>().stop_playback(&self.app);
    }

    fn next(&self) {
        self.app.state::<AppState>().next_track(&self.app, false);
    }

    fn previous(&self) {
        self.app.state::<AppState>().prev_track(&self.app);
    }

    fn seek(&self, offset: i64) {
        if !self.can_seek() {
            return;
        }
        let target = self.position().saturating_add(offset).max(0);
        let duration = self
            .playback
            .borrow()
            .track
            .as_ref()
            .map(|t| micros(t.duration_ms))
            .unwrap_or(0);
        if target > duration {
            self.next();
        } else {
            self.app
                .state::<AppState>()
                .seek(target as u64 / 1000, &self.app);
        }
    }

    fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        if !self.can_seek() || position < 0 {
            return;
        }
        let valid = self.playback.borrow().track.as_ref().is_some_and(|t| {
            track_id == track_path(&t.track_id) && position <= micros(t.duration_ms)
        });
        if valid {
            self.app
                .state::<AppState>()
                .seek(position as u64 / 1000, &self.app);
        }
    }

    fn open_uri(&self, _uri: &str) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("OpenUri".into()))
    }

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        self.playback.borrow().status_name()
    }
    #[zbus(property)]
    fn metadata(&self) -> Metadata {
        self.playback.borrow().metadata()
    }
    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        micros(self.app.state::<AppState>().media_position_ms())
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        self.playback.borrow().volume.into()
    }
    #[zbus(property)]
    fn set_volume(&self, value: f64) -> fdo::Result<()> {
        if !value.is_finite() {
            return Err(fdo::Error::InvalidArgs("Volume".into()));
        }
        self.app
            .state::<AppState>()
            .set_volume(value as f32, &self.app);
        Ok(())
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn set_rate(&self, rate: f64) -> fdo::Result<()> {
        match rate {
            1.0 => Ok(()),
            0.0 => {
                self.pause();
                Ok(())
            }
            _ => Err(fdo::Error::NotSupported("Rate".into())),
        }
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.playback.borrow().has_queue
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.playback.borrow().has_queue
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.playback.borrow().has_queue
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.playback.borrow().has_queue
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.playback.borrow().can_seek()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initial_playback() -> Playback {
        Playback {
            status: PlayerStatus::Paused,
            volume: 0.5,
            has_queue: true,
            track_loaded: false,
            track: Some(SmtcTrackMeta {
                track_id: "local:/home/test/曲目 1.mp3".into(),
                title: "曲目 1".into(),
                artist: "歌手".into(),
                album: "专辑".into(),
                duration_ms: 24_000,
                cover_path: Some("/tmp/cover 1.jpg".into()),
            }),
        }
    }

    #[test]
    fn exports_only_timed_original_words_and_rejects_stale_lyrics() {
        use crate::lyric::parser::parse_lyric_document;
        let doc = parse_lyric_document(
            "current",
            None,
            "[1000,900]青い(1000,400)夜(1400,500)",
            Some("[00:01.00]蓝色的夜"),
            Some("[00:01.00]aoi yoru"),
            "test",
        );
        assert_eq!(
            lyric_timeline(Some("next"), Some(doc.clone())),
            ("none", vec![])
        );
        assert_eq!(lyric_timeline(Some("current"), None), ("none", vec![]));
        let (kind, lines) = lyric_timeline(Some("current"), Some(doc));
        assert_eq!(kind, "qrc");
        assert_eq!(
            lines,
            vec![(
                1000,
                900,
                "青い夜".into(),
                vec![(1000, 400, "青い".into()), (1400, 500, "夜".into())]
            )]
        );
    }

    #[test]
    fn exposes_line_timing_without_inventing_word_times() {
        use crate::lyric::parser::parse_lyric_document;
        let timeline = |text| {
            lyric_timeline(
                Some("id"),
                Some(parse_lyric_document("id", None, text, None, None, "test")),
            )
        };
        let (kind, lines) = timeline("[00:01.20]first\n[00:03.50]next");
        assert_eq!(kind, "lrc");
        assert_eq!(lines[0], (1200, 2300, "first".into(), vec![]));
        assert_eq!(timeline("no timestamps"), ("plain", vec![]));
        assert_eq!(timeline("[00:00.00]纯音乐"), ("instrumental", vec![]));
    }

    #[test]
    fn exports_typed_metadata_without_exposing_local_track_paths() {
        let state = initial_playback();
        let metadata = state.metadata();
        let Value::ObjectPath(id) = &metadata["mpris:trackid"] else {
            panic!("expected MPRIS object path")
        };
        assert!(!id.as_str().contains("home"));
        assert_ne!(id, &track_path("different"));
        assert_eq!(metadata["mpris:length"], Value::I64(24_000_000));
        assert_eq!(metadata["xesam:artist"], Value::from(vec!["歌手"]));
        assert_eq!(
            metadata["mpris:artUrl"],
            Value::from("file:///tmp/cover%201.jpg")
        );
        assert_eq!(micros(u64::MAX), i64::MAX);
    }

    #[test]
    fn only_reports_changed_properties_and_clears_stale_metadata() {
        let initial = initial_playback();
        assert!(!initial.can_seek());
        assert!(initial.changes(&initial).is_empty());

        let mut playing = initial.clone();
        playing.status = PlayerStatus::Playing;
        playing.track_loaded = true;
        let changed = playing.changes(&initial);
        assert_eq!(changed.len(), 2);
        assert_eq!(changed["PlaybackStatus"], Value::from("Playing"));
        assert_eq!(changed["CanSeek"], Value::from(true));

        let mut stopped = playing.clone();
        stopped.status = PlayerStatus::Stopped;
        stopped.has_queue = false;
        stopped.track = None;
        let changed = stopped.changes(&playing);
        assert_eq!(changed["Metadata"], Value::from(Metadata::new()));
        for prop in [
            "CanPlay",
            "CanPause",
            "CanGoNext",
            "CanGoPrevious",
            "CanSeek",
        ] {
            assert_eq!(changed[prop], Value::from(false));
        }
        assert!(!changed.contains_key("Position"));
    }
}
