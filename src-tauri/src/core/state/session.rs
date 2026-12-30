//! 同一会话的续期串行执行，网络等待期间允许用户退出或重新扫码。
use super::{current_unix_ms, AppSnapshot, AppState, InnerAppState};
use crate::api::client::{QqMusicClient, QQ_EXPIRED};
use crate::api::credential::{Credential, LoginType, StoredCredentialRecord};
use crate::api::renewal_log::{event, Event};
use crate::storage::db::StorageDb;
use std::time::Duration;
use tauri::AppHandle;

const CHANGED: &str = "登录账号已变更";
const BACKOFF_MS: u64 = 5 * 60 * 1000;

impl InnerAppState {
    pub(super) fn reset_account_library(&mut self) {
        self.online_playlists.clear();
        self.favorites_disstid = None;
        self.favorites_tracks.clear();
        self.liked_song_mids.clear();
        self.playlist_memberships.clear();
        for track in &mut self.queue {
            if track.source_kind == super::TrackSourceKind::Online {
                track.liked = false;
            }
        }
    }

    fn matches_login(&self, expected: &Credential) -> bool {
        self.auth_record
            .as_ref()
            .is_some_and(|r| r.credential.same_session(expected))
    }
}

impl AppState {
    /// 在扫码交接时替换旧会话及其退避时间。旧请求的响应不能再写回新账号。
    pub(crate) fn begin_login(&self, record: &StoredCredentialRecord, db: &StorageDb) {
        let mut state = self.inner.write().expect("AppState lock");
        if state.auth_record.as_ref().is_some_and(|previous| {
            previous.credential.login_type != record.credential.login_type
                || previous.credential.effective_uin_string()
                    != record.credential.effective_uin_string()
        }) {
            state.reset_account_library();
            let _ = db.clear_all_playlist_memberships();
        }
        state.auth_record = Some(record.clone());
        state.auth_notice = None;
        state.auth_validating = false;
        state.refresh_retry_ms = 0;
        state.last_refresh_ms = 0;
        let saved = db.save_credential(record).is_ok();
        if record.credential.login_type == LoginType::Qq {
            event(
                if record.credential.can_refresh() {
                    Event::LoginWithToken
                } else {
                    Event::LoginWithoutToken
                },
                None,
            );
            if !saved {
                event(Event::LoginSaveFailed, None);
            }
        }
    }

    pub(crate) fn finish_profile(
        &self,
        expected: &Credential,
        record: StoredCredentialRecord,
        db: &StorageDb,
        app: &AppHandle,
    ) -> Result<AppSnapshot, String> {
        {
            let mut state = self.inner.write().expect("AppState lock");
            if !state.matches_login(expected) {
                return Err(CHANGED.into());
            }
            if db.save_credential(&record).is_err() && expected.login_type == LoginType::Qq {
                event(Event::LoginSaveFailed, None);
            }
            state.auth_record = Some(record);
            state.auth_validating = false;
            state.auth_notice = None;
        }
        Ok(self.emit_state_changed(app))
    }

    fn finish_renewal(
        &self,
        expected: &Credential,
        result: Result<Credential, String>,
    ) -> Result<Credential, String> {
        let mut state = self.inner.write().expect("AppState lock");
        let qq = expected.login_type == LoginType::Qq;
        if !state.matches_login(expected) || self.is_quitting() {
            if qq {
                event(Event::RefreshDiscarded, None);
            }
            return Err(CHANGED.into());
        }
        let new = match result {
            Ok(new) => new,
            Err(e) => {
                if qq {
                    state.refresh_retry_ms = current_unix_ms() + BACKOFF_MS;
                }
                return Err(e);
            }
        };
        let record = state.auth_record.as_mut().expect("matched login");
        record.credential = new.clone();
        if let Some(db) = self.storage() {
            if db.save_credential(record).is_err() && qq {
                // 服务端可能已轮换令牌，不能回滚到失效的旧值。
                event(Event::RefreshSaveFailed, None);
            }
        }
        state.last_refresh_ms = current_unix_ms();
        state.refresh_retry_ms = 0;
        state.auth_notice = None;
        state.auth_validating = false;
        if qq {
            event(Event::RefreshSucceeded, None);
        }
        Ok(new)
    }

    pub(crate) async fn refresh_credential_serialized(
        &self,
        client: &QqMusicClient,
        force: bool,
        expected: Option<&Credential>,
    ) -> Result<Credential, String> {
        self.renew_with(force, expected, |cred| async move {
            client.refresh_credential(&cred).await
        })
        .await
    }

    async fn renew_with<F, R>(
        &self,
        force: bool,
        expected: Option<&Credential>,
        request: F,
    ) -> Result<Credential, String>
    where
        F: FnOnce(Credential) -> R,
        R: std::future::Future<Output = Result<Credential, String>>,
    {
        let expected = expected.ok_or("当前未登录任何账号")?;
        let _lock = self.refresh_mutex.lock().await;
        let current = {
            let state = self.inner.read().expect("AppState lock");
            let current = &state.auth_record.as_ref().ok_or(CHANGED)?.credential;
            if current.login_type != expected.login_type
                || current.effective_uin_string() != expected.effective_uin_string()
            {
                return Err(CHANGED.into());
            }
            let now = current_unix_ms();
            // 并发收到过期错误时复用第一个请求已经换到的新会话。
            if !current.same_session(expected)
                || ((!force || current.login_type == LoginType::Qq)
                    && now.saturating_sub(state.last_refresh_ms) < 30_000)
                || (!force && !current.is_near_expiry())
            {
                return Ok(current.clone());
            }
            if now < state.refresh_retry_ms {
                return Err("QQ 续期稍后会重试".into());
            }
            if !current.can_refresh() {
                return Err("当前凭证缺少续期令牌，请重新扫码登录".into());
            }
            current.clone()
        };
        if current.login_type == LoginType::Qq {
            event(Event::RefreshStarted, None);
        }
        let result = request(current.clone()).await;
        self.finish_renewal(&current, result)
    }

    /// 只在登录用户接口确认过期后调用，保留缓存和令牌，以便网络恢复后继续尝试。
    pub(crate) fn notify_expired(&self, expected: &Credential, app: &AppHandle) {
        {
            let mut state = self.inner.write().expect("AppState lock");
            if !state.matches_login(expected) || expected.login_type != LoginType::Qq {
                return;
            }
            state.auth_validating = false;
            if state.auth_notice.as_deref() == Some(QQ_EXPIRED) {
                return;
            }
            state.auth_notice = Some(QQ_EXPIRED.to_string());
        }
        event(Event::SessionNeedsLogin, None);
        self.emit_state_changed(app);
        self.emit_toast(app, "warning", QQ_EXPIRED);
    }

    pub(crate) async fn watch_qq_session(&self, app: AppHandle, client: QqMusicClient) {
        event(Event::SchedulerStarted, None);
        loop {
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
            if self.is_quitting() {
                break;
            }
            let Some(cred) = self.current_credential() else {
                continue;
            };
            if cred.login_type != LoginType::Qq {
                continue;
            }
            let needs_login = self
                .inner
                .read()
                .expect("AppState lock")
                .auth_notice
                .is_some();
            if !cred.is_near_expiry() && !needs_login {
                continue;
            }
            if cred.can_refresh()
                && self
                    .refresh_credential_serialized(&client, needs_login, Some(&cred))
                    .await
                    .is_ok()
            {
                self.emit_state_changed(&app);
                continue;
            }
            if !needs_login
                && cred.expires_at <= (current_unix_ms() / 1000) as i64
                && matches!(client.qq_session_valid(&cred).await, Ok(false))
            {
                self.notify_expired(&cred, &app);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::credential::QqTokens;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture() -> (AppState, StorageDb, StoredCredentialRecord) {
        let db = StorageDb::open_in_memory().unwrap();
        let state = AppState::new();
        state.attach_storage(db.clone());
        let record = StoredCredentialRecord {
            credential: Credential {
                login_type: LoginType::Qq,
                musicid: 123,
                str_musicid: "123".into(),
                musickey: "fake".into(),
                refresh_key: String::new(),
                refresh_idx: "1".into(),
                openid: "fake-id".into(),
                unionid: String::new(),
                encrypt_uin: String::new(),
                expires_at: 1,
                qq_tokens: Some(QqTokens {
                    refresh_token: "test-refresh".into(),
                    access_token: "test-access".into(),
                    expired_at: 1,
                }),
            },
            nick: String::new(),
            avatar_url: None,
            avatar_data_url: None,
            vip_level: 0,
            is_green_vip: false,
            vip_label: None,
        };
        state.begin_login(&record, &db);
        (state, db, record)
    }

    #[tokio::test]
    async fn concurrent_refreshes_make_one_call_and_persist_rotated_tokens() {
        let (state, db, record) = fixture();
        let calls = AtomicUsize::new(0);
        let attempt = || {
            state.renew_with(true, Some(&record.credential), |mut cred| async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                cred.musickey = "rotated".into();
                cred.qq_tokens.as_mut().unwrap().refresh_token = "next".into();
                Ok(cred)
            })
        };
        let (a, b) = tokio::join!(attempt(), attempt());
        let saved = db.load_credential().unwrap().unwrap().credential;
        assert!(a.unwrap().same_session(&saved) && b.unwrap().same_session(&saved));
        assert!(saved.musickey == "rotated" && saved.qq_tokens.unwrap().refresh_token == "next");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_renewal_backs_off_without_dropping_login() {
        let (state, db, record) = fixture();
        let current = &record.credential;
        state
            .renew_with(false, Some(current), |_| async { Err("offline".into()) })
            .await
            .unwrap_err();
        let result = state
            .renew_with(true, Some(current), |_| async {
                panic!("unexpected second request")
            })
            .await;
        assert!(result.is_err());
        assert!(state.snapshot().auth.logged_in);
        assert!(db
            .load_credential()
            .unwrap()
            .unwrap()
            .credential
            .same_session(current));
        state.begin_login(&record, &db);
        assert!(state
            .renew_with(true, Some(current), |c| async { Ok(c) })
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn late_refresh_cannot_restore_a_logged_out_or_replaced_session() {
        let (state, db, mut next) = fixture();
        let old = next.credential.clone();
        next.credential.musicid = 456;
        next.credential.str_musicid = "456".into();
        let result = state
            .renew_with(true, Some(&old), |c| async {
                state.begin_login(&next, &db);
                Ok(c)
            })
            .await;
        assert!(result.is_err());
        assert!(db
            .load_credential()
            .unwrap()
            .unwrap()
            .credential
            .same_session(&next.credential));
        assert!(state
            .renew_with(true, Some(&old), |_| async { panic!("wrong account") })
            .await
            .is_err());
        let result = state
            .renew_with(true, Some(&next.credential), |c| async {
                state.inner.write().unwrap().auth_record = None;
                db.clear_credential().unwrap();
                Ok(c)
            })
            .await;
        assert!(result.is_err() && db.load_credential().unwrap().is_none());
    }

    #[test]
    fn confirmed_expiry_hides_profile_and_renewal_restores_it() {
        let (state, _db, record) = fixture();
        state.inner.write().unwrap().auth_notice = Some(QQ_EXPIRED.to_string());
        let auth = state.snapshot().auth;
        assert!(!auth.logged_in && auth.profile.is_none());
        state
            .finish_renewal(&record.credential, Ok(record.credential.clone()))
            .unwrap();
        assert!(state.snapshot().auth.logged_in);
    }
}
