//! Alerts as the browser's own notifications (Web Push).
//!
//! The page asks the browser for a subscription — the push service's address
//! for this device, and two keys of the device's own — and hands it here. An
//! alert is encrypted to the device's keys (RFC 8291, aes128gcm) and posted to
//! that address, signed with the server's key (VAPID, RFC 8292) so the push
//! service knows who sends. Google, Mozilla, Apple and Microsoft carry it to the
//! phone; nothing here holds a connection open. Apple's service is reachable
//! from networks that block Telegram and Discord, which is why this exists.
//!
//! The signing key is made on first start and kept in the database, so there is
//! nothing to configure.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use ring::rand::SystemRandom;
use ring::{aead, agreement, hkdf, signature};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tradoor_store::now_ms;

use crate::api::{owner, ApiError, ApiResult, AppState};
use crate::dns::Doh;
use crate::notify::Outcome;
use crate::telegram::{clock, stamp};

/// The push services a subscription may point at. The server posts to the
/// address a page gives it, so any other host is refused.
const PUSH_HOSTS: [&str; 5] = ["fcm.googleapis.com", "push.services.mozilla.com", "web.push.apple.com", "notify.windows.com", "push.apple.com"];
/// How long a push service keeps trying a phone that is off: an alert hours
/// late is still worth seeing, a day late is not.
const TTL_SECS: u32 = 6 * 3600;
/// Record size written in the header; one record carries the whole message.
const RECORD_SIZE: u32 = 4096;
/// Push services take about 4 kB; the body is cut well under it.
const MAX_BODY: usize = 1500;
const QUEUE: usize = 4096;
const SEND_GAP: Duration = Duration::from_millis(20);
/// Devices one browser id may keep: a phone, a laptop, a few more.
const MAX_DEVICES: i64 = 10;

pub struct Device {
    pub id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub label: Option<String>,
    pub linked_at: i64,
    pub utc_offset: i32,
    pub zone: Option<String>,
    pub muted: bool,
}

struct Outgoing {
    endpoint: String,
    p256dh: String,
    auth: String,
    payload: String,
}

pub struct Push {
    http: reqwest::Client,
    pool: deadpool_postgres::Pool,
    key: signature::EcdsaKeyPair,
    /// The key's public half, as the page passes it to `pushManager.subscribe`.
    public: String,
    /// Who sends, for the push services: the site's address.
    subject: String,
    rng: SystemRandom,
    out: mpsc::Sender<Outgoing>,
}

impl Push {
    pub async fn start(pool: deadpool_postgres::Pool, doh: &Arc<Doh>, site: Option<&str>) -> anyhow::Result<Arc<Self>> {
        let rng = SystemRandom::new();
        let pkcs8 = {
            let client = pool.get().await?;
            match client.query_opt("SELECT pkcs8 FROM push_key WHERE id = 1", &[]).await? {
                Some(row) => row.get::<_, Vec<u8>>(0),
                None => {
                    let made = signature::EcdsaKeyPair::generate_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| anyhow::anyhow!("making the push key"))?;
                    client.execute("INSERT INTO push_key (id, pkcs8, created_at) VALUES (1, $1, $2) ON CONFLICT (id) DO NOTHING", &[&made.as_ref(), &now_ms()]).await?;
                    // Another server may have made one first: theirs is the one kept.
                    client.query_one("SELECT pkcs8 FROM push_key WHERE id = 1", &[]).await?.get(0)
                }
            }
        };
        let key = signature::EcdsaKeyPair::from_pkcs8(&signature::ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).map_err(|e| anyhow::anyhow!("reading the push key: {e}"))?;
        let public = B64.encode(signature::KeyPair::public_key(&key).as_ref());
        let subject = site.filter(|s| s.starts_with("https://")).unwrap_or("https://tradoorterminal.com").trim_end_matches('/').to_string();
        let http = reqwest::Client::builder().dns_resolver(doh.resolver()).timeout(Duration::from_secs(15)).build()?;
        let (out, rx) = mpsc::channel(QUEUE);
        let push = Arc::new(Self { http, pool, key, public, subject, rng, out });
        tokio::spawn(send_queued(push.clone(), rx));
        tracing::info!("web push ready");
        Ok(push)
    }

    pub async fn devices(&self, owner: &str) -> ApiResult<Vec<Device>> {
        let client = self.pool.get().await?;
        let rows = client
            .query("SELECT id, endpoint, p256dh, auth, label, linked_at, utc_offset, zone, muted FROM push_device WHERE owner = $1 ORDER BY linked_at", &[&owner])
            .await?;
        Ok(rows
            .iter()
            .map(|r| Device { id: r.get(0), endpoint: r.get(1), p256dh: r.get(2), auth: r.get(3), label: r.get(4), linked_at: r.get(5), utc_offset: r.get(6), zone: r.get(7), muted: r.get(8) })
            .collect())
    }

    /// Queue a notification to every device this browser turned on; whether any was.
    pub async fn send_to_owner(&self, owner: &str, text: impl Fn(i32) -> String) -> bool {
        let devices = match self.devices(owner).await {
            Ok(devices) => devices,
            Err(e) => {
                tracing::warn!(error = %e.1, "reading the push devices to notify");
                return false;
            }
        };
        let mut told = false;
        for device in devices.into_iter().filter(|d| !d.muted) {
            told = true;
            let payload = payload(&text(device.utc_offset));
            if self.out.try_send(Outgoing { endpoint: device.endpoint, p256dh: device.p256dh, auth: device.auth, payload }).is_err() {
                tracing::warn!("push queue full, notification dropped");
            }
        }
        told
    }

    /// Post one notification now. `Ok(false)` when the push service says the
    /// subscription is gone, so it is forgotten.
    async fn deliver(&self, to: &Outgoing) -> anyhow::Result<bool> {
        let ua_public = B64.decode(to.p256dh.trim_end_matches('='))?;
        let auth = B64.decode(to.auth.trim_end_matches('='))?;
        let body = encrypt(&self.rng, &ua_public, &auth, to.payload.as_bytes())?;
        let jwt = self.vapid(&to.endpoint)?;
        let res = self
            .http
            .post(&to.endpoint)
            .header("ttl", TTL_SECS.to_string())
            .header("urgency", "high")
            .header("content-encoding", "aes128gcm")
            .header("content-type", "application/octet-stream")
            .header("authorization", format!("vapid t={jwt}, k={}", self.public))
            .body(body)
            .send()
            .await?;
        let status = res.status();
        if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            return Ok(false);
        }
        if !status.is_success() {
            let why = res.text().await.unwrap_or_default();
            anyhow::bail!("{status}: {}", why.chars().take(200).collect::<String>());
        }
        Ok(true)
    }

    /// The signed token that says this server sends, for one push service.
    fn vapid(&self, endpoint: &str) -> anyhow::Result<String> {
        let url = reqwest::Url::parse(endpoint)?;
        let aud = format!("https://{}", url.host_str().unwrap_or_default());
        let exp = now_ms() / 1000 + 12 * 3600;
        let head = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = B64.encode(json!({ "aud": aud, "exp": exp, "sub": self.subject }).to_string());
        let signing = format!("{head}.{claims}");
        let sig = self.key.sign(&self.rng, signing.as_bytes()).map_err(|_| anyhow::anyhow!("signing the push token"))?;
        Ok(format!("{signing}.{}", B64.encode(sig.as_ref())))
    }

    async fn forget(&self, endpoint: &str) {
        match self.pool.get().await {
            Ok(client) => {
                if let Err(e) = client.execute("DELETE FROM push_device WHERE endpoint = $1", &[&endpoint]).await {
                    tracing::warn!(error = %e, "forgetting a push device");
                }
            }
            Err(e) => tracing::warn!(error = %e, "forgetting a push device"),
        }
    }
}

async fn send_queued(push: Arc<Push>, mut rx: mpsc::Receiver<Outgoing>) {
    while let Some(to) = rx.recv().await {
        let outcome = match push.deliver(&to).await {
            Ok(true) => Outcome::Sent,
            Ok(false) => {
                tracing::info!("a push subscription is gone, forgotten");
                push.forget(&to.endpoint).await;
                Outcome::Expired
            }
            Err(e) => {
                tracing::warn!(error = %e, "sending a push notification");
                Outcome::Failed
            }
        };
        crate::notify::count(&push.pool, "push", outcome).await;
        sleep(SEND_GAP).await;
    }
}

/// The notification the service worker shows: the message's first line as its
/// title, the rest as its body, and the first link in it to open on a tap.
pub fn payload(text: &str) -> String {
    let (title, body) = text.split_once('\n').unwrap_or((text, ""));
    let url = text.split_whitespace().find(|w| w.starts_with("https://")).unwrap_or("/");
    let body: String = body.chars().take(MAX_BODY).collect();
    json!({ "title": title.chars().take(120).collect::<String>(), "body": body, "url": url }).to_string()
}

/// The device's id: a hash of its address, so the address stays here.
fn device_id(endpoint: &str) -> String {
    Sha256::digest(endpoint.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Only an https address on a known push service is posted to.
pub fn allowed_endpoint(endpoint: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(endpoint) else { return false };
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https" && endpoint.len() <= 1024 && PUSH_HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]], len: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = vec![0; len];
    prk.expand(info, Len(len)).and_then(|okm| okm.fill(&mut out)).map_err(|_| anyhow::anyhow!("hkdf"))?;
    Ok(out)
}

/// RFC 8291: the message encrypted to the device's keys, with a key pair made
/// for this message alone.
fn encrypt(rng: &SystemRandom, ua_public: &[u8], auth: &[u8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mine = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, rng).map_err(|_| anyhow::anyhow!("making a message key"))?;
    let as_public = mine.compute_public_key().map_err(|_| anyhow::anyhow!("message key"))?.as_ref().to_vec();
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public);
    let ecdh = agreement::agree_ephemeral(mine, &peer, |secret| secret.to_vec()).map_err(|_| anyhow::anyhow!("the device's key is not a P-256 point"))?;
    let mut salt = [0u8; 16];
    ring::rand::SecureRandom::fill(rng, &mut salt).map_err(|_| anyhow::anyhow!("randomness"))?;
    seal(&ecdh, &as_public, ua_public, auth, &salt, plaintext)
}

/// The deterministic part of RFC 8291, given the shared secret and the salt.
fn seal(ecdh: &[u8], as_public: &[u8], ua_public: &[u8], auth: &[u8], salt: &[u8; 16], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(ecdh);
    let ikm = expand(&prk_key, &[b"WebPush: info\0", ua_public, as_public], 32)?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek = expand(&prk, &[b"Content-Encoding: aes128gcm\0"], 16)?;
    let nonce = expand(&prk, &[b"Content-Encoding: nonce\0"], 12)?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).map_err(|_| anyhow::anyhow!("aes key"))?);
    let mut record = plaintext.to_vec();
    record.push(2); // the last record's delimiter
    let nonce = aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| anyhow::anyhow!("nonce"))?;
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut record).map_err(|_| anyhow::anyhow!("sealing"))?;
    let mut body = Vec::with_capacity(86 + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

// ---------------------------------------------------------------- the API

fn enabled(state: &AppState) -> ApiResult<&Arc<Push>> {
    state.push.as_ref().ok_or_else(|| ApiError(StatusCode::SERVICE_UNAVAILABLE, "push notifications are not running on this server".into()))
}

/// `GET /api/push`: the server's public key, and this browser's devices.
pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let Some(push) = state.push.as_ref() else {
        return Ok(Json(json!({ "enabled": false, "devices": [] })));
    };
    let devices = push.devices(&owner).await?;
    Ok(Json(json!({
        "enabled": true,
        "publicKey": push.public,
        "devices": devices.iter().map(|d| json!({ "id": d.id, "label": d.label, "linkedAt": d.linked_at, "offsetMinutes": d.utc_offset, "zone": d.zone, "muted": d.muted })).collect::<Vec<_>>(),
    })))
}

/// `POST /api/push`: `{endpoint, keys: {p256dh, auth}, label, offsetMinutes, zone}`,
/// the subscription this browser just made. A device that was another
/// browser id's moves to this one.
pub async fn subscribe(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let push = enabled(&state)?;
    let endpoint = body["endpoint"].as_str().filter(|e| allowed_endpoint(e)).ok_or_else(|| ApiError::bad_request("endpoint must be a push service's https address"))?;
    let key = |name: &str, len: usize| {
        body["keys"][name]
            .as_str()
            .filter(|k| B64.decode(k.trim_end_matches('=')).is_ok_and(|b| b.len() == len))
            .ok_or_else(|| ApiError::bad_request(format!("keys.{name} must be the subscription's own key")))
    };
    let (p256dh, auth) = (key("p256dh", 65)?, key("auth", 16)?);
    let label: Option<String> = body["label"].as_str().map(|l| l.trim().chars().take(40).collect()).filter(|l: &String| !l.is_empty());
    let (offset, zone) = clock(&body);
    let id = device_id(endpoint);
    let client = state.pool.get().await?;
    let mine: i64 = client.query_one("SELECT count(*) FROM push_device WHERE owner = $1 AND endpoint <> $2", &[&owner, &endpoint]).await?.get(0);
    if mine >= MAX_DEVICES {
        return Err(ApiError::bad_request(format!("{MAX_DEVICES} devices at most: remove one first")));
    }
    client
        .execute(
            "INSERT INTO push_device (endpoint, id, owner, p256dh, auth, label, linked_at, utc_offset, zone) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (endpoint) DO UPDATE SET owner = $3, p256dh = $4, auth = $5, label = $6, utc_offset = $8, zone = $9, muted = false",
            &[&endpoint, &id, &owner, &p256dh, &auth, &label, &now_ms(), &offset, &zone],
        )
        .await?;
    // The first one says it works, the way Telegram's and Discord's do.
    let hello = format!("Tradoor Terminal notifications are on\nAlerts will arrive on this device like this. {}", stamp(now_ms(), offset));
    let _ = push.out.try_send(Outgoing { endpoint: endpoint.to_string(), p256dh: p256dh.to_string(), auth: auth.to_string(), payload: payload(&hello) });
    Ok(Json(json!({ "id": id })))
}

/// `PATCH /api/push`: the reader's zone changed.
pub async fn set_clock(State(state): State<AppState>, headers: HeaderMap, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    enabled(&state)?;
    let (offset, zone) = clock(&body);
    let client = state.pool.get().await?;
    let changed = client.execute("UPDATE push_device SET utc_offset = $2, zone = $3 WHERE owner = $1", &[&owner, &offset, &zone]).await?;
    Ok(Json(json!({ "devices": changed })))
}

/// `PATCH /api/push/{id}`: `{muted}` turns one device off or back on.
pub async fn set_muted(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    enabled(&state)?;
    let muted = body["muted"].as_bool().ok_or_else(|| ApiError::bad_request("muted must be true or false"))?;
    let client = state.pool.get().await?;
    let changed = client.execute("UPDATE push_device SET muted = $3 WHERE owner = $1 AND id = $2", &[&owner, &id, &muted]).await? > 0;
    Ok(Json(json!({ "changed": changed })))
}

/// `DELETE /api/push/{id}`: stop sending to one device.
pub async fn unlink(State(state): State<AppState>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    enabled(&state)?;
    let client = state.pool.get().await?;
    let gone = client.execute("DELETE FROM push_device WHERE owner = $1 AND id = $2", &[&owner, &id]).await? > 0;
    Ok(Json(json!({ "unlinked": gone })))
}

/// `POST /api/push/test`: one notification to each device, now.
pub async fn test(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let owner = owner(&headers)?;
    let push = enabled(&state)?;
    let devices = push.devices(&owner).await?;
    if devices.is_empty() {
        return Err(ApiError::bad_request("no device has notifications on for this browser yet"));
    }
    let now = now_ms();
    for device in &devices {
        let text = format!("Tradoor Terminal test\nAlerts will arrive like this. {}", stamp(now, device.utc_offset));
        let to = Outgoing { endpoint: device.endpoint.clone(), p256dh: device.p256dh.clone(), auth: device.auth.clone(), payload: payload(&text) };
        match push.deliver(&to).await {
            Ok(true) => {}
            Ok(false) => {
                push.forget(&device.endpoint).await;
                return Err(ApiError(StatusCode::GONE, "this device's subscription has expired: turn notifications on again".into()));
            }
            Err(e) => {
                tracing::warn!(error = %e, "sending a push test");
                return Err(ApiError(StatusCode::BAD_GATEWAY, "the push service refused the notification".into()));
            }
        }
    }
    Ok(Json(json!({ "sent": devices.len() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(s: &str) -> Vec<u8> {
        B64.decode(s).unwrap()
    }

    /// RFC 8291 appendix A, byte for byte.
    #[test]
    fn a_message_is_sealed_the_way_the_rfc_shows() {
        let ua_public = b("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4");
        let auth = b("BTBZMqHH6r4Tts7J_aSIgg");
        let as_public = b("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8");
        let ecdh = b("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs");
        let salt: [u8; 16] = b("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = seal(&ecdh, &as_public, &ua_public, &auth, &salt, b"When I grow up, I want to be a watermelon").unwrap();
        let mut want = b("DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8");
        want.extend(b("8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ"));
        assert_eq!(body, want);
    }

    #[test]
    fn only_a_known_push_service_is_posted_to() {
        assert!(allowed_endpoint("https://fcm.googleapis.com/fcm/send/abc"));
        assert!(allowed_endpoint("https://web.push.apple.com/QK2x"));
        assert!(allowed_endpoint("https://updates.push.services.mozilla.com/wpush/v2/x"));
        assert!(allowed_endpoint("https://wns2-db5p.notify.windows.com/w/?token=x"));
        assert!(!allowed_endpoint("http://fcm.googleapis.com/x"), "https only");
        assert!(!allowed_endpoint("https://evil.com/fcm.googleapis.com"));
        assert!(!allowed_endpoint("https://fcm.googleapis.com.evil.com/x"));
        assert!(!allowed_endpoint("https://127.0.0.1/x"));
    }

    #[test]
    fn the_first_line_is_the_title_and_a_link_is_opened() {
        let p: Value = serde_json::from_str(&payload("🟢 SOLUSDT Greater Than 114.80\nfired at 115.20\nhttps://tradoorterminal.com/?m=x")).unwrap();
        assert_eq!(p["title"], "🟢 SOLUSDT Greater Than 114.80");
        assert_eq!(p["body"], "fired at 115.20\nhttps://tradoorterminal.com/?m=x");
        assert_eq!(p["url"], "https://tradoorterminal.com/?m=x");
        let bare: Value = serde_json::from_str(&payload("one line")).unwrap();
        assert_eq!((bare["title"].as_str(), bare["body"].as_str(), bare["url"].as_str()), (Some("one line"), Some(""), Some("/")));
    }

    #[test]
    fn a_device_id_does_not_carry_its_address() {
        let id = device_id("https://fcm.googleapis.com/fcm/send/abc");
        assert_eq!(id.len(), 16);
        assert!(!id.contains("fcm"));
    }
}
