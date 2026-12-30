use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn success(data: Value) -> Value {
    json!({"code": 0, "req": {"code": 0, "data": data}})
}

// 手机 QQ 换票可返回空 refresh_key，互联令牌与 musickey 的有效期不同。
fn qq_login() -> Credential {
    let body = success(json!({
        "musicid": 123456, "loginType": 2, "openid": "mock-openid",
        "musickey": "mock-music", "refresh_key": "",
        "access_token": "mock-access", "refresh_token": "mock-refresh",
        "expired_at": "1900000000", "musickeyCreateTime": now(), "keyExpiresIn": 3600
    }));
    parse_login_credential_response(&body, LoginType::Qq, None).unwrap()
}

#[test]
fn qq_refresh_uses_both_connect_tokens_and_numeric_musicid_even_with_empty_refresh_key() {
    let old = qq_login();
    assert!(old.can_refresh());
    assert!(old.is_near_expiry());
    assert_eq!(
        refresh_params(&old).unwrap(),
        json!({
            "openid": "mock-openid", "musicid": 123456, "musickey": "mock-music",
            "access_token": "mock-access", "refresh_token": "mock-refresh",
            "expired_in": 1900000000, "refresh_key": "", "loginMode": 2
        })
    );
}

#[test]
fn legacy_or_partial_credentials_never_substitute_the_music_key_for_a_token() {
    for missing in [
        "legacy", "access", "refresh", "openid", "musicid", "musickey",
    ] {
        let mut old = qq_login();
        match missing {
            "legacy" => old.qq_tokens = None,
            "access" => old.qq_tokens.as_mut().unwrap().access_token.clear(),
            "refresh" => old.qq_tokens.as_mut().unwrap().refresh_token = " ".into(),
            "openid" => old.openid.clear(),
            "musicid" => {
                old.musicid = 0;
                old.str_musicid.clear();
            }
            "musickey" => old.musickey.clear(),
            _ => unreachable!(),
        }
        assert!(!old.can_refresh(), "{missing}");
        assert!(refresh_params(&old).is_err(), "{missing}");
    }
}

#[test]
fn music_deadline_uses_seconds_or_milliseconds_and_ignores_connect_expiry() {
    let now = 1_800_000_000_i64;
    for created in [json!(now - 300), json!(((now - 300) * 1000).to_string())] {
        let data = json!({
            "musickeyCreateTime": created, "keyExpiresIn": "7200",
            "expired_in": 900, "expired_at": now + 600000, "needRefreshKeyIn": 20
        });
        assert_eq!(key_deadline(&data, now), now - 300 + 7200);
    }
    let data = json!({"musickeyCreateTime": now + 10000, "keyExpiresIn": 0, "expired_in": 900});
    assert_eq!(key_deadline(&data, now), now + 900);
    let data = json!({"keyExpiresIn": i64::MAX, "expired_at": now + 500, "expired_in": -1});
    assert_eq!(key_deadline(&data, now), now + 3 * 86400);
}

#[test]
fn refresh_rotates_each_token_independently_and_keeps_omitted_fields() {
    let old = qq_login();
    let response = json!({"code":0, "req_0":{"code":0, "data":{
        "str_musicid":"123456", "musicKey":"music-v2", "accessToken":"access-v2",
        "expiredAt": 1950000000
    }}});
    let next = parse_refreshed(&response, &old).unwrap();
    let tokens = next.qq_tokens.as_ref().unwrap();
    assert_eq!(tokens.access_token, "access-v2");
    assert_eq!(tokens.refresh_token, "mock-refresh");
    assert_eq!(tokens.expired_at, 1950000000);
    assert_eq!(next.musickey, "music-v2");
    assert_eq!(next.openid, old.openid);
    assert!(!old.same_session(&next));

    let response = success(json!({"musickey":"music-v3", "refreshToken":"refresh-v3"}));
    let latest = parse_refreshed(&response, &next).unwrap();
    let tokens = latest.qq_tokens.as_ref().unwrap();
    assert_eq!(tokens.access_token, "access-v2");
    assert_eq!(tokens.refresh_token, "refresh-v3");
    assert_eq!(tokens.expired_at, 1950000000);
}

#[test]
fn failed_empty_or_expired_replies_do_not_extend_the_old_session() {
    let old = qq_login();
    for body in [
        json!({}),
        json!({"code": 1000, "req": {"code": 0, "data": {"musickey": "other"}}}),
        json!({"code": 0, "req": {"code": 1000, "data": {"musickey": "other"}}}),
        json!({"code": 0, "req": {"code": 0}}),
        success(json!({})),
        success(json!({"refresh_token": "rotated-only"})),
        success(json!({"musickey": " "})),
        success(
            json!({"musickey": "other", "musickeyCreateTime": now() - 7200, "keyExpiresIn": 60}),
        ),
    ] {
        assert!(parse_refreshed(&body, &old).is_err());
    }
}

#[test]
fn refresh_rejects_account_and_channel_mismatches() {
    let old = qq_login();
    for (field, value) in [
        ("musicid", json!(999999)),
        ("str_musicid", json!("999999")),
        ("uin", json!("999999")),
        ("openid", json!("other-openid")),
        ("loginType", json!(1)),
    ] {
        let mut data = json!({"musicid":123456, "str_musicid":"123456", "musickey":"music-v2"});
        data[field] = value;
        assert!(parse_refreshed(&success(data), &old).is_err(), "{field}");
    }
}

#[test]
fn repeated_key_requires_explicit_later_expiry_and_cannot_be_replayed() {
    let old = qq_login();
    let issued = now();
    for data in [
        json!({"musickey":"mock-music"}),
        json!({"musickey":"mock-music", "keyExpiresIn":7200}),
        json!({"musickey":"mock-music", "musickeyCreateTime":issued}),
        json!({"musickey":"mock-music", "musickeyCreateTime":issued, "keyExpiresIn":60}),
        json!({"musickey":"mock-music", "musickeyCreateTime":issued, "keyExpiresIn":i64::MAX}),
    ] {
        assert!(parse_refreshed(&success(data), &old).is_err());
    }
    let body = success(json!({
        "musickey":"mock-music", "musickeyCreateTime":issued, "keyExpiresIn":7200
    }));
    let extended = parse_refreshed(&body, &old).unwrap();
    assert_eq!(extended.expires_at, issued + 7200);
    assert!(parse_refreshed(&body, &extended).is_err());
}

#[test]
fn user_info_determines_qq_expiry_even_when_optional_profile_codes_disagree() {
    let expired = json!({"code":0, "userInfo":{"code":1000}, "vipInfo":{"code":0}});
    assert!(!valid_user_info(&expired).unwrap());
    let valid = json!({
        "code":0, "userInfo":{"code":0,"data":{"nick":"demo"}},
        "vipInfo":{"code":1000}, "profileCard":{"code":40000}
    });
    assert!(valid_user_info(&valid).unwrap());
    for unknown in [
        json!({"code":0}),
        json!({"code":0, "userInfo":{"code":0,"data":{}}}),
        json!({"code":0, "userInfo":{"code":80105}}),
        json!({"code":0, "userInfo":{"code":2000}}),
        json!({"code":80105, "userInfo":{"code":1000}}),
    ] {
        assert!(valid_user_info(&unknown).is_err());
    }
}

#[test]
fn wechat_still_uses_its_refresh_key_and_expired_in() {
    let body = success(json!({
        "loginType":1, "musicid":123456, "musickey":"wx-music", "refresh_key":"wx-key",
        "access_token":"ignored", "refresh_token":"ignored", "keyExpiresIn":60, "expired_in":3600
    }));
    let before = now();
    let mut wx = parse_login_credential_response(&body, LoginType::Wechat, None).unwrap();
    assert_eq!(wx.login_type, LoginType::Wechat);
    assert!(wx.qq_tokens.is_none());
    assert!((before + 3600..=now() + 3600).contains(&wx.expires_at));
    assert!(wx.can_refresh());
    assert!(refresh_params(&wx).is_err());
    wx.refresh_key.clear();
    assert!(!wx.can_refresh());
}

#[test]
fn qq_tokens_stay_out_of_debug_errors_cookies_and_credential_serialization() {
    let old = qq_login();
    let denied = json!({"code":0, "req":{"code":1000,"data":{"errMsg":"mock-refresh"}}});
    let error = parse_refreshed(&denied, &old).unwrap_err();
    let debug = format!("{old:?}");
    for private in ["musicid: 123456", "mock-music", "mock-openid"] {
        assert!(!debug.contains(private));
    }
    let serialized = serde_json::to_string(&old).unwrap();
    for text in [debug, error, serialized, old.build_cookie_header()] {
        for secret in ["mock-access", "mock-refresh"] {
            assert!(!text.contains(secret));
        }
    }
}
