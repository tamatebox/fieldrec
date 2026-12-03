//! 管理画面の認証：Cloudflare Access が付ける JWT を確かめる。
//!
//! Access の手前の設定を間違えても管理画面が開かないように、アプリでも署名・宛先・発行元を確かめる。
//! https://developers.cloudflare.com/cloudflare-one/identity/authorization-cookie/validating-json/

use std::sync::Mutex;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

pub const HEADER: &str = "cf-access-jwt-assertion";
pub const COOKIE: &str = "CF_Authorization";
const JWKS_TTL: Duration = Duration::from_secs(3600);
const JWKS_TIMEOUT: Duration = Duration::from_secs(10);

pub trait Verifier: Send + Sync {
    /// 正しければ利用者（メールアドレス）を返す。
    fn verify(&self, token: &str) -> Result<String, String>;
}

#[derive(Deserialize)]
struct Claims {
    email: Option<String>,
    sub: Option<String>,
}

pub struct AccessVerifier {
    issuer: String,
    aud: String,
    certs_url: String,
    cache: Mutex<Option<(Instant, JwkSet)>>,
}

impl AccessVerifier {
    pub fn new(team_domain: &str, aud: &str) -> Self {
        let domain = team_domain.trim_start_matches("https://").trim_end_matches('/');
        let issuer = format!("https://{domain}");
        AccessVerifier {
            certs_url: format!("{issuer}/cdn-cgi/access/certs"),
            issuer,
            aud: aud.into(),
            cache: Mutex::new(None),
        }
    }

    /// 鍵を渡して作る（テスト用。取り直しはしない）。
    pub fn with_keys(issuer: &str, aud: &str, keys: JwkSet) -> Self {
        AccessVerifier {
            issuer: issuer.into(),
            aud: aud.into(),
            certs_url: String::new(),
            cache: Mutex::new(Some((Instant::now() + Duration::from_secs(10 * 365 * 86400), keys))),
        }
    }

    fn key(&self, kid: &str) -> Result<DecodingKey, String> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = |c: &Option<(Instant, JwkSet)>| {
            c.as_ref().is_some_and(|(at, set)| at.elapsed() < JWKS_TTL && set.find(kid).is_some())
        };
        if !fresh(&cache) && !self.certs_url.is_empty() {
            // ureq の既定は時間切れが無い。鍵の取得が返らないと、cache の鍵を持ったまま
            // 管理画面の要求がすべて止まり、ブロッキング用のスレッドを使い切るので、時間を区切る
            let agent = ureq::Agent::new_with_config(
                ureq::Agent::config_builder().timeout_global(Some(JWKS_TIMEOUT)).build(),
            );
            let set: JwkSet = agent
                .get(&self.certs_url)
                .call()
                .map_err(|e| format!("Access の鍵を取れません: {e}"))?
                .body_mut()
                .read_json()
                .map_err(|e| format!("Access の鍵が読めません: {e}"))?;
            *cache = Some((Instant::now(), set));
        }
        let jwk = cache.as_ref().and_then(|(_, set)| set.find(kid)).ok_or("鍵が見つかりません")?;
        DecodingKey::from_jwk(jwk).map_err(|e| e.to_string())
    }
}

impl Verifier for AccessVerifier {
    fn verify(&self, token: &str) -> Result<String, String> {
        let header = decode_header(token).map_err(|e| e.to_string())?;
        let kid = header.kid.ok_or("kid がありません")?;
        let key = self.key(&kid)?;
        let mut v = Validation::new(Algorithm::RS256);
        v.set_audience(&[&self.aud]);
        v.set_issuer(&[&self.issuer]);
        let data = decode::<Claims>(token, &key, &v).map_err(|e| e.to_string())?;
        Ok(data.claims.email.or(data.claims.sub).unwrap_or_default())
    }
}

/// Cookie ヘッダーから値を取り出す。
pub fn cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').filter_map(|kv| kv.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v)
}
