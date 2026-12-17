//! 仅持久化当前播放队列和断点。启动时不打开音频源，也不恢复“正在播放”状态。
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use super::{
    ActiveRadioSession, AppState, InnerAppState, PlayMode, PlayerStatus, StorageDb,
    TrackSourceKind, TrackSummary,
};
use crate::lyric::palette::CoverPalette;
use serde::{Deserialize, Serialize};

const QUEUE_KEY: &str = "playback_queue_v1";
const CURSOR_KEY: &str = "playback_cursor_v1";

#[derive(Serialize, Deserialize)]
struct SavedQueue {
    tracks: Vec<TrackSummary>,
    active_radio: Option<ActiveRadioSession>,
    #[serde(default)]
    shuffle_order: Vec<usize>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
    index: Option<usize>,
    track_id: Option<String>,
    position_ms: u64,
    #[serde(default)]
    shuffle_pos: usize,
}

#[derive(Default)]
pub(super) struct Checkpoint {
    queue_hash: Option<u64>,
    cursor: Option<Cursor>,
    status: Option<PlayerStatus>,
    seq: u64,
}

impl InnerAppState {
    // 只在进程内比较曲序和音源，调音量、更新歌词或保存进度时无需重写整个歌单。
    fn queue_hash(&self) -> u64 {
        let mut hash = DefaultHasher::new();
        for track in &self.queue {
            track.id.hash(&mut hash);
            track.file_path.hash(&mut hash);
            track.song_mid.hash(&mut hash);
            std::mem::discriminant(&track.source_kind).hash(&mut hash);
            track.duration_ms.hash(&mut hash);
            track.chorus_start_ms.hash(&mut hash);
            track.volume_gain.map(f32::to_bits).hash(&mut hash);
            track.volume_peak.map(f32::to_bits).hash(&mut hash);
        }
        self.shuffle.order.hash(&mut hash);
        if let Some(radio) = &self.active_radio {
            radio.radio_id.hash(&mut hash);
            radio.radio_name.hash(&mut hash);
        }
        hash.finish()
    }

    fn saved_queue(&self) -> SavedQueue {
        let tracks = self
            .queue
            .iter()
            .map(|t| {
                let mut saved = t.clone();
                // 本地封面由曲库提供，避免将大段 base64 重复写入播放队列。
                saved.cover_data_url = None;
                saved
            })
            .collect();
        SavedQueue {
            tracks,
            active_radio: self.active_radio.clone(),
            shuffle_order: self.shuffle.order.clone(),
        }
    }

    pub(super) fn restore_playback(&mut self, db: &StorageDb) -> Result<(), String> {
        let Some(json) = db.get_setting(QUEUE_KEY)? else {
            return Ok(());
        };
        let saved: SavedQueue = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        let cursor = db
            .get_setting(CURSOR_KEY)?
            .and_then(|s| serde_json::from_str::<Cursor>(&s).ok());

        // 用原索引区分同一首歌在队列中出现多次的情况。删除失效文件后再映射到新索引。
        let index = cursor.as_ref().and_then(|c| {
            let id = c.track_id.as_ref()?;
            c.index
                .filter(|&i| saved.tracks.get(i).is_some_and(|t| &t.id == id))
                .or_else(|| saved.tracks.iter().position(|t| &t.id == id))
        });
        let local_by_path: std::collections::HashMap<_, _> = self
            .local_tracks
            .iter()
            .filter_map(|t| Some((t.file_path.as_deref()?, t)))
            .collect();
        let original_len = saved.tracks.len();
        let mut queue = Vec::with_capacity(original_len);
        let mut current = None;
        let mut position = 0;
        for (old_index, mut track) in saved.tracks.into_iter().enumerate() {
            if track.source_kind == TrackSourceKind::Local {
                let Some(path) = track.file_path.as_deref() else {
                    continue;
                };
                if let Some(local) = local_by_path.get(path) {
                    track.cover_data_url = local.cover_data_url.clone();
                    track.liked = local.liked;
                } else if !Path::new(path).is_file() {
                    // 下载或缓存的歌曲可能未加入本地曲库。
                    continue;
                }
            }
            if current.is_none() && old_index >= index.unwrap_or(0) {
                current = Some(queue.len());
                if Some(old_index) == index {
                    position = cursor.as_ref().map_or(0, |c| c.position_ms);
                    if track.duration_ms > 0 {
                        position = position.min(track.duration_ms);
                    }
                }
            }
            queue.push(track);
        }

        // 当前文件已删除时选下一首，若已到队尾则选最后一首，均从零开始。
        self.current_index = current.or_else(|| queue.len().checked_sub(1));
        self.queue = queue;
        self.active_radio = saved.active_radio;
        // 洗牌表用原队列索引记录历史；缺失文件会改变索引，届时由初始化流程重新洗牌。
        if self.play_mode == PlayMode::Shuffle
            && self.active_radio.is_none()
            && self.queue.len() == original_len
        {
            self.shuffle.order = saved.shuffle_order;
            self.shuffle.pos = cursor.as_ref().map_or(0, |c| c.shuffle_pos);
        }
        self.position_ms = position;
        self.status = PlayerStatus::Paused;
        self.loaded_track_id = None;
        if let Some(t) = self.current_track() {
            self.cover_palette =
                CoverPalette::from_fallback_accents(&t.cover_accent, &t.cover_accent_secondary);
        }
        Ok(())
    }
}

impl AppState {
    // 同步退出、用户操作和后台定时写入，杜绝旧快照晚到覆盖新位置。
    pub(crate) fn checkpoint_playback(&self, force_position: bool) {
        let Some(db) = self.storage() else { return };
        let mut saved = self
            .playback_checkpoint
            .lock()
            .expect("playback checkpoint poisoned");
        let engine = self.engine();
        let state = self.inner.read().expect("AppState RwLock poisoned");
        let queue_hash = state.queue_hash();
        let queue_changed = saved.queue_hash != Some(queue_hash);
        let (live, seq) = state.live_position(engine.as_ref());
        let cursor = Cursor {
            index: state.current_index,
            track_id: state.current_track().map(|t| t.id.clone()),
            position_ms: live.unwrap_or(state.position_ms),
            shuffle_pos: state.shuffle.pos,
        };
        let status = state.status;
        if !queue_changed && saved.status == Some(status) && saved.seq == seq {
            if saved.cursor.as_ref() == Some(&cursor) {
                return;
            }
            if !force_position
                && live.is_some()
                && status == PlayerStatus::Playing
                && saved
                    .cursor
                    .as_ref()
                    .is_some_and(|c| c.index == cursor.index)
            {
                return;
            }
        }
        let queue = queue_changed.then(|| state.saved_queue());
        drop(state);

        let write = || -> Result<(), String> {
            let position = serde_json::to_string(&cursor).map_err(|e| e.to_string())?;
            if let Some(queue) = queue {
                let tracks = serde_json::to_string(&queue).map_err(|e| e.to_string())?;
                db.set_settings(&[(QUEUE_KEY, &tracks), (CURSOR_KEY, &position)])
            } else {
                db.set_setting(CURSOR_KEY, &position)
            }
        };
        match write() {
            Ok(()) => {
                *saved = Checkpoint {
                    queue_hash: Some(queue_hash),
                    cursor: Some(cursor),
                    status: Some(status),
                    seq,
                }
            }
            Err(err) => eprintln!("[playback] cannot save playback session: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{builtin_test_tone_track, BUILTIN_TEST_TRACK_ID};
    use super::*;

    fn online(id: &str) -> TrackSummary {
        TrackSummary {
            id: id.into(),
            source_kind: TrackSourceKind::Online,
            song_mid: Some(id.into()),
            ..builtin_test_tone_track()
        }
    }

    fn start(db: &StorageDb) -> AppState {
        let app = AppState::new();
        app.attach_storage(db.clone());
        app.hydrate_from_storage(Default::default(), vec![], None);
        app
    }

    #[test]
    fn quitting_while_playing_restores_exact_queue_entry_paused_without_decoder() {
        let db = StorageDb::open_in_memory().unwrap();
        let app = start(&db);
        {
            let mut state = app.inner.write().unwrap();
            state.queue = vec![online("a"), online("b"), online("a")];
            state.active_radio = Some(ActiveRadioSession {
                radio_id: 17,
                radio_name: "radio".into(),
            });
            state.current_index = Some(2);
            state.loaded_track_id = Some("a".into());
            state.status = PlayerStatus::Playing;
            state.position_ms = 12_345;
        }
        app.mark_quitting();

        let restored = start(&db);
        let snap = restored.snapshot();
        assert_eq!(
            snap.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "a"]
        );
        assert_eq!(snap.current_index, Some(2));
        assert_eq!(snap.current_track_id.as_deref(), Some("a"));
        assert_eq!(snap.active_radio.unwrap().radio_id, 17);
        assert_eq!(snap.status, PlayerStatus::Paused);
        assert!(restored.inner.read().unwrap().loaded_track_id.is_none());
        restored.sync_live_position(0);
        restored.mark_quitting();
        assert_eq!(start(&db).snapshot().position_ms, 12_345);
    }

    #[test]
    fn reordering_and_progress_updates_persist_without_rewriting_queue_on_ticks() {
        let db = StorageDb::open_in_memory().unwrap();
        let app = start(&db);
        app.inner.write().unwrap().queue = vec![online("a"), online("b")];
        app.checkpoint_playback(false);
        app.inner.write().unwrap().queue.swap(0, 1);
        app.checkpoint_playback(false);
        db.with_conn(|c| {
            c.execute_batch(&format!(
                "CREATE TRIGGER reject_queue BEFORE INSERT ON app_settings
             WHEN NEW.key = '{QUEUE_KEY}' BEGIN SELECT RAISE(ABORT, 'unexpected rewrite'); END;"
            ))
        })
        .unwrap();
        app.inner.write().unwrap().position_ms = 4567;
        app.checkpoint_playback(true);
        let restored = start(&db).snapshot();
        assert_eq!(restored.current_track_id.as_deref(), Some("b"));
        assert_eq!(restored.position_ms, 4567);
    }

    #[test]
    fn missing_files_remap_current_index_and_never_transfer_progress_to_another_song() {
        let db = StorageDb::open_in_memory().unwrap();
        let app = start(&db);
        let missing = TrackSummary {
            id: "missing".into(),
            source_kind: TrackSourceKind::Local,
            file_path: Some(String::new()),
            ..builtin_test_tone_track()
        };
        app.inner.write().unwrap().queue = vec![
            missing.clone(),
            online("a"),
            missing.clone(),
            online("b"),
            missing,
        ];
        for (index, expected_id, expected_index, expected_ms) in
            [(1, "a", 0, 3500), (2, "b", 1, 0), (4, "b", 1, 0)]
        {
            {
                let mut state = app.inner.write().unwrap();
                state.current_index = Some(index);
                state.position_ms = 3500;
            }
            app.checkpoint_playback(true);
            let snap = start(&db).snapshot();
            assert_eq!(snap.queue.len(), 2);
            assert_eq!(snap.current_track_id.as_deref(), Some(expected_id));
            assert_eq!(snap.current_index, Some(expected_index));
            assert_eq!(snap.position_ms, expected_ms);
        }
    }

    #[test]
    fn invalid_or_out_of_range_data_falls_back_safely() {
        let db = StorageDb::open_in_memory().unwrap();
        db.set_setting(QUEUE_KEY, "broken").unwrap();
        let app = start(&db);
        assert_eq!(
            app.current_track_id().as_deref(),
            Some(BUILTIN_TEST_TRACK_ID)
        );
        {
            let mut state = app.inner.write().unwrap();
            state.queue = vec![online("a")];
            state.position_ms = u64::MAX;
        }
        app.mark_quitting();
        assert_eq!(start(&db).snapshot().position_ms, 24_000);
        db.set_setting(CURSOR_KEY, "broken").unwrap();
        let snap = start(&db).snapshot();
        assert_eq!(snap.current_track_id.as_deref(), Some("a"));
        assert_eq!(snap.position_ms, 0);
        assert_eq!(snap.status, PlayerStatus::Paused);
    }

    #[test]
    fn local_cover_comes_from_library_not_queue_storage() {
        let db = StorageDb::open_in_memory().unwrap();
        let app = start(&db);
        let track = TrackSummary {
            id: "local".into(),
            source_kind: TrackSourceKind::Local,
            file_path: Some("song.flac".into()),
            cover_data_url: Some("embedded-cover".into()),
            ..builtin_test_tone_track()
        };
        app.inner.write().unwrap().queue = vec![track.clone()];
        app.mark_quitting();
        assert!(!db
            .get_setting(QUEUE_KEY)
            .unwrap()
            .unwrap()
            .contains("embedded-cover"));
        let restored = AppState::new();
        restored.attach_storage(db);
        restored.hydrate_from_storage(Default::default(), vec![track], None);
        assert_eq!(
            restored.snapshot().queue[0].cover_data_url.as_deref(),
            Some("embedded-cover")
        );
    }

    #[test]
    fn restored_shuffle_keeps_back_and_forward_history() {
        let db = StorageDb::open_in_memory().unwrap();
        db.save_play_mode(PlayMode::Shuffle).unwrap();
        let app = start(&db);
        {
            let mut state = app.inner.write().unwrap();
            state.queue = vec![online("a"), online("b"), online("c")];
            state.play_mode = PlayMode::Shuffle;
            state.current_index = Some(0);
            state.shuffle.order = vec![2, 0, 1];
            state.shuffle.pos = 1;
        }
        app.mark_quitting();
        let restored = AppState::new();
        restored.attach_storage(db.clone());
        restored.hydrate_from_storage(db.load_preferences().unwrap(), vec![], None);
        let mut state = restored.inner.write().unwrap();
        assert_eq!(state.status, PlayerStatus::Paused);
        assert_eq!(state.current_index, Some(0));
        assert_eq!(state.prev_shuffle_index(0), Some(2));
        assert_eq!(state.next_shuffle_index(2), Some(0));
        assert_eq!(state.next_shuffle_index(0), Some(1));
    }

    #[test]
    fn old_checkpoint_without_shuffle_metadata_is_anchored_on_restored_track() {
        let db = StorageDb::open_in_memory().unwrap();
        db.save_play_mode(PlayMode::Shuffle).unwrap();
        db.set_setting(
            QUEUE_KEY,
            &serde_json::json!({
                "tracks": [online("a"), online("b")], "active_radio": null
            })
            .to_string(),
        )
        .unwrap();
        db.set_setting(
            CURSOR_KEY,
            r#"{"index":1,"track_id":"b","position_ms":1350}"#,
        )
        .unwrap();
        let restored = AppState::new();
        restored.attach_storage(db.clone());
        restored.hydrate_from_storage(db.load_preferences().unwrap(), vec![], None);
        let state = restored.inner.read().unwrap();
        assert_eq!(state.current_index, Some(1));
        assert_eq!(state.position_ms, 1350);
        assert_eq!(state.shuffle.order, [1, 0]);
    }
}
