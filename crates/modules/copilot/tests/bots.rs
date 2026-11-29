#![allow(clippy::unwrap_used)]
//! Meeting bot (WarpBot) API against the local Postgres: invite, worker claim/status, leave.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use warptalk_config::JwtConfig;
use warptalk_copilot::application::ports::{
    CreatedRoom, MemorySegmentSink, NewSessionRoom, NoRateLimit, NoSttTokenIssuer, RoomState,
    SessionRooms, SttIssueError, SttToken, SttTokenIssuer, SttTokenRequest, WorkspaceMembers,
};
use warptalk_copilot::{CopilotDeps, CopilotModule, MIGRATIONS};
use warptalk_kernel::{AppResult, RoomId, SystemClock, UserId, WorkspaceId, WorkspaceRole};
use warptalk_web::JwtKeys;

#[derive(Default)]
struct FakeRooms {
    rooms: Mutex<HashMap<RoomId, RoomState>>,
}

#[async_trait]
impl SessionRooms for FakeRooms {
    async fn create(&self, user: UserId, new: NewSessionRoom) -> AppResult<CreatedRoom> {
        let id = RoomId::new();
        let now = Utc::now();
        self.rooms.lock().unwrap().insert(
            id,
            RoomState {
                workspace_id: new.workspace_id,
                host_id: user,
                status: "IN_PROGRESS".into(),
                started_at: Some(now),
                ended_at: None,
            },
        );
        Ok(CreatedRoom {
            room_id: id,
            host_participant_id: Uuid::now_v7(),
            started_at: now,
        })
    }
    async fn state(&self, room: RoomId) -> AppResult<Option<RoomState>> {
        Ok(self.rooms.lock().unwrap().get(&room).cloned())
    }
    async fn end(&self, room: RoomId, _: UserId) -> AppResult<()> {
        if let Some(r) = self.rooms.lock().unwrap().get_mut(&room) {
            r.status = "ENDED".into();
            r.ended_at = Some(Utc::now());
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeMembers(Mutex<HashMap<(WorkspaceId, UserId), WorkspaceRole>>);

#[async_trait]
impl WorkspaceMembers for FakeMembers {
    async fn member_role(&self, ws: WorkspaceId, user: UserId) -> AppResult<Option<WorkspaceRole>> {
        Ok(self.0.lock().unwrap().get(&(ws, user)).copied())
    }
}

#[allow(dead_code)]
struct FakeIssuer;

#[async_trait]
impl SttTokenIssuer for FakeIssuer {
    async fn issue(&self, req: SttTokenRequest) -> Result<SttToken, SttIssueError> {
        Ok(SttToken {
            provider: "openai".into(),
            model: "m".into(),
            token: format!("ek_{}", req.session),
            expires_at: Utc::now(),
            websocket_url: "wss://x".into(),
            session_config: json!({"type": "transcription"}),
        })
    }
}

const BOT_TOKEN: &str = "test-bot-service-token";

struct Ctx {
    app: Router,
    keys: JwtKeys,
    members: Arc<FakeMembers>,
    ws: WorkspaceId,
}

async fn ctx() -> Option<Ctx> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; skipping");
        return None;
    };
    let pool = warptalk_db::connect(&url, 5).await.unwrap();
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
    let members = Arc::new(FakeMembers::default());
    let module = CopilotModule::new(CopilotDeps {
        pool,
        jwt: keys.clone(),
        clock: Arc::new(SystemClock),
        rooms: Arc::new(FakeRooms::default()),
        members: members.clone(),
        sink: Arc::new(MemorySegmentSink::default()),
        stt_tokens: Arc::new(NoSttTokenIssuer),
        rate_limiter: Arc::new(NoRateLimit),
    })
    .with_meeting_bots(BOT_TOKEN);
    Some(Ctx {
        app: module.router(),
        keys,
        members,
        ws: WorkspaceId::new(),
    })
}

impl Ctx {
    fn user(&self, role: Option<WorkspaceRole>) -> String {
        let id = UserId::new();
        if let Some(r) = role {
            self.members.0.lock().unwrap().insert((self.ws, id), r);
        }
        self.keys
            .issue_access(id, Uuid::new_v4(), false, Utc::now())
            .unwrap()
            .0
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        header: (&str, String),
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header.0, header.1);
        let req = match body {
            Some(b) => req
                .header("content-type", "application/json")
                .body(Body::from(b.to_string()))
                .unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        tok: &str,
    ) -> (StatusCode, Value) {
        self.send(
            method,
            uri,
            body,
            ("authorization", format!("Bearer {tok}")),
        )
        .await
    }

    async fn worker(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.send("POST", uri, Some(body), ("x-bot-token", BOT_TOKEN.into()))
            .await
    }

    async fn invite(&self, tok: &str, extra: Value) -> (StatusCode, Value) {
        let mut body = json!({
            "workspaceId": self.ws.to_string(),
            "meetingUrl": "meet.google.com/abc-defg-hij",
            "languages": {"me": "vi", "others": "en"}
        });
        if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        self.call("POST", "/copilot/bots", Some(body), tok).await
    }

    /// Claim until this bot comes up (other test runs may have left queued bots).
    async fn claim(&self, worker: &str, bot: &str) -> Value {
        for _ in 0..50 {
            let (s, job) = self
                .worker("/copilot/internal/bots/claim", json!({"workerId": worker}))
                .await;
            assert!(s == StatusCode::OK, "claim {s} {job}");
            let id = job["bot"]["id"].as_str().unwrap().to_owned();
            if id == bot {
                return job;
            }
            self.worker(
                &format!("/copilot/internal/bots/{id}/status"),
                json!({"workerId": worker, "status": "failed", "detail": "test_cleanup"}),
            )
            .await;
        }
        panic!("bot {bot} never claimed");
    }
}

#[tokio::test]
async fn bot_lifecycle() {
    let Some(c) = ctx().await else { return };
    let host = c.user(Some(WorkspaceRole::Member));
    let stranger = c.user(None);

    // Validation.
    let (s, b) = c
        .invite(&host, json!({"meetingUrl": "https://zoom.us/j/1"}))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(b["code"], "UNSUPPORTED_MEETING_URL");
    let (s, _) = c.invite(&host, json!({"languages": null})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Workspace membership for new sessions is enforced by the room module (faked here).

    // Invite: a session is created for the bot.
    let (s, bot) = c.invite(&host, json!({"title": "Standup"})).await;
    assert_eq!(s, StatusCode::CREATED, "{bot}");
    assert_eq!(bot["status"], "queued");
    assert_eq!(bot["ownsSession"], true);
    assert_eq!(bot["meetingUrl"], "https://meet.google.com/abc-defg-hij");
    assert_eq!(bot["botName"], "WarpBot");
    let id = bot["id"].as_str().unwrap().to_owned();
    let sid = bot["sessionId"].as_str().unwrap().to_owned();

    let (s, _) = c
        .call("GET", &format!("/copilot/bots/{id}"), None, &stranger)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, list) = c
        .call("GET", &format!("/copilot/sessions/{sid}/bots"), None, &host)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (s, b) = c
        .invite(&host, json!({"sessionId": sid, "languages": null}))
        .await;
    assert_eq!(s, StatusCode::CONFLICT, "{b}");
    assert_eq!(b["code"], "BOT_ALREADY_ACTIVE");

    // Worker auth.
    let (s, _) = c
        .send(
            "POST",
            "/copilot/internal/bots/claim",
            Some(json!({"workerId": "w"})),
            ("x-bot-token", "wrong".into()),
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = c
        .call(
            "POST",
            "/copilot/internal/bots/claim",
            Some(json!({"workerId": "w"})),
            &host,
        )
        .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Claim and progress.
    let worker = format!("w-{}", Uuid::new_v4());
    let job = c.claim(&worker, &id).await;
    assert_eq!(job["bot"]["status"], "joining");
    assert_eq!(job["languageMe"], "vi");
    assert_eq!(job["languageOthers"], "en");
    let status = format!("/copilot/internal/bots/{id}/status");
    let (s, r) = c
        .worker(
            &status,
            json!({"workerId": worker, "status": "waiting_admission"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["leave"], false);
    let (s, _) = c
        .worker(&status, json!({"workerId": "other", "status": "in_call"}))
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, r) = c
        .worker(&status, json!({"workerId": worker, "status": "in_call"}))
        .await;
    assert_eq!((s, r["leave"].clone()), (StatusCode::OK, json!(false)));
    let (s, _) = c
        .worker(&status, json!({"workerId": worker, "status": "joining"}))
        .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (_, b) = c
        .call("GET", &format!("/copilot/bots/{id}"), None, &host)
        .await;
    assert_eq!(b["status"], "in_call");
    assert!(b["joinedAt"].is_string());

    // No server STT in this test: the ticket is refused by the copilot service, not by bots.
    let (s, _) = c
        .worker(
            &format!("/copilot/internal/bots/{id}/audio-ticket"),
            json!({"workerId": worker}),
        )
        .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);

    // The user asks the bot to leave; the next heartbeat says so; ending ends the session.
    let (s, b) = c
        .call("POST", &format!("/copilot/bots/{id}/leave"), None, &host)
        .await;
    assert_eq!((s, b["status"].clone()), (StatusCode::OK, json!("leaving")));
    let (_, r) = c
        .worker(&status, json!({"workerId": worker, "status": "in_call"}))
        .await;
    assert_eq!(r, json!({"leave": true, "status": "leaving"}));
    let (_, r) = c
        .worker(
            &status,
            json!({"workerId": worker, "status": "ended", "detail": "left"}),
        )
        .await;
    assert_eq!(r, json!({"leave": true, "status": "ended"}));
    let (_, sess) = c
        .call("GET", &format!("/copilot/sessions/{sid}"), None, &host)
        .await;
    assert_eq!(sess["status"], "ENDED", "{sess}");
    let (_, r) = c
        .worker(&status, json!({"workerId": worker, "status": "in_call"}))
        .await;
    assert_eq!(r["leave"], true);
    let (s, _) = c
        .worker(
            &format!("/copilot/internal/bots/{id}/audio-ticket"),
            json!({"workerId": worker}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    // Leaving a bot nobody claimed ends it at once.
    let (_, bot2) = c.invite(&host, json!({"botName": "Notes"})).await;
    assert_eq!(bot2["botName"], "Notes");
    let id2 = bot2["id"].as_str().unwrap();
    let (_, b) = c
        .call("POST", &format!("/copilot/bots/{id2}/leave"), None, &host)
        .await;
    assert_eq!(b["status"], "ended");
    assert_eq!(b["statusDetail"], "cancelled");
}
