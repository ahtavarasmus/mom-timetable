use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
use std::time::{SystemTime, UNIX_EPOCH};
use tower_http::trace::TraceLayer;

const CREATE_HTML: &str = include_str!("../templates/create.html");
const SCHEDULE_HTML: &str = include_str!("../templates/schedule.html");

#[derive(Clone)]
struct AppState {
    db: SqlitePool,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn err500<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mom_timetable=info,tower_http=info".into()),
        )
        .init();

    let database_url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://data.db?mode=rwc".to_string());

    let db = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await?;

    sqlx::query("PRAGMA foreign_keys = ON;")
        .execute(&db)
        .await?;

    let schema = include_str!("../migrations/001_init.sql");
    for statement in schema.split(';') {
        let trimmed = statement.trim();
        if !trimmed.is_empty() {
            sqlx::query(trimmed).execute(&db).await?;
        }
    }

    let state = AppState { db };

    let app = Router::new()
        .route("/", get(index_handler))
        .route("/s/:id", get(schedule_handler))
        .route("/api/schedules", post(create_schedule))
        .route("/api/schedules/:id", get(get_schedule))
        .route("/api/schedules/:id/responses", post(submit_response))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000);

    let addr = format!("0.0.0.0:{}", port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("listening on {}", addr);
    axum::serve(listener, app).await?;

    Ok(())
}

async fn index_handler() -> impl IntoResponse {
    Html(CREATE_HTML)
}

async fn schedule_handler(Path(id): Path<String>) -> impl IntoResponse {
    Html(SCHEDULE_HTML.replace("{{SCHEDULE_ID}}", &id))
}

#[derive(Deserialize)]
struct CreateScheduleReq {
    title: Option<String>,
    slots: Vec<SlotReq>,
}

#[derive(Deserialize)]
struct SlotReq {
    day: i32,
    start_minute: i32,
    end_minute: i32,
}

#[derive(Serialize)]
struct CreateScheduleResp {
    id: String,
}

async fn create_schedule(
    State(state): State<AppState>,
    Json(req): Json<CreateScheduleReq>,
) -> Result<Json<CreateScheduleResp>, (StatusCode, String)> {
    if req.slots.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Select at least one time slot".to_string(),
        ));
    }
    if req.slots.len() > 1000 {
        return Err((StatusCode::BAD_REQUEST, "Too many slots".to_string()));
    }

    let id = nanoid::nanoid!(16);
    let title = req.title.unwrap_or_default();
    let now = now_unix();

    let mut tx = state.db.begin().await.map_err(err500)?;

    sqlx::query("INSERT INTO schedules (id, title, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(&title)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(err500)?;

    for slot in &req.slots {
        if slot.day < 0 || slot.day > 6 {
            return Err((StatusCode::BAD_REQUEST, "Invalid day".to_string()));
        }
        if slot.start_minute < 0 || slot.end_minute > 24 * 60 || slot.start_minute >= slot.end_minute
        {
            return Err((StatusCode::BAD_REQUEST, "Invalid time range".to_string()));
        }
        sqlx::query(
            "INSERT INTO slots (schedule_id, day, start_minute, end_minute) VALUES (?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(slot.day)
        .bind(slot.start_minute)
        .bind(slot.end_minute)
        .execute(&mut *tx)
        .await
        .map_err(err500)?;
    }

    tx.commit().await.map_err(err500)?;

    Ok(Json(CreateScheduleResp { id }))
}

#[derive(Serialize)]
struct ScheduleResp {
    id: String,
    title: String,
    slots: Vec<SlotResp>,
    responder_count: i64,
}

#[derive(Serialize)]
struct SlotResp {
    id: i64,
    day: i32,
    start_minute: i32,
    end_minute: i32,
    responder_names: Vec<String>,
}

async fn get_schedule(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ScheduleResp>, (StatusCode, String)> {
    let schedule: Option<(String, String)> =
        sqlx::query_as("SELECT id, title FROM schedules WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map_err(err500)?;

    let (sched_id, title) = match schedule {
        Some(s) => s,
        None => return Err((StatusCode::NOT_FOUND, "Schedule not found".to_string())),
    };

    let slots: Vec<(i64, i32, i32, i32)> = sqlx::query_as(
        "SELECT id, day, start_minute, end_minute FROM slots WHERE schedule_id = ? ORDER BY day, start_minute",
    )
    .bind(&sched_id)
    .fetch_all(&state.db)
    .await
    .map_err(err500)?;

    let mut slot_resps = Vec::with_capacity(slots.len());
    for (slot_id, day, start, end) in slots {
        let names: Vec<(String,)> = sqlx::query_as(
            "SELECT r.name FROM responders r
             JOIN responder_slots rs ON rs.responder_id = r.id
             WHERE rs.slot_id = ?
             ORDER BY r.created_at",
        )
        .bind(slot_id)
        .fetch_all(&state.db)
        .await
        .map_err(err500)?;

        slot_resps.push(SlotResp {
            id: slot_id,
            day,
            start_minute: start,
            end_minute: end,
            responder_names: names.into_iter().map(|n| n.0).collect(),
        });
    }

    let responder_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM responders WHERE schedule_id = ?")
            .bind(&sched_id)
            .fetch_one(&state.db)
            .await
            .map_err(err500)?;

    Ok(Json(ScheduleResp {
        id: sched_id,
        title,
        slots: slot_resps,
        responder_count: responder_count.0,
    }))
}

#[derive(Deserialize)]
struct SubmitResponseReq {
    name: String,
    slot_ids: Vec<i64>,
}

async fn submit_response(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SubmitResponseReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let trimmed_name = req.name.trim().to_string();
    if trimmed_name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Name is required".to_string()));
    }
    if trimmed_name.len() > 80 {
        return Err((StatusCode::BAD_REQUEST, "Name too long".to_string()));
    }
    if req.slot_ids.len() > 1000 {
        return Err((StatusCode::BAD_REQUEST, "Too many slots".to_string()));
    }

    let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM schedules WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(err500)?;
    if exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "Schedule not found".to_string()));
    }

    let mut tx = state.db.begin().await.map_err(err500)?;

    let existing: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM responders WHERE schedule_id = ? AND name = ?")
            .bind(&id)
            .bind(&trimmed_name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(err500)?;

    let responder_id: i64 = if let Some((rid,)) = existing {
        sqlx::query("DELETE FROM responder_slots WHERE responder_id = ?")
            .bind(rid)
            .execute(&mut *tx)
            .await
            .map_err(err500)?;
        rid
    } else {
        let now = now_unix();
        let result =
            sqlx::query("INSERT INTO responders (schedule_id, name, created_at) VALUES (?, ?, ?)")
                .bind(&id)
                .bind(&trimmed_name)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(err500)?;
        result.last_insert_rowid()
    };

    for slot_id in &req.slot_ids {
        let slot_belongs: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM slots WHERE id = ? AND schedule_id = ?")
                .bind(slot_id)
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(err500)?;
        if slot_belongs.is_none() {
            continue;
        }
        sqlx::query("INSERT OR IGNORE INTO responder_slots (responder_id, slot_id) VALUES (?, ?)")
            .bind(responder_id)
            .bind(slot_id)
            .execute(&mut *tx)
            .await
            .map_err(err500)?;
    }

    tx.commit().await.map_err(err500)?;

    Ok(Json(serde_json::json!({ "ok": true })))
}
