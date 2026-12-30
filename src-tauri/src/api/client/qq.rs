//! 仅处理手机 QQ 扫码得到的账号。互联令牌的 expired_at 不能用作音乐会话的截止时间。
use super::{
    first_non_empty_str, is_auth_expired_code, parse_login_credential_response, QqMusicClient,
};
use crate::api::credential::{Credential, LoginType, QqTokens};
use crate::api::renewal_log::{event, Event};
use serde_json::{json, Value};

pub(crate) const QQ_EXPIRED: &str = "QQ 音乐登录已失效，请重新扫码登录";

fn number(data: &Value, key: &str) -> Option<i64> {
    let n = data.get(key)?;
    n.as_i64().or_else(|| n.as_str()?.parse().ok())
}

pub(super) fn parse_tokens(data: &Value, previous: Option<&Credential>) -> Option<QqTokens> {
    let mut tokens = previous
        .and_then(|c| c.qq_tokens.clone())
        .unwrap_or_default();
    if let Some(token) = first_non_empty_str(&[data.get("access_token"), data.get("accessToken")]) {
        tokens.access_token = token;
    }
    if let Some(token) = first_non_empty_str(&[data.get("refresh_token"), data.get("refreshToken")])
    {
        tokens.refresh_token = token;
    }
    if let Some(expiry) = number(data, "expired_at")
        .or_else(|| number(data, "expiredAt"))
        .filter(|n| *n > 0)
    {
        tokens.expired_at = expiry;
    }
    (!tokens.refresh_token.is_empty() || !tokens.access_token.is_empty()).then_some(tokens)
}

fn issued_at(data: &Value, now: i64) -> Option<i64> {
    let raw = number(data, "musickeyCreateTime")?;
    let seconds = if raw >= 1_000_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    (1_000_000_000..=now + 300)
        .contains(&seconds)
        .then_some(seconds)
}

pub(super) fn key_deadline(data: &Value, now: i64) -> i64 {
    let ttl = ["keyExpiresIn", "expired_in"]
        .into_iter()
        .filter_map(|k| number(data, k))
        .find(|s| (1..=365 * 86400).contains(s))
        .unwrap_or(3 * 86400);
    issued_at(data, now).unwrap_or(now) + ttl
}

// 只有登录用户接口明确表示失效时才返回 false。其他业务错误、网络失败和空数据均不注销。
pub(super) fn valid_user_info(body: &Value) -> Result<bool, String> {
    if body.get("code").and_then(Value::as_i64) == Some(0) {
        let code = body.pointer("/userInfo/code").and_then(Value::as_i64);
        if code.is_some_and(is_auth_expired_code) {
            event(Event::SessionExpired, code);
            return Ok(false);
        }
        if code == Some(0)
            && body
                .pointer("/userInfo/data")
                .and_then(Value::as_object)
                .is_some_and(|v| !v.is_empty())
        {
            return Ok(true);
        }
    }
    Err("暂时无法核实 QQ 登录状态，请稍后重试".into())
}

fn refresh_params(current: &Credential) -> Result<Value, String> {
    let tokens = current
        .qq_tokens
        .as_ref()
        .filter(|_| current.login_type == LoginType::Qq && current.can_refresh())
        .ok_or("缺少 QQ 续期令牌，请重新扫码登录")?;
    let musicid = current
        .effective_uin_string()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or("缺少有效的 QQ 音乐账号")?;
    Ok(json!({
        "openid": current.openid,
        "access_token": tokens.access_token,
        "refresh_token": tokens.refresh_token,
        "expired_in": tokens.expired_at,
        "musicid": musicid,
        "musickey": current.musickey,
        "refresh_key": current.refresh_key,
        "loginMode": 2
    }))
}

fn parse_refreshed(body: &Value, old: &Credential) -> Result<Credential, String> {
    let req = body.get("req").or_else(|| body.get("req_0"));
    let top = body.get("code").and_then(Value::as_i64);
    let sub = req.and_then(|r| r.get("code")).and_then(Value::as_i64);
    if top != Some(0) || sub != Some(0) {
        event(
            Event::RefreshRejected,
            if top == Some(0) { sub } else { top },
        );
        return Err("QQ 续期请求未成功".into());
    }
    let data = req.and_then(|v| v.get("data")).unwrap_or(&Value::Null);
    let expected = old.effective_uin_string();
    // 续期必须确实返回会话，不能让通用解析器用旧密钥和默认三天伪造成功。
    if first_non_empty_str(&[data.get("musickey"), data.get("musicKey")]).is_none()
        || ["musicid", "str_musicid", "uin"].iter().any(|key| {
            data.get(*key).is_some_and(|id| {
                id.as_u64()
                    .map(|n| n.to_string())
                    .as_deref()
                    .or(id.as_str())
                    != Some(expected.as_str())
            })
        })
    {
        return Err("QQ 续期未返回本账号的有效会话".into());
    }
    let next = parse_login_credential_response(body, LoginType::Qq, Some(old))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if next.expires_at <= now
        || next.openid != old.openid
        || (next.musickey == old.musickey
            && (next.expires_at <= old.expires_at
                || issued_at(data, now).is_none()
                || !number(data, "keyExpiresIn").is_some_and(|s| (1..=365 * 86400).contains(&s))))
    {
        return Err("QQ 登录会话未更新".into());
    }
    Ok(next)
}

impl QqMusicClient {
    pub(crate) async fn qq_session_valid(&self, cred: &Credential) -> Result<bool, String> {
        let payload = json!({
            "comm":self.build_auth_comm(Some(cred)),
            "userInfo":{"module":"music.UserInfo.userInfoServer","method":"GetLoginUserInfo","param":{}}
        });
        let body = self
            .post_musicu(&payload, Some(cred))
            .await
            .map_err(|_| "暂时无法连接 QQ 登录服务")?;
        valid_user_info(&body)
    }

    pub(super) async fn refresh_qq(&self, old: &Credential) -> Result<Credential, String> {
        let payload = json!({
            "comm": self.build_auth_comm(Some(old)),
            "req":{"module":"music.login.LoginServer","method":"Login","param":refresh_params(old)?}
        });
        // 令牌可能轮换，网络超时后不要立即通过另一个网关重复提交。
        let body = self.post_musicu(&payload, Some(old)).await.map_err(|_| {
            event(Event::RefreshNetworkError, None);
            "QQ 续期请求暂时无法完成"
        })?;
        let new = parse_refreshed(&body, old).inspect_err(|_| {
            if body
                .pointer("/req/code")
                .or_else(|| body.pointer("/req_0/code"))
                .and_then(Value::as_i64)
                == Some(0)
            {
                event(Event::RefreshInvalidResponse, None);
            }
        })?;
        if !matches!(self.qq_session_valid(&new).await, Ok(true)) {
            event(Event::RefreshValidationFailed, None);
            return Err("QQ 续期后的会话尚未通过验证".into());
        }
        Ok(new)
    }
}

#[cfg(test)]
mod tests;
