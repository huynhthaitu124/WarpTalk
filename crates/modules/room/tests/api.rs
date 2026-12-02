#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;
use warptalk_config::JwtConfig;
use warptalk_kernel::{Clock, FixedClock, RoomId, SystemClock, UserId, WorkspaceId, WorkspaceRole};
use warptalk_room::application::ports::{
    InMemoryWorkspacePolicy, NoopVoiceConsentDirectory, RecordingInviteNotifier,
    VoiceConsentDirectory,
};
use warptalk_room::infrastructure::redis_publisher::RedisRoomEventPublisher;
use warptalk_room::{MIGRATIONS, RoomDeps, RoomModule};
use warptalk_web::JwtKeys;

struct Ctx {
    pool: PgPool,
    router: Router,
    module: RoomModule,
    keys: JwtKeys,
    policy: Arc<InMemoryWorkspacePolicy>,
    redis: redis::aio::ConnectionManager,
}

async fn ctx() -> Option<Ctx> {
    ctx_with(Arc::new(SystemClock)).await
}

async fn ctx_with(clock: Arc<dyn Clock>) -> Option<Ctx> {
    ctx_with_consent(clock, Arc::new(NoopVoiceConsentDirectory)).await
}

/// Consent directory the tests flip at runtime (stands in for the identity adapter).
#[derive(Default)]
struct SettableConsent(std::sync::Mutex<std::collections::HashSet<UserId>>);

#[async_trait::async_trait]
impl VoiceConsentDirectory for SettableConsent {
    async fn has_voice_clone_consent(&self, user: UserId) -> warptalk_kernel::AppResult<bool> {
        Ok(self.0.lock().unwrap().contains(&user))
    }
}

async fn ctx_with_consent(
    clock: Arc<dyn Clock>,
    consent: Arc<dyn VoiceConsentDirectory>,
) -> Option<Ctx> {
    let (Ok(db), Ok(redis_url)) = (std::env::var("DATABASE_URL"), std::env::var("REDIS_URL"))
    else {
        println!("DATABASE_URL / REDIS_URL unset; skipping");
        return None;
    };
    let pool = warptalk_db::connect(&db, 5).await.unwrap();
    warptalk_db::run_migrations(&pool, &[MIGRATIONS])
        .await
        .unwrap();
    let keys = JwtKeys::from_config(&JwtConfig {
        secret: "test-secret-test-secret-test-secret-1234".into(),
        issuer: "test".into(),
        audience: "test".into(),
        access_ttl_seconds: 900,
        refresh_ttl_seconds: 3600,
    });
    let redis = warptalk_bus::connect(&redis_url).await.unwrap();
    let policy = Arc::new(InMemoryWorkspacePolicy::default());
    let module = RoomModule::new(RoomDeps {
        pool: pool.clone(),
        jwt: keys.clone(),
        clock,
        workspace: policy.clone(),
        consent,
        events: Arc::new(RedisRoomEventPublisher::new(redis.clone())),
    });
    Some(Ctx {
        pool,
        router: module.router(),
        module,
        keys,
        policy,
        redis,
    })
}

impl Ctx {
    async fn call(
        &self,
        m: Method,
        uri: &str,
        u: UserId,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.call_on(m, uri, u, None, body).await
    }

    /// Like `call`, from the install `device` (`X-WarpTalk-Device`).
    async fn call_on(
        &self,
        m: Method,
        uri: &str,
        u: UserId,
        device: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let token = self
            .keys
            .issue_access(u, Uuid::new_v4(), false, chrono::Utc::now())
            .unwrap()
            .0;
        let mut b = Request::builder()
            .method(m)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        if let Some(d) = device {
            b = b.header("x-warptalk-device", d);
        }
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(&self, uri: &str, u: UserId) -> (StatusCode, Value) {
        self.call(Method::POST, uri, u, None).await
    }

    async fn cached_routes(&mut self, room: &str) -> (Value, i64) {
        let key = format!("translationRoom:{room}:audio_routes");
        let raw: String = redis::cmd("GET")
            .arg(&key)
            .query_async(&mut self.redis)
            .await
            .unwrap();
        let ttl: i64 = redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut self.redis)
            .await
            .unwrap();
        (serde_json::from_str(&raw).unwrap(), ttl)
    }

    async fn session_counts(&self, room: &str) -> (i64, i64) {
        let rid: Uuid = room.parse().unwrap();
        let q = |status: &'static str| {
            let pool = self.pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM translation_room.translation_room_sessions \
                     WHERE translation_room_id = $1 AND status = $2",
                )
                .bind(rid)
                .bind(status)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        (q("ACTIVE").await, q("ENDED").await)
    }
}

fn route_pairs(snapshot: &Value, parts: &[(&str, &str)]) -> Vec<(String, String, String, String)> {
    let name = |id: &str| parts.iter().find(|(i, _)| *i == id).unwrap().1.to_owned();
    let mut v: Vec<_> = snapshot["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                name(r["source_participant_id"].as_str().unwrap()),
                name(r["target_participant_id"].as_str().unwrap()),
                r["source_language"].as_str().unwrap().to_owned(),
                r["target_language"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    v.sort();
    v
}

fn s(a: &str, b: &str, c: &str, d: &str) -> (String, String, String, String) {
    (a.into(), b.into(), c.into(), d.into())
}

#[tokio::test]
async fn full_room_flow() {
    let Some(mut c) = ctx().await else { return };
    let (host, alice, bob, outsider) = (UserId::new(), UserId::new(), UserId::new(), UserId::new());
    let ws = WorkspaceId::new();
    for u in [host, alice, bob] {
        c.policy.set_role(ws, u, WorkspaceRole::Member);
    }
    let rooms = "/translation-rooms";

    // create: non-member refused, member ok
    let body = json!({"workspaceId": ws, "title": "Standup", "sourceLanguage": "vi", "targetLanguages": ["en"]});
    let (st, _) = c
        .call(Method::POST, rooms, outsider, Some(body.clone()))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = c.call(Method::POST, rooms, host, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["status"], "WAITING");
    assert_eq!(v["roomCode"].as_str().unwrap().len(), 12);
    let room = v["id"].as_str().unwrap().to_owned();
    let code = v["roomCode"].as_str().unwrap().to_owned();

    // scheduled in the future
    let later = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
    let (st, v) = c
        .call(
            Method::POST,
            rooms,
            host,
            Some(
                json!({"workspaceId": ws, "title": "Later", "sourceLanguage": "vi",
                        "targetLanguages": ["en"], "scheduledAt": later}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["status"], "SCHEDULED");

    // list / detail / access
    let (st, v) = c
        .call(
            Method::GET,
            &format!("{rooms}?workspaceId={ws}&status=WAITING"),
            alice,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["total"], 1);
    let (st, _) = c
        .call(
            Method::GET,
            &format!("{rooms}?workspaceId={ws}"),
            outsider,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = c
        .call(Method::GET, &format!("{rooms}/{room}"), outsider, None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = c
        .call(Method::GET, &format!("{rooms}/{room}"), alice, None)
        .await;
    assert_eq!(
        (st, v["roomCode"].as_str().unwrap()),
        (StatusCode::OK, code.as_str())
    );

    // alice joins by code: approval required -> WAITING
    let join = json!({"roomCode": code, "speakLanguage": "en", "listenLanguage": "en", "displayName": "Alice"});
    let (st, v) = c
        .call(Method::POST, &format!("{rooms}/join"), alice, Some(join))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "WAITING");
    let alice_pid = v["id"].as_str().unwrap().to_owned();
    // language outside the room is rejected
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            alice,
            Some(json!({"speakLanguage": "fr", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::BAD_REQUEST, "LANGUAGE_NOT_IN_ROOM")
    );

    // lifecycle is host only
    let (st, v) = c.post(&format!("{rooms}/{room}/start"), alice).await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::FORBIDDEN, "FORBIDDEN")
    );
    let (st, _) = c.post(&format!("{rooms}/{room}/start"), outsider).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // admit is host only, then works
    let admit = format!("{rooms}/{room}/participants/{alice_pid}/admit");
    let (st, _) = c.call(Method::PUT, &admit, alice, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = c.call(Method::PUT, &admit, host, None).await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "CONNECTED")
    );
    let (st, _) = c.call(Method::PUT, &admit, host, None).await;
    assert_eq!(st, StatusCode::CONFLICT);

    let (st, v) = c
        .call(
            Method::GET,
            &format!("{rooms}/{room}/participants"),
            host,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let host_pid = v
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["role"] == "HOST")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let parts = [(host_pid.as_str(), "host"), (alice_pid.as_str(), "alice")];

    // start: session opened, routes published to Redis (host vi/vi, alice en/en)
    let (st, v) = c.post(&format!("{rooms}/{room}/start"), host).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["status"], "IN_PROGRESS");
    assert_eq!(v["translationActive"], true);
    assert_eq!(c.session_counts(&room).await, (1, 0));
    let (snap, ttl) = c.cached_routes(&room).await;
    assert!(ttl > 43_000 && ttl <= 43_200, "ttl {ttl}");
    assert_eq!(snap["room_status"], "IN_PROGRESS");
    assert_eq!(snap["translation_active"], true);
    assert_eq!(snap["room_languages"], json!(["vi", "en"]));
    assert_eq!(
        route_pairs(&snap, &parts),
        vec![
            s("alice", "host", "en", "vi"),
            s("host", "alice", "vi", "en")
        ]
    );
    assert!(
        snap["routes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "PENDING")
    );
    // every route also names the users behind its participants (LiveKit identity / consent key)
    let user_of = |pid: &str| if pid == host_pid { host } else { alice };
    for r in snap["routes"].as_array().unwrap() {
        let (sp, tp) = (
            r["source_participant_id"].as_str().unwrap(),
            r["target_participant_id"].as_str().unwrap(),
        );
        assert_eq!(r["source_user_id"], user_of(sp).to_string(), "{r}");
        assert_eq!(r["target_user_id"], user_of(tp).to_string(), "{r}");
        // B-03/B-07: the source participant's display name travels with the route
        let want = if sp == host_pid { "Host" } else { "Alice" };
        assert_eq!(r["source_display_name"], want, "{r}");
    }
    // idempotent start keeps one session
    let (st, _) = c.post(&format!("{rooms}/{room}/start"), host).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(c.session_counts(&room).await, (1, 0));

    // GET routes mirrors the snapshot
    let (st, v) = c
        .call(
            Method::GET,
            &format!("{rooms}/{room}/audio-routes"),
            alice,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["routes"].as_array().unwrap().len(), 2);
    assert_eq!(v["translationActive"], true);

    // alice listens in vi: host->alice disappears, alice->host stays
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            alice,
            Some(json!({"speakLanguage": "en", "listenLanguage": "vi"})),
        )
        .await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "CONNECTED")
    );
    let (snap, _) = c.cached_routes(&room).await;
    assert_eq!(
        route_pairs(&snap, &parts),
        // Same-language pairs get a passthrough route (transcript, no MT/TTS).
        vec![
            s("alice", "host", "en", "vi"),
            s("host", "alice", "vi", "vi")
        ]
    );
    // alice back to en: route recreated (PENDING)
    c.call(
        Method::POST,
        &format!("{rooms}/{room}/join"),
        alice,
        Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
    )
    .await;
    let (st, v) = c
        .post(&format!("{rooms}/{room}/audio-routes/generate"), alice)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v2) = c
        .post(&format!("{rooms}/{room}/audio-routes/generate"), host)
        .await;
    assert_eq!(st, StatusCode::OK, "{v} {v2}");
    assert_eq!(v2["routes"].as_array().unwrap().len(), 2);

    // pause closes the session; resume opens a new one
    let (st, v) = c.post(&format!("{rooms}/{room}/pause"), host).await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "PAUSED")
    );
    assert_eq!(c.session_counts(&room).await, (0, 1));
    let (snap, _) = c.cached_routes(&room).await;
    assert_eq!(
        (
            snap["room_status"].as_str().unwrap(),
            snap["translation_active"].as_bool().unwrap()
        ),
        ("PAUSED", false)
    );
    let (st, _) = c.post(&format!("{rooms}/{room}/start"), host).await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (st, v) = c.post(&format!("{rooms}/{room}/resume"), host).await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "IN_PROGRESS")
    );
    assert_eq!(c.session_counts(&room).await, (1, 1));

    // stop translation: room stays IN_PROGRESS, translation inactive
    let (st, v) = c
        .post(&format!("{rooms}/{room}/translation/stop"), host)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (
            v["status"].as_str().unwrap(),
            v["translationActive"].as_bool().unwrap()
        ),
        ("IN_PROGRESS", false)
    );
    assert_eq!(c.session_counts(&room).await, (0, 2));
    let (snap, _) = c.cached_routes(&room).await;
    assert_eq!(snap["translation_active"], false);
    let (st, v) = c.post(&format!("{rooms}/{room}/resume"), host).await;
    assert_eq!(
        (st, v["translationActive"].as_bool().unwrap()),
        (StatusCode::OK, true)
    );

    // kicked users cannot rejoin; host cannot be kicked
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/join"),
            bob,
            Some(json!({"roomCode": code, "speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "WAITING")
    );
    let bob_pid = v["id"].as_str().unwrap().to_owned();
    let (st, _) = c
        .call(
            Method::PUT,
            &format!("{rooms}/{room}/participants/{host_pid}/kick"),
            host,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let kick = format!("{rooms}/{room}/participants/{bob_pid}/kick");
    let (st, _) = c.call(Method::PUT, &kick, alice, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = c.call(Method::PUT, &kick, host, None).await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "KICKED")
    );
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            bob,
            Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    let (st, _) = c
        .call(
            Method::POST,
            &format!("{rooms}/join"),
            bob,
            Some(json!({"roomCode": code, "speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // alice leaves: her routes go away
    let (st, v) = c
        .call(
            Method::PUT,
            &format!("{rooms}/{room}/participants/me/leave"),
            alice,
            None,
        )
        .await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "LEFT")
    );
    let (snap, _) = c.cached_routes(&room).await;
    assert!(snap["routes"].as_array().unwrap().is_empty());

    // facade
    let rid = room.parse().unwrap();
    assert_eq!(
        c.module.queries().effective_host(rid).await.unwrap(),
        Some(host)
    );
    assert_eq!(
        c.module.queries().room_workspace(rid).await.unwrap(),
        Some(ws)
    );

    let summary = c.module.queries().room_summary(rid).await.unwrap().unwrap();
    assert_eq!(
        (
            summary.workspace_id,
            summary.host_id,
            summary.effective_host_id
        ),
        (ws, host, host)
    );
    assert!(!summary.status.is_empty());
    let p = c
        .module
        .queries()
        .participant_summary(rid, host)
        .await
        .unwrap();
    assert!(p.is_some());
    assert!(
        c.module
            .queries()
            .participant_summary(rid, outsider)
            .await
            .unwrap()
            .is_none()
    );

    // end (host only), idempotent, then the room is closed
    let (st, _) = c.post(&format!("{rooms}/{room}/end"), alice).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = c.post(&format!("{rooms}/{room}/end"), host).await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "ENDED")
    );
    assert_eq!(c.session_counts(&room).await.0, 0);
    let (st, _) = c.post(&format!("{rooms}/{room}/end"), host).await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            alice,
            Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "INVALID_STATE")
    );
    let (st, _) = c.post(&format!("{rooms}/{room}/cancel"), host).await;
    assert_eq!(st, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cancel_and_inactive_workspace() {
    let Some(c) = ctx().await else { return };
    let (host, other) = (UserId::new(), UserId::new());
    let ws = WorkspaceId::new();
    c.policy.set_role(ws, host, WorkspaceRole::Owner);
    c.policy.set_role(ws, other, WorkspaceRole::Admin);
    let (_, v) = c
        .call(
            Method::POST,
            "/translation-rooms",
            host,
            Some(
                json!({"workspaceId": ws, "title": "T", "sourceLanguage": "en",
                        "targetLanguages": ["vi"], "requiresApproval": false}),
            ),
        )
        .await;
    let room = v["id"].as_str().unwrap().to_owned();
    // workspace suspended: start blocked
    c.policy.set_active(ws, false);
    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/start"), host)
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    c.policy.set_active(ws, true);
    // generate with no one but host: ok; cancel from WAITING by host
    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/cancel"), host)
        .await;
    assert_eq!(
        (st, v["status"].as_str().unwrap()),
        (StatusCode::OK, "CANCELLED")
    );
    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/start"), host)
        .await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "INVALID_STATE")
    );
    let (st, _) = c
        .post(
            "/translation-rooms/00000000-0000-0000-0000-000000000000/start",
            host,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ external bridge (D2)

fn meet_code() -> String {
    let h = Uuid::new_v4().simple().to_string();
    let l: Vec<char> = h
        .chars()
        .map(|c| (b'a' + (c.to_digit(16).unwrap() as u8)) as char)
        .collect();
    let s: String = l.iter().collect();
    format!("{}-{}-{}", &s[0..3], &s[3..7], &s[7..10])
}

fn claim_body(ws: WorkspaceId, code: &str) -> Value {
    json!({"workspaceId": ws, "provider": "google_meet", "meetingUrl": format!("https://meet.google.com/{code}"),
           "sourceLanguage": "vi", "targetLanguages": ["en"]})
}

const CLAIM: &str = "/translation-rooms/bridge/claim";

fn bridge_uri(room: &str, tail: &str) -> String {
    format!("/translation-rooms/{room}/bridge/{tail}")
}

/// Workspace with `n` members.
fn members(c: &Ctx, n: usize) -> (WorkspaceId, Vec<UserId>) {
    let ws = WorkspaceId::new();
    let users: Vec<UserId> = (0..n).map(|_| UserId::new()).collect();
    for u in &users {
        c.policy.set_role(ws, *u, WorkspaceRole::Member);
    }
    (ws, users)
}

#[tokio::test]
async fn bridge_claim_is_idempotent_per_meeting() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 2);
    let (a, b) = (u[0], u[1]);
    let code = meet_code();

    let (st, v) = c
        .call(Method::POST, CLAIM, a, Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["created"], true);
    assert_eq!(v["bridgeRole"], "capturer");
    assert_eq!(v["roomType"], "EXTERNAL_BRIDGE");
    assert_eq!(v["bridge"]["provider"], "google_meet");
    assert_eq!(v["bridge"]["meetingCode"], code);
    assert_eq!(v["bridge"]["capturerUserId"], a.to_string());
    assert_eq!(v["bridge"]["audioMode"], "voice");
    assert_eq!(v["heartbeatIntervalSeconds"], 15);
    assert_eq!(v["leaseSeconds"], 45);
    let room = v["id"].as_str().unwrap().to_owned();

    // same meeting (bare code, other member): same room, not capturer
    let body = json!({"workspaceId": ws, "provider": "google_meet", "code": code.to_uppercase(),
                      "sourceLanguage": "vi", "targetLanguages": ["en"]});
    let (st, v) = c.call(Method::POST, CLAIM, b, Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], room.as_str());
    assert_eq!(v["created"], false);
    assert_eq!(v["bridgeRole"], "viewer");
    assert_eq!(v["bridge"]["capturerUserId"], a.to_string());

    // the capturer re-claiming keeps the role
    let (st, v) = c
        .call(Method::POST, CLAIM, a, Some(claim_body(ws, &code)))
        .await;
    assert_eq!(
        (
            st,
            v["id"].as_str().unwrap(),
            v["bridgeRole"].as_str().unwrap()
        ),
        (StatusCode::OK, room.as_str(), "capturer")
    );

    // different meeting: different room
    let (st, v) = c
        .call(Method::POST, CLAIM, a, Some(claim_body(ws, &meet_code())))
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_ne!(v["id"], room.as_str());

    // stand-in seat is in the roster
    let (st, v) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}/participants"),
            a,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let standin = v
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["userId"] == "00000000-0000-0000-0000-00000000b21d")
        .expect("stand-in participant");
    assert_eq!(standin["displayName"], "External Meeting");

    // validation and access
    let outsider = UserId::new();
    let (st, _) = c
        .call(Method::POST, CLAIM, outsider, Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let mut bad = claim_body(ws, &code);
    bad["meetingUrl"] = json!("https://example.com/nope");
    let (st, v) = c.call(Method::POST, CLAIM, a, Some(bad)).await;
    assert!(st.is_client_error(), "{v}");
    assert_eq!(v["code"], "INVALID_MEETING_REF");
    let mut bad = claim_body(ws, &code);
    bad["provider"] = json!("skype");
    let (_, v) = c.call(Method::POST, CLAIM, a, Some(bad)).await;
    assert_eq!(v["code"], "INVALID_PROVIDER");
}

#[tokio::test]
async fn bridge_concurrent_claims_yield_one_room_and_unique_index_guards() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 2);
    let code = meet_code();
    let (r1, r2) = tokio::join!(
        c.call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code))),
        c.call(Method::POST, CLAIM, u[1], Some(claim_body(ws, &code))),
    );
    assert!(r1.0.is_success() && r2.0.is_success(), "{} {}", r1.1, r2.1);
    assert_eq!(r1.1["id"], r2.1["id"]);
    assert_eq!(
        [
            r1.1["created"].as_bool().unwrap(),
            r2.1["created"].as_bool().unwrap()
        ]
        .iter()
        .filter(|c| **c)
        .count(),
        1
    );
    let room = r1.1["id"].as_str().unwrap().to_owned();

    // The partial unique index rejects a second open row; the repo maps it to the Conflict text.
    let dup = sqlx::query(
        "INSERT INTO translation_room.translation_rooms \
         (id, workspace_id, host_id, title, translation_room_code, status, translation_room_type, \
          source_language, created_at, bridge_provider, bridge_meeting_code) \
         VALUES ($1, $2, $3, 'dup', $4, 'WAITING', 'EXTERNAL_BRIDGE', 'vi', now(), 'google_meet', $5)",
    )
    .bind(Uuid::now_v7())
    .bind(ws.as_uuid())
    .bind(u[0].as_uuid())
    .bind(&Uuid::new_v4().simple().to_string()[..12])
    .bind(&code)
    .execute(&c.pool)
    .await
    .unwrap_err();
    assert!(warptalk_room::infrastructure::pg_repo::is_open_bridge_violation(&dup));
    assert_eq!(
        warptalk_room::infrastructure::pg_repo::OPEN_BRIDGE_CONFLICT,
        "An open room for this external meeting already exists."
    );

    // Once the room ended, the same meeting can be claimed again (new room).
    let (st, _) = c
        .call(
            Method::POST,
            &format!("/translation-rooms/{room}/end"),
            u[0],
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = c
        .call(Method::POST, CLAIM, u[1], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_ne!(v["id"], room.as_str());
}

/// Claim at a fixed clock; returns (ctx, clock, ws, [capturer/host, other, third], room id).
async fn clocked_bridge() -> Option<(Ctx, Arc<FixedClock>, WorkspaceId, Vec<UserId>, String)> {
    let clock = Arc::new(FixedClock::new(
        chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap(),
    ));
    let c = ctx_with(clock.clone()).await?;
    let (ws, u) = members(&c, 3);
    let (st, v) = c
        .call(
            Method::POST,
            CLAIM,
            u[0],
            Some(claim_body(ws, &meet_code())),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    Some((c, clock, ws, u, room))
}

fn advance(clock: &FixedClock, secs: i64) {
    clock.set(clock.now() + chrono::Duration::seconds(secs));
}

fn rid(room: &str) -> RoomId {
    room.parse::<Uuid>().unwrap().into()
}

#[tokio::test]
async fn bridge_heartbeat_keeps_lease() {
    let Some((c, clock, _ws, u, room)) = clocked_bridge().await else {
        return;
    };
    let hb = bridge_uri(&room, "capturer/heartbeat");
    let take = bridge_uri(&room, "capturer/takeover");
    for _ in 0..3 {
        advance(&clock, 30);
        let (st, v) = c
            .call(Method::POST, &hb, u[0], Some(json!({"audioFlowing": true})))
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["audioFlowing"], true);
    }
    // 90 s after the claim, but only 0 s after the last heartbeat: not stale
    let info = c
        .module
        .queries()
        .bridge_info(rid(&room))
        .await
        .unwrap()
        .unwrap();
    assert!(!info.capturer_stale);
    assert_eq!(info.capturer_user_id, Some(u[0]));
    assert_eq!(info.provider, "google_meet");
    assert_eq!(info.audio_mode, "voice");
    advance(&clock, 30);
    let (st, v) = c.call(Method::POST, &take, u[1], None).await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "CAPTURER_ACTIVE")
    );
    // a non-capturer cannot heartbeat
    let (st, v) = c.call(Method::POST, &hb, u[1], None).await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "CAPTURER_LEASE_LOST")
    );
    // body is optional (older clients)
    let (st, _) = c.call(Method::POST, &hb, u[0], None).await;
    assert_eq!(st, StatusCode::OK);
}

/// One account on two Macs in the same meeting: the second Mac stays a viewer, its heartbeat and
/// release do not touch the first Mac's seat, and only an explicit forced takeover moves it.
#[tokio::test]
async fn bridge_same_account_other_device_is_not_a_second_capturer() {
    let clock = Arc::new(FixedClock::new(
        chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap(),
    ));
    let Some(c) = ctx_with(clock.clone()).await else {
        return;
    };
    let (ws, u) = members(&c, 1);
    let body = claim_body(ws, &meet_code());
    let (st, v) = c
        .call_on(Method::POST, CLAIM, u[0], Some("mac-a"), Some(body.clone()))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    assert_eq!(v["bridge"]["capturerDevice"], "mac-a", "{v}");
    let hb = bridge_uri(&room, "capturer/heartbeat");
    let take = bridge_uri(&room, "capturer/takeover");
    let release = bridge_uri(&room, "capturer/release");

    advance(&clock, 5);
    let (st, v) = c
        .call_on(Method::POST, CLAIM, u[0], Some("mac-b"), Some(body.clone()))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["bridgeRole"], "viewer", "{v}");
    assert_eq!(v["bridge"]["capturerDevice"], "mac-a");

    let code = |v: &Value| v["code"].as_str().unwrap_or_default().to_owned();
    let (st, v) = c
        .call_on(Method::POST, &hb, u[0], Some("mac-b"), None)
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "CAPTURER_OTHER_DEVICE".into())
    );
    let (st, v) = c
        .call_on(Method::POST, &take, u[0], Some("mac-b"), None)
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "CAPTURER_OTHER_DEVICE".into())
    );
    // stopping on mac-b leaves mac-a capturing
    let (st, v) = c
        .call_on(Method::POST, &release, u[0], Some("mac-b"), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerDevice"], "mac-a", "{v}");
    let (st, _) = c
        .call_on(Method::POST, &hb, u[0], Some("mac-a"), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    // old clients without a device id keep working on the same seat
    let (st, _) = c.call(Method::POST, &hb, u[0], None).await;
    assert_eq!(st, StatusCode::OK);

    let (st, v) = c
        .call_on(
            Method::POST,
            &format!("{take}?force=1"),
            u[0],
            Some("mac-b"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerDevice"], "mac-b", "{v}");
    let (st, v) = c
        .call_on(Method::POST, &hb, u[0], Some("mac-a"), None)
        .await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::CONFLICT, "CAPTURER_OTHER_DEVICE".into())
    );
}

/// A claimed room whose app never heartbeated (backend unreachable, stack booting) survives the
/// 10 min idle sweep; one that heartbeated and then went silent does not.
#[tokio::test]
async fn idle_sweep_spares_never_captured_rooms() {
    let Some((c, clock, _ws, u, never)) = clocked_bridge().await else {
        return;
    };
    let ten_min = std::time::Duration::from_secs(600);
    let two_h = std::time::Duration::from_secs(7200);
    let status = |room: String| {
        let pool = c.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM translation_room.translation_rooms WHERE id = $1",
            )
            .bind(room.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    // The sweep only ends live rooms (the pill starts every room it claims).
    let start = |room: String, user: UserId| {
        let c = &c;
        async move {
            let (st, v) = c
                .post(&format!("/translation-rooms/{room}/start"), user)
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
        }
    };
    start(never.clone(), u[0]).await;
    // a second room in the same ctx that did heartbeat once
    let (ws2, u2) = members(&c, 1);
    let (st, v) = c
        .call(
            Method::POST,
            CLAIM,
            u2[0],
            Some(claim_body(ws2, &meet_code())),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let captured = v["id"].as_str().unwrap().to_owned();
    start(captured.clone(), u2[0]).await;
    advance(&clock, 30);
    let (st, v) = c
        .call(
            Method::POST,
            &bridge_uri(&captured, "capturer/heartbeat"),
            u2[0],
            Some(json!({"audioFlowing": true})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");

    advance(&clock, 11 * 60);
    c.module
        .queries()
        .end_idle_bridge_rooms(ten_min, two_h)
        .await
        .unwrap();
    assert_ne!(status(never.clone()).await, "ENDED");
    assert_eq!(status(captured).await, "ENDED");

    advance(&clock, 2 * 60 * 60);
    c.module
        .queries()
        .end_idle_bridge_rooms(ten_min, two_h)
        .await
        .unwrap();
    assert_eq!(status(never).await, "ENDED");
}

#[tokio::test]
async fn bridge_takeover_when_lease_stale() {
    let Some((c, clock, _ws, u, room)) = clocked_bridge().await else {
        return;
    };
    let hb = bridge_uri(&room, "capturer/heartbeat");
    let take = bridge_uri(&room, "capturer/takeover");
    advance(&clock, 45);
    let info = c
        .module
        .queries()
        .bridge_info(rid(&room))
        .await
        .unwrap()
        .unwrap();
    assert!(!info.capturer_stale, "exactly at the window is still fresh");
    let (st, _) = c.call(Method::POST, &take, u[1], None).await;
    assert_eq!(st, StatusCode::CONFLICT);
    advance(&clock, 1);
    assert!(
        c.module
            .queries()
            .bridge_info(rid(&room))
            .await
            .unwrap()
            .unwrap()
            .capturer_stale
    );
    let (st, v) = c.call(Method::POST, &take, u[1], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerUserId"], u[1].to_string());
    assert_eq!(v["epoch"], 2);
    // the old capturer lost the lease; the new one holds it
    let (st, v) = c.call(Method::POST, &hb, u[0], None).await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "CAPTURER_LEASE_LOST")
    );
    assert_eq!(
        c.call(Method::POST, &hb, u[1], None).await.0,
        StatusCode::OK
    );
    // the host may take over even though the lease is fresh
    let (st, v) = c.call(Method::POST, &take, u[0], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerUserId"], u[0].to_string());
    // outsiders do not even see the room
    let (st, _) = c.call(Method::POST, &take, UserId::new(), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bridge_silent_audio_makes_lease_stale_despite_heartbeats() {
    let Some((c, clock, _ws, u, room)) = clocked_bridge().await else {
        return;
    };
    let hb = bridge_uri(&room, "capturer/heartbeat");
    let take = bridge_uri(&room, "capturer/takeover");
    let q = c.module.queries();
    // heartbeats every 15 s, audio never flows
    for _ in 0..3 {
        advance(&clock, 15);
        let (st, v) = c
            .call(
                Method::POST,
                &hb,
                u[0],
                Some(json!({"audioFlowing": false})),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert!(
            !q.bridge_info(rid(&room))
                .await
                .unwrap()
                .unwrap()
                .capturer_stale
        );
    }
    // t = 45: the fourth heartbeat is still within the window, the fifth is not
    advance(&clock, 15);
    c.call(
        Method::POST,
        &hb,
        u[0],
        Some(json!({"audioFlowing": false})),
    )
    .await;
    assert!(
        q.bridge_info(rid(&room))
            .await
            .unwrap()
            .unwrap()
            .capturer_stale
    );
    let (st, v) = c.call(Method::POST, &take, u[1], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerUserId"], u[1].to_string());
}

/// Regression (tester 0.2.10, 403 NOT_CAPTURER loop): a capture that fails reports "no audio" in its
/// heartbeats until the lease is stale. Claiming again (or taking over from itself) is the capturer
/// restarting capture, so it must renew the audio grace window too, not only `lease_at`.
#[tokio::test]
async fn bridge_reclaim_by_capturer_clears_silent_stale_lease() {
    let clock = Arc::new(FixedClock::new(
        chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp(), 0).unwrap(),
    ));
    let Some(c) = ctx_with(clock.clone()).await else {
        return;
    };
    let (ws, u) = members(&c, 2);
    let code = meet_code();
    let (st, v) = c
        .call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let hb = bridge_uri(&room, "capturer/heartbeat");
    let take = bridge_uri(&room, "capturer/takeover");
    let q = c.module.queries();
    let stale = || async {
        q.bridge_info(rid(&room))
            .await
            .unwrap()
            .unwrap()
            .capturer_stale
    };
    let go_silent_stale = || async {
        for _ in 0..4 {
            advance(&clock, 15);
            let (st, v) = c
                .call(
                    Method::POST,
                    &hb,
                    u[0],
                    Some(json!({"audioFlowing": false})),
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{v}");
        }
    };

    go_silent_stale().await;
    assert!(
        stale().await,
        "silent heartbeats past the window make the lease stale"
    );
    let (st, v) = c
        .call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], room.as_str());
    assert_eq!(v["bridgeRole"], "capturer", "{v}");
    assert!(
        !stale().await,
        "re-claim by the capturer renews the audio window"
    );

    go_silent_stale().await;
    assert!(stale().await);
    let (st, v) = c.call(Method::POST, &take, u[0], None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(
        !stale().await,
        "takeover from itself renews the audio window"
    );
}

#[tokio::test]
async fn bridge_audio_mode_locks_while_translation_runs() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 2);
    let (st, v) = c
        .call(
            Method::POST,
            CLAIM,
            u[0],
            Some(claim_body(ws, &meet_code())),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let room = v["id"].as_str().unwrap().to_owned();
    let uri = bridge_uri(&room, "audio-mode");
    let put =
        |user: UserId, mode: &str| c.call(Method::PUT, &uri, user, Some(json!({"mode": mode})));

    let (st, v) = put(u[1], "text").await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    let (_, v) = put(u[0], "loud").await;
    assert_eq!(v["code"], "INVALID_AUDIO_MODE");

    let (st, v) = put(u[0], "text").await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["audioMode"], "text");
    // not running yet: back to voice is fine, then text again
    assert_eq!(put(u[0], "voice").await.0, StatusCode::OK);
    assert_eq!(put(u[0], "text").await.0, StatusCode::OK);

    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/start"), u[0])
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["translationActive"], true);
    let (st, v) = put(u[0], "voice").await;
    assert_eq!(
        (st, v["code"].as_str().unwrap()),
        (StatusCode::CONFLICT, "BRIDGE_AUDIO_MODE_LOCKED")
    );
    // voice to text stays allowed while running
    let (st, _) = c
        .post(&format!("/translation-rooms/{room}/translation/stop"), u[0])
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(put(u[0], "voice").await.0, StatusCode::OK);
}

#[tokio::test]
async fn bridge_endpoints_refuse_native_rooms() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 1);
    let (st, v) = c
        .call(
            Method::POST,
            "/translation-rooms",
            u[0],
            Some(json!({"workspaceId": ws, "title": "Native", "sourceLanguage": "vi", "targetLanguages": ["en"]})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["roomType"], "NATIVE");
    assert!(v.get("bridge").is_none());
    let room = v["id"].as_str().unwrap().to_owned();
    for (m, tail, body) in [
        (Method::POST, "capturer/heartbeat", None),
        (Method::POST, "capturer/takeover", None),
        (Method::POST, "capturer/release", None),
        (Method::PUT, "audio-mode", Some(json!({"mode": "text"}))),
    ] {
        let (st, v) = c.call(m, &bridge_uri(&room, tail), u[0], body).await;
        assert_eq!(
            (st, v["code"].as_str().unwrap()),
            (StatusCode::CONFLICT, "NOT_BRIDGE_ROOM"),
            "{tail}"
        );
    }
    assert!(
        c.module
            .queries()
            .bridge_info(rid(&room))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn join_returns_room_summary_and_participants_can_read_room() {
    let Some(c) = ctx().await else { return };
    let (ws, users) = members(&c, 1);
    let host = users[0];
    let guest = UserId::new(); // not a workspace member
    let rooms = "/translation-rooms";
    let (st, v) = c
        .call(
            Method::POST,
            rooms,
            host,
            Some(
                json!({"workspaceId": ws, "title": "Guests", "sourceLanguage": "vi",
                        "targetLanguages": ["en"]}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let code = v["roomCode"].as_str().unwrap().to_owned();

    // before joining the guest cannot see the room
    let (st, _) = c
        .call(Method::GET, &format!("{rooms}/{room}"), guest, None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // join by code: roomId + summary next to the participant fields
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/join"),
            guest,
            Some(json!({"roomCode": code, "speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["roomId"], room);
    assert_eq!(v["room"]["title"], "Guests");
    assert_eq!(v["room"]["status"], "WAITING");
    assert_eq!(v["room"]["roomType"], "NATIVE");
    assert_eq!(v["room"]["sourceLanguage"], "vi");
    assert_eq!(v["room"]["targetLanguages"], json!(["en"]));
    assert_eq!(v["status"], "WAITING"); // participant status stays flat
    let pid = v["id"].as_str().unwrap().to_owned();

    // the participant may now read the room
    let (st, v) = c
        .call(Method::GET, &format!("{rooms}/{room}"), guest, None)
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], room);

    // join by id (already a participant, outside the workspace) also answers with the summary
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            guest,
            Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["roomId"], room);
    assert_eq!(v["room"]["title"], "Guests");

    // a kicked participant loses read access
    let (st, v) = c
        .call(
            Method::PUT,
            &format!("{rooms}/{room}/participants/{pid}/kick"),
            host,
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, _) = c
        .call(Method::GET, &format!("{rooms}/{room}"), guest, None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

fn participants_of(v: &Value) -> Vec<Value> {
    v.as_array().unwrap().clone()
}

#[tokio::test]
async fn bridge_claim_host_speaks_caption_language_so_mic_is_routed() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 1);
    let code = meet_code();
    let mut body = claim_body(ws, &code);
    body["listenLanguage"] = json!("en");
    let (st, v) = c.call(Method::POST, CLAIM, u[0], Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let (_, v) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}/participants"),
            u[0],
            None,
        )
        .await;
    let ps = participants_of(&v);
    let host = ps.iter().find(|p| p["userId"] == u[0].to_string()).unwrap();
    assert_eq!(host["listenLanguage"], "en");
    assert_eq!(host["speakLanguage"], "en");
}

#[tokio::test]
async fn bridge_reclaim_by_host_repins_far_side_language() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 1);
    let code = meet_code();
    let mut body = claim_body(ws, &code);
    body["sourceLanguage"] = json!("auto");
    body["targetLanguages"] = json!(["vi"]);
    body["listenLanguage"] = json!("vi");
    let (st, v) = c.call(Method::POST, CLAIM, u[0], Some(body.clone())).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();

    // The host now says the meeting is Vietnamese only.
    body["sourceLanguage"] = json!("vi");
    let (st, v) = c.call(Method::POST, CLAIM, u[0], Some(body)).await;
    assert!(st.is_success(), "{st} {v}");
    assert_eq!(v["id"], room.as_str(), "same meeting reuses the room");
    assert_eq!(v["sourceLanguage"], "vi", "{v}");

    let (_, v) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}/participants"),
            u[0],
            None,
        )
        .await;
    let ps = participants_of(&v);
    let stand_in = ps
        .iter()
        .find(|p| p["displayName"] == "External Meeting")
        .unwrap();
    assert_eq!(stand_in["speakLanguage"], "vi");
    let host = ps.iter().find(|p| p["userId"] == u[0].to_string()).unwrap();
    assert_eq!(host["speakLanguage"], "vi");
    assert_eq!(host["listenLanguage"], "vi");
}

#[tokio::test]
async fn host_reading_language_change_adds_room_target() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 2);
    let code = meet_code();
    let mut body = claim_body(ws, &code);
    body["sourceLanguage"] = json!("vi");
    body["targetLanguages"] = json!(["vi"]);
    body["listenLanguage"] = json!("vi");
    let (st, v) = c.call(Method::POST, CLAIM, u[0], Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/translation-rooms/{room}/participants/me/languages");

    // The pill's picker in a pinned room: speak = read = en, new to the room.
    let (st, v) = c
        .call(
            Method::PUT,
            &uri,
            u[0],
            Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, v) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}"),
            u[0],
            None,
        )
        .await;
    assert_eq!(v["sourceLanguage"], "vi", "{v}");
    assert!(
        v["targetLanguages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "en"),
        "{v}"
    );
    // "auto" is never added as a target.
    let (st, _) = c
        .call(
            Method::PUT,
            &uri,
            u[0],
            Some(json!({"speakLanguage": "auto"})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn bridge_claim_joins_viewer_as_connected_listener() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 4);
    let code = meet_code();
    let (st, v) = c
        .call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let list = format!("/translation-rooms/{room}/participants");

    // Viewer with an explicit caption language.
    let mut body = claim_body(ws, &code);
    body["listenLanguage"] = json!("vi");
    body["displayName"] = json!("Vera");
    let (st, v) = c.call(Method::POST, CLAIM, u[1], Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["bridgeRole"], "viewer");
    let (_, v) = c.call(Method::GET, &list, u[0], None).await;
    let me = participants_of(&v)
        .into_iter()
        .find(|p| p["userId"] == u[1].to_string())
        .expect("viewer is a participant");
    assert_eq!(me["status"], "CONNECTED");
    assert_eq!(me["role"], "PARTICIPANT");
    assert_eq!(me["listenLanguage"], "vi");
    assert_eq!(me["speakLanguage"], "none");
    assert_eq!(me["displayName"], "Vera");
    assert!(me["joinedAt"].is_string());

    // Without listenLanguage: first target language; re-claim is idempotent (one row).
    let (st, _) = c
        .call(Method::POST, CLAIM, u[2], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = c
        .call(Method::POST, CLAIM, u[2], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, v) = c.call(Method::GET, &list, u[0], None).await;
    let mine: Vec<_> = participants_of(&v)
        .into_iter()
        .filter(|p| p["userId"] == u[2].to_string())
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0]["listenLanguage"], "en");
    assert_eq!(mine[0]["status"], "CONNECTED");

    // A later claim may change the caption language; the host row is untouched.
    let mut body = claim_body(ws, &code);
    body["listenLanguage"] = json!("vi");
    let (st, _) = c.call(Method::POST, CLAIM, u[2], Some(body)).await;
    assert_eq!(st, StatusCode::OK);
    let (_, v) = c.call(Method::GET, &list, u[0], None).await;
    let ps = participants_of(&v);
    let p2 = ps.iter().find(|p| p["userId"] == u[2].to_string()).unwrap();
    assert_eq!(p2["listenLanguage"], "vi");
    let host = ps.iter().find(|p| p["userId"] == u[0].to_string()).unwrap();
    assert_eq!(
        (host["role"].as_str(), host["status"].as_str()),
        (Some("HOST"), Some("CONNECTED"))
    );
    // A claim without a caption language listens in the first target (not the source), and the
    // host speaks what it reads so its mic has a route.
    assert_eq!(host["listenLanguage"], "en");
    assert_eq!(host["speakLanguage"], "en");

    // A viewer who left reconnects on the next claim.
    let (st, _) = c
        .call(
            Method::PUT,
            &format!("/translation-rooms/{room}/participants/me/leave"),
            u[2],
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    c.call(Method::POST, CLAIM, u[2], Some(claim_body(ws, &code)))
        .await;
    let (_, v) = c.call(Method::GET, &list, u[0], None).await;
    let p2 = participants_of(&v)
        .into_iter()
        .find(|p| p["userId"] == u[2].to_string())
        .unwrap();
    assert_eq!(p2["status"], "CONNECTED");

    // Invalid caption language is rejected and does not create a participant.
    let mut body = claim_body(ws, &code);
    body["listenLanguage"] = json!("fr");
    let (st, v) = c.call(Method::POST, CLAIM, u[3], Some(body)).await;
    assert_eq!(
        (st, v["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("LANGUAGE_NOT_IN_ROOM"))
    );
    let (_, v) = c.call(Method::GET, &list, u[0], None).await;
    assert!(
        !participants_of(&v)
            .iter()
            .any(|p| p["userId"] == u[3].to_string())
    );
}

#[tokio::test]
async fn bridge_viewer_listener_gets_routes_in_live_room() {
    let Some(mut c) = ctx().await else { return };
    let (ws, u) = members(&c, 2);
    let code = meet_code();
    let (_, v) = c
        .call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code)))
        .await;
    let room = v["id"].as_str().unwrap().to_owned();
    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/start"), u[0])
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, _) = c
        .call(Method::POST, CLAIM, u[1], Some(claim_body(ws, &code)))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (snap, _) = c.cached_routes(&room).await;
    let routes = snap["routes"].as_array().unwrap();
    // stand-in/host (vi) -> viewer (en); the listen-only viewer is never a source
    assert!(
        routes.iter().any(|r| r["target_language"] == "en"),
        "{snap}"
    );
    assert!(
        routes.iter().all(|r| r["source_language"] != "none"),
        "{snap}"
    );
    // the stand-in seat is keyed by its fixed user id (= the bridge LiveKit identity)
    assert!(
        routes
            .iter()
            .all(|r| r["source_user_id"].as_str().is_some()),
        "{snap}"
    );
    assert!(
        routes
            .iter()
            .any(|r| r["source_user_id"] == warptalk_room::domain::STAND_IN_USER_ID.to_string()),
        "{snap}"
    );
}

#[tokio::test]
async fn startup_replan_restores_routes_of_live_rooms() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 1);
    let code = meet_code();
    let (_, v) = c
        .call(Method::POST, CLAIM, u[0], Some(claim_body(ws, &code)))
        .await;
    let room = v["id"].as_str().unwrap().to_owned();
    let (st, v) = c
        .post(&format!("/translation-rooms/{room}/start"), u[0])
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let count = |pool: PgPool, room: String| async move {
        let (n,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM translation_room.translation_room_audio_routes \
             WHERE translation_room_id = $1::uuid AND is_current",
        )
        .bind(&room)
        .fetch_one(&pool)
        .await
        .unwrap();
        n
    };
    let before = count(c.pool.clone(), room.clone()).await;
    assert!(before > 0);
    // Simulate routes stored by an older planning rule: none current.
    sqlx::query(
        "UPDATE translation_room.translation_room_audio_routes SET is_current = false \
         WHERE translation_room_id = $1::uuid",
    )
    .bind(&room)
    .execute(&c.pool)
    .await
    .unwrap();
    let n = c.module.queries().replan_live_rooms().await.unwrap();
    assert!(n >= 1);
    assert_eq!(count(c.pool.clone(), room.clone()).await, before);
}

#[tokio::test]
async fn bridge_responses_carry_server_computed_lease_expiry() {
    let Some((c, clock, _ws, u, room)) = clocked_bridge().await else {
        return;
    };
    let secs = |v: &Value| {
        chrono::DateTime::parse_from_rfc3339(v.as_str().unwrap())
            .unwrap()
            .timestamp()
    };
    let t0 = clock.now().timestamp();

    let (_, v) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}"),
            u[0],
            None,
        )
        .await;
    assert_eq!(secs(&v["bridge"]["leaseExpiresAt"]), t0 + 45);
    assert_eq!(secs(&v["bridge"]["serverTime"]), t0);

    advance(&clock, 20);
    let (st, v) = c
        .call(
            Method::POST,
            &bridge_uri(&room, "capturer/heartbeat"),
            u[0],
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(secs(&v["leaseExpiresAt"]), t0 + 20 + 45);
    assert_eq!(secs(&v["serverTime"]), t0 + 20);
    assert_eq!(secs(&v["capturerLeaseAt"]), t0 + 20);
    assert_eq!(v["leaseSeconds"], 45);

    // claim (viewer + capturer) and takeover responses
    let (_, v0) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}"),
            u[0],
            None,
        )
        .await;
    let code = v0["bridge"]["meetingCode"].as_str().unwrap().to_owned();
    let (_, v0) = c
        .call(
            Method::GET,
            &format!("/translation-rooms/{room}"),
            u[0],
            None,
        )
        .await;
    let ws = v0["workspaceId"].as_str().unwrap().to_owned();
    let body = json!({"workspaceId": ws, "provider": "google_meet", "code": code,
                      "sourceLanguage": "vi", "targetLanguages": ["en"]});
    advance(&clock, 5);
    let (st, v) = c.call(Method::POST, CLAIM, u[1], Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(secs(&v["leaseExpiresAt"]), t0 + 20 + 45);
    assert_eq!(secs(&v["serverTime"]), t0 + 25);
    assert_eq!(secs(&v["bridge"]["leaseExpiresAt"]), t0 + 20 + 45);

    let (st, v) = c
        .call(
            Method::POST,
            &bridge_uri(&room, "capturer/takeover"),
            u[0],
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(secs(&v["leaseExpiresAt"]), t0 + 25 + 45);
    assert_eq!(secs(&v["serverTime"]), t0 + 25);
}

#[tokio::test]
async fn bridge_release_clears_capturer_for_capturer_or_host() {
    let Some((c, _clock, ws, u, room)) = clocked_bridge().await else {
        return;
    };
    let release = bridge_uri(&room, "capturer/release");
    let take = bridge_uri(&room, "capturer/takeover");
    let q = c.module.queries();

    // u[1] takes over from the (non-stale) host-capturer? Host may; make u[1] the capturer.
    let (st, _) = c.post(&take, u[0]).await; // host keeps it (re-take)
    assert_eq!(st, StatusCode::OK);

    // A plain viewer cannot release; an outsider cannot see the room.
    let (st, v) = c.post(&release, u[1]).await;
    assert_eq!(
        (st, v["code"].as_str()),
        (StatusCode::FORBIDDEN, Some("FORBIDDEN"))
    );
    let (st, _) = c.post(&release, UserId::new()).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        q.bridge_info(rid(&room))
            .await
            .unwrap()
            .unwrap()
            .capturer_user_id,
        Some(u[0])
    );

    // Capturer releases: cleared at once, response shows no lease.
    let (st, v) = c.post(&release, u[0]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["capturerUserId"].is_null(), "{v}");
    assert!(v["leaseExpiresAt"].is_null(), "{v}");
    assert!(
        q.bridge_info(rid(&room))
            .await
            .unwrap()
            .unwrap()
            .capturer_user_id
            .is_none()
    );
    // Idempotent
    assert_eq!(c.post(&release, u[0]).await.0, StatusCode::OK);

    // Anyone can claim the free seat; the new capturer (not host) can release; so can the host.
    let (st, v) = c.post(&take, u[1]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["capturerUserId"], u[1].to_string());
    let (st, v) = c.post(&release, u[1]).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["capturerUserId"].is_null());
    let (st, _) = c.post(&take, u[2]).await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = c.post(&release, u[0]).await; // host releases someone else
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["capturerUserId"].is_null());
    let _ = ws;
}

#[tokio::test]
async fn extractor_rejections_are_json() {
    let Some(c) = ctx().await else { return };
    let (ws, u) = members(&c, 1);
    let token = c
        .keys
        .issue_access(u[0], Uuid::new_v4(), false, chrono::Utc::now())
        .unwrap()
        .0;
    let raw = |m: Method, uri: String, body: &'static str| {
        let token = token.clone();
        let router = c.router.clone();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .method(m)
                        .uri(uri)
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let st = resp.status();
            let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                st,
                serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null),
            )
        }
    };
    for (m, uri, body) in [
        (Method::POST, "/translation-rooms".to_owned(), "{nope"),
        (
            Method::POST,
            "/translation-rooms".to_owned(),
            r#"{"title":1}"#,
        ),
        (Method::POST, CLAIM.to_owned(), "[]"),
        (Method::GET, "/translation-rooms".to_owned(), ""),
        (
            Method::GET,
            "/translation-rooms?workspaceId=zz".to_owned(),
            "",
        ),
        (Method::GET, "/translation-rooms/not-a-uuid".to_owned(), ""),
        (
            Method::PUT,
            bridge_uri(&Uuid::new_v4().to_string(), "audio-mode"),
            "{}",
        ),
    ] {
        let (st, v) = raw(m, uri.clone(), body).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {v}");
        assert_eq!(v["code"], "INVALID_REQUEST", "{uri}: {v}");
        assert!(v["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
    let _ = ws;
}

#[tokio::test]
async fn participant_language_update_reconciles_routes() {
    let Some(mut c) = ctx().await else { return };
    let (host, alice, outsider) = (UserId::new(), UserId::new(), UserId::new());
    let ws = WorkspaceId::new();
    for u in [host, alice] {
        c.policy.set_role(ws, u, WorkspaceRole::Member);
    }
    let rooms = "/translation-rooms";
    let body = json!({"workspaceId": ws, "title": "Langs", "sourceLanguage": "vi",
        "targetLanguages": ["en"], "requiresApproval": false});
    let (st, v) = c.call(Method::POST, rooms, host, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    let uri = format!("{rooms}/{room}/participants/me/languages");
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            host,
            Some(json!({"speakLanguage": "vi", "listenLanguage": "vi"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let host_pid = v["participants"]
        .as_array()
        .and_then(|a| a.iter().find(|p| p["userId"] == host.to_string()))
        .map(|p| p["id"].as_str().unwrap().to_owned())
        .or_else(|| v["participant"]["id"].as_str().map(str::to_owned))
        .or_else(|| v["id"].as_str().map(str::to_owned))
        .unwrap();
    let (st, v) = c
        .call(
            Method::POST,
            &format!("{rooms}/{room}/join"),
            alice,
            Some(json!({"speakLanguage": "en", "listenLanguage": "en"})),
        )
        .await;
    assert_eq!(
        (st, v["status"].as_str()),
        (StatusCode::OK, Some("CONNECTED"))
    );
    let alice_pid = v["id"].as_str().unwrap().to_owned();
    let parts = [(host_pid.as_str(), "host"), (alice_pid.as_str(), "alice")];
    let (st, _) = c.post(&format!("{rooms}/{room}/start"), host).await;
    assert_eq!(st, StatusCode::OK);
    let (snap, _) = c.cached_routes(&room).await;
    assert_eq!(
        route_pairs(&snap, &parts),
        vec![
            s("alice", "host", "en", "vi"),
            s("host", "alice", "vi", "en")
        ]
    );

    // alice listens in vi: host->alice route disappears
    let (st, v) = c
        .call(
            Method::PUT,
            &uri,
            alice,
            Some(json!({"listenLanguage": "vi"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["speakLanguage"].as_str(), v["listenLanguage"].as_str()),
        (Some("en"), Some("vi"))
    );
    let (snap, _) = c.cached_routes(&room).await;
    assert_eq!(
        route_pairs(&snap, &parts),
        // Same-language pairs get a passthrough route (transcript, no MT/TTS).
        vec![
            s("alice", "host", "en", "vi"),
            s("host", "alice", "vi", "vi")
        ]
    );

    // alice goes listen-only: no routes at all
    let (st, v) = c
        .call(
            Method::PUT,
            &uri,
            alice,
            Some(json!({"speakLanguage": "none"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["speakLanguage"], "none");
    let (snap, _) = c.cached_routes(&room).await;
    // Nothing is routed from alice any more; only the host's passthrough to her remains.
    assert_eq!(
        route_pairs(&snap, &parts),
        vec![s("host", "alice", "vi", "vi")]
    );

    // validation: language outside the room, empty body, listen cannot be none
    for bad in [
        json!({"speakLanguage": "fr"}),
        json!({"listenLanguage": "none"}),
    ] {
        let (st, v) = c.call(Method::PUT, &uri, alice, Some(bad)).await;
        assert_eq!(
            (st, v["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("LANGUAGE_NOT_IN_ROOM"))
        );
    }
    let (st, _) = c.call(Method::PUT, &uri, alice, Some(json!({}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // non-participant: 404
    let (st, _) = c
        .call(
            Method::PUT,
            &uri,
            outsider,
            Some(json!({"listenLanguage": "en"})),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn voice_clone_route_is_enabled_only_with_consent() {
    let consent = Arc::new(SettableConsent::default());
    let Some(c) = ctx_with_consent(Arc::new(SystemClock), consent.clone()).await else {
        return;
    };
    let (host, alice) = (UserId::new(), UserId::new());
    let ws = WorkspaceId::new();
    for u in [host, alice] {
        c.policy.set_role(ws, u, WorkspaceRole::Member);
    }
    let rooms = "/translation-rooms";
    let body = json!({"workspaceId": ws, "title": "Clone", "sourceLanguage": "vi",
        "targetLanguages": ["en"], "requiresApproval": false});
    let (st, v) = c.call(Method::POST, rooms, host, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let room = v["id"].as_str().unwrap().to_owned();
    for (u, lang) in [(host, "vi"), (alice, "en")] {
        let (st, v) = c
            .call(
                Method::POST,
                &format!("{rooms}/{room}/join"),
                u,
                Some(json!({"speakLanguage": lang, "listenLanguage": lang})),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{v}");
    }
    // alice opted in to cloning her voice; whether it takes effect depends on consent only
    sqlx::query(
        "UPDATE translation_room.translation_room_participants SET is_using_voice_clone = true \
         WHERE user_id = $1",
    )
    .bind(alice.as_uuid())
    .execute(&c.pool)
    .await
    .unwrap();
    let (st, _) = c.post(&format!("{rooms}/{room}/start"), host).await;
    assert_eq!(st, StatusCode::OK);

    // no consent: never cloned
    assert!(!clone_flag(&c, &room, host).await);
    // consent granted: the next reconcile enables it
    consent.0.lock().unwrap().insert(alice);
    relisten(&c, &room, alice, "vi").await;
    relisten(&c, &room, alice, "en").await;
    relisten(&c, &room, alice, "vi").await;
    assert!(clone_flag(&c, &room, host).await);
    // consent revoked: the next reconcile switches it off again
    consent.0.lock().unwrap().remove(&alice);
    relisten(&c, &room, alice, "en").await;
    relisten(&c, &room, alice, "vi").await;
    assert!(!clone_flag(&c, &room, host).await);
}

async fn clone_flag(c: &Ctx, room: &str, viewer: UserId) -> bool {
    let uri = format!("/translation-rooms/{room}/audio-routes");
    let (st, v) = c.call(Method::GET, &uri, viewer, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let flags: Vec<bool> = v["routes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["sourceLanguage"] == "en")
        .map(|r| r["voiceCloneEnabled"].as_bool().unwrap())
        .collect();
    assert_eq!(flags.len(), 1, "{v}");
    flags[0]
}

async fn relisten(c: &Ctx, room: &str, user: UserId, lang: &str) {
    let uri = format!("/translation-rooms/{room}/participants/me/languages");
    let (st, v) = c
        .call(
            Method::PUT,
            &uri,
            user,
            Some(json!({"listenLanguage": lang})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn host_updates_room_properties() {
    let Some(c) = ctx().await else { return };
    let (host, member) = (UserId::new(), UserId::new());
    let ws = WorkspaceId::new();
    c.policy.set_role(ws, host, WorkspaceRole::Owner);
    c.policy.set_role(ws, member, WorkspaceRole::Member);
    let (_, v) = c
        .call(
            Method::POST,
            "/translation-rooms",
            host,
            Some(
                json!({"workspaceId": ws, "title": "T", "description": "d", "sourceLanguage": "en",
                        "targetLanguages": ["vi"], "requiresApproval": false}),
            ),
        )
        .await;
    let room = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/translation-rooms/{room}");
    // host joins speaking vi; vi will leave the room
    let (st, _) = c
        .call(
            Method::POST,
            &format!("{uri}/join"),
            host,
            Some(json!({"speakLanguage": "vi", "listenLanguage": "vi"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let later = (chrono::Utc::now() + chrono::Duration::days(2)).to_rfc3339();
    let (st, v) = c
        .call(
            Method::PATCH,
            &uri,
            host,
            Some(
                json!({"title": "  New  ", "description": null, "scheduledAt": later,
                        "targetLanguages": ["ja", "ja"], "requiresApproval": true}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["title"], "New");
    assert!(v["description"].is_null());
    assert_eq!(v["status"], "SCHEDULED");
    assert_eq!(v["targetLanguages"], json!(["ja"]));
    assert_eq!(v["requiresApproval"], true);
    let (_, ps) = c
        .call(Method::GET, &format!("{uri}/participants"), host, None)
        .await;
    let me = &participants_of(&ps)[0];
    assert_eq!(
        (me["speakLanguage"].as_str(), me["listenLanguage"].as_str()),
        (Some("en"), Some("en"))
    );

    // clearing the schedule goes back to WAITING; absent fields are kept
    let (st, v) = c
        .call(
            Method::PATCH,
            &uri,
            host,
            Some(json!({"scheduledAt": null})),
        )
        .await;
    assert_eq!(
        (st, v["status"].as_str()),
        (StatusCode::OK, Some("WAITING"))
    );
    assert_eq!(v["title"], "New");

    let (st, v) = c
        .call(Method::PATCH, &uri, host, Some(json!({"title": ""})))
        .await;
    assert_eq!(
        (st, v["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("INVALID_TITLE"))
    );
    let (st, _) = c
        .call(Method::PATCH, &uri, member, Some(json!({"title": "x"})))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

fn sent_emails(rec: &RecordingInviteNotifier) -> Vec<Vec<String>> {
    rec.sent
        .lock()
        .unwrap()
        .iter()
        .map(|i| i.emails.clone())
        .collect()
}

#[tokio::test]
async fn room_options_and_invitations_for_native_and_bridge() {
    let Some(mut c) = ctx().await else { return };
    let rec = Arc::new(RecordingInviteNotifier::default());
    let module = c.module.with_invite_notifier(rec.clone());
    c.router = module.router();
    c.module = module;
    let (ws, u) = members(&c, 2);
    let (host, other) = (u[0], u[1]);
    let rooms = "/translation-rooms";

    // invalid email refused before anything is created
    let (st, v) = c
        .call(
            Method::POST,
            rooms,
            host,
            Some(
                json!({"workspaceId": ws, "title": "Bad", "sourceLanguage": "vi",
                        "targetLanguages": ["en"], "invitedEmails": ["nope"]}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["code"], "INVALID_EMAIL");

    // native create: settings + invites (deduped, lowercased)
    let (st, v) = c
        .call(
            Method::POST,
            rooms,
            host,
            Some(
                json!({"workspaceId": ws, "title": "Opts", "sourceLanguage": "vi",
                        "targetLanguages": ["en"],
                        "settings": {"requiresApproval": false, "saveTranscript": false,
                                     "participantsCanStartTranslation": true},
                        "invitedEmails": ["A@x.io", "a@x.io", "b@x.io"]}),
            ),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["requiresApproval"], false);
    assert_eq!(v["settings"]["requiresApproval"], false);
    assert_eq!(v["settings"]["saveTranscript"], false);
    assert_eq!(v["settings"]["autoShareRecord"], true);
    assert_eq!(v["settings"]["participantsCanStartTranslation"], true);
    assert_eq!(v["invitedEmails"], json!(["a@x.io", "b@x.io"]));
    assert_eq!(sent_emails(&rec), vec![vec!["a@x.io", "b@x.io"]]);
    let room = v["id"].as_str().unwrap().to_owned();

    // non-host member sees the room but not the invitation list
    let (st, v) = c
        .call(Method::GET, &format!("{rooms}/{room}"), other, None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(v.get("invitedEmails").is_none());

    // update: patch one option, replace invites -> only the new address is notified
    let (st, v) = c
        .call(
            Method::PATCH,
            &format!("{rooms}/{room}"),
            host,
            Some(json!({"settings": {"autoShareRecord": false},
                        "invitedEmails": ["b@x.io", "c@x.io"]})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["autoShareRecord"], false);
    assert_eq!(v["settings"]["saveTranscript"], false);
    assert_eq!(v["settings"]["requiresApproval"], false);
    assert_eq!(v["invitedEmails"], json!(["b@x.io", "c@x.io"]));
    assert_eq!(
        sent_emails(&rec).last().unwrap(),
        &vec!["c@x.io".to_owned()]
    );

    // legacy top-level requiresApproval still works
    let (st, v) = c
        .call(
            Method::PATCH,
            &format!("{rooms}/{room}"),
            host,
            Some(json!({"requiresApproval": true})),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["requiresApproval"], true);
    assert_eq!(v["settings"]["autoShareRecord"], false);

    // external bridge claim: options + invites on create
    let code = meet_code();
    let mut body = claim_body(ws, &code);
    body["settings"] = json!({"saveTranscript": false});
    body["invitedEmails"] = json!(["guest@y.io"]);
    let (st, v) = c.call(Method::POST, CLAIM, host, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["settings"]["requiresApproval"], false);
    assert_eq!(v["settings"]["saveTranscript"], false);
    assert_eq!(v["invitedEmails"], json!(["guest@y.io"]));
    assert_eq!(
        sent_emails(&rec).last().unwrap(),
        &vec!["guest@y.io".to_owned()]
    );

    // a second claimer does not change options or invites
    let mut body = claim_body(ws, &code);
    body["settings"] = json!({"saveTranscript": true});
    body["invitedEmails"] = json!(["intruder@y.io"]);
    let (st, v) = c.call(Method::POST, CLAIM, other, Some(body)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["settings"]["saveTranscript"], false);
    assert!(v.get("invitedEmails").is_none());
    assert_eq!(rec.sent.lock().unwrap().len(), 3);
}
