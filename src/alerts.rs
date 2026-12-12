use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
};
use chrono::Utc;
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};

use crate::{
    AppState,
    audit::{self, NewAuditEvent},
    auth::{self, AuthUser, Role},
    db,
    error::{ApiError, ApiResult},
    telemetry::SystemSnapshot,
};

#[derive(Debug, FromRow, Serialize)]
pub struct AlertRecord {
    pub id: String,
    pub kind: String,
    pub severity: String,
    pub title: String,
    pub details: String,
    pub source: String,
    pub active: i64,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub acknowledged_at: Option<i64>,
}

pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Vec<AlertRecord>>> {
    user.role.require(Role::Viewer)?;
    let rows = sqlx::query_as::<_, AlertRecord>(
        "SELECT id, kind, severity, title, details, source, active, first_seen_at, last_seen_at, acknowledged_at \
         FROM alerts ORDER BY active DESC, last_seen_at DESC LIMIT 100",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

pub async fn acknowledge(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    user.role.require(Role::Operator)?;
    auth::verify_csrf(&user, &headers)?;
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError::bad_request("invalid alert ID"));
    }
    let now = Utc::now().timestamp();
    let affected = sqlx::query("UPDATE alerts SET acknowledged_at = ? WHERE id = ?")
        .bind(now)
        .bind(&id)
        .execute(&state.db)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(ApiError::not_found("alert not found"));
    }
    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "alert.ack",
            target: &id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({}),
        },
    )
    .await;
    Ok(Json(
        serde_json::json!({ "ok": true, "acknowledged_at": now }),
    ))
}

pub async fn evaluate_snapshot(pool: &SqlitePool, snapshot: &SystemSnapshot) -> anyhow::Result<()> {
    let cpu_warn = setting_f64(pool, "alert_cpu_warning", 80.0).await;
    let mem_warn = setting_f64(pool, "alert_memory_warning", 85.0).await;
    let disk_warn = setting_f64(pool, "alert_disk_warning", 85.0).await;
    let temp_warn = setting_f64(pool, "alert_temp_warning", 80.0).await;

    eval_threshold(
        pool,
        "host.cpu",
        "telemetry",
        "CPU elevada",
        snapshot.cpu_percent,
        cpu_warn,
        95.0,
        "%",
    )
    .await?;
    eval_threshold(
        pool,
        "host.memory",
        "telemetry",
        "Memória elevada",
        snapshot.memory.percent,
        mem_warn,
        95.0,
        "%",
    )
    .await?;
    eval_threshold(
        pool,
        "host.disk",
        "telemetry",
        "Disco quase cheio",
        snapshot.disk.percent,
        disk_warn,
        95.0,
        "%",
    )
    .await?;

    if let Some(hottest) = snapshot
        .temperatures
        .iter()
        .max_by(|a, b| a.celsius.total_cmp(&b.celsius))
    {
        eval_threshold(
            pool,
            "host.temperature",
            "telemetry",
            "Temperatura elevada",
            hottest.celsius,
            temp_warn,
            90.0,
            " °C",
        )
        .await?;
    }
    Ok(())
}

pub async fn evaluate_infrastructure(state: &AppState) -> anyhow::Result<String> {
    let (docker, systemd, units) = tokio::join!(
        state.docker.status(),
        state.systemd.status(),
        state.systemd.units(),
    );

    if !docker.available && std::path::Path::new(&docker.socket).exists() {
        upsert_active(
            &state.db,
            "host.docker.socket",
            "docker",
            "warning",
            "Docker socket inacessível",
            docker
                .error
                .as_deref()
                .unwrap_or("Docker socket exists but did not respond"),
            "docker",
        )
        .await?;
    } else {
        resolve_alert(&state.db, "host.docker.socket").await?;
    }

    if systemd.available
        && let Ok(units) = units
    {
        let failed: Vec<&str> = units
            .iter()
            .filter(|unit| unit.active_state == "failed")
            .map(|unit| unit.name.as_str())
            .collect();
        if failed.is_empty() {
            resolve_alert(&state.db, "host.systemd.failed").await?;
        } else {
            upsert_active(
                &state.db,
                "host.systemd.failed",
                "systemd",
                "warning",
                "Serviços systemd com falha",
                &format!("Units com falha: {}", failed.join(", ")),
                "systemd",
            )
            .await?;
        }
    }

    let active = active_count(&state.db).await;
    Ok(format!("alerts checked; {active} active alert(s)"))
}

pub async fn active_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM alerts WHERE active = 1")
        .fetch_one(pool)
        .await
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn eval_threshold(
    pool: &SqlitePool,
    id: &str,
    kind: &str,
    title: &str,
    value: f64,
    warning: f64,
    critical: f64,
    suffix: &str,
) -> anyhow::Result<()> {
    if value >= critical {
        upsert_active(
            pool,
            id,
            kind,
            "critical",
            title,
            &format!("Valor atual: {value:.1}{suffix} (crítico >= {critical:.0}{suffix})"),
            "telemetry",
        )
        .await?;
    } else if value >= warning {
        upsert_active(
            pool,
            id,
            kind,
            "warning",
            title,
            &format!("Valor atual: {value:.1}{suffix} (aviso >= {warning:.0}{suffix})"),
            "telemetry",
        )
        .await?;
    } else if value < (warning - 5.0).max(0.0) {
        resolve_alert(pool, id).await?;
    }
    Ok(())
}

async fn upsert_active(
    pool: &SqlitePool,
    id: &str,
    kind: &str,
    severity: &str,
    title: &str,
    details: &str,
    source: &str,
) -> anyhow::Result<()> {
    let now = Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO alerts(id, kind, severity, title, details, source, active, first_seen_at, last_seen_at, acknowledged_at) \
         VALUES(?, ?, ?, ?, ?, ?, 1, ?, ?, NULL) \
         ON CONFLICT(id) DO UPDATE SET \
             severity = excluded.severity, \
             title = excluded.title, \
             details = excluded.details, \
             last_seen_at = excluded.last_seen_at, \
             first_seen_at = CASE WHEN alerts.active = 0 THEN excluded.first_seen_at ELSE alerts.first_seen_at END, \
             acknowledged_at = CASE WHEN alerts.active = 0 THEN NULL ELSE alerts.acknowledged_at END, \
             active = 1",
    )
    .bind(id)
    .bind(kind)
    .bind(severity)
    .bind(title)
    .bind(details)
    .bind(source)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

async fn resolve_alert(pool: &SqlitePool, id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE alerts SET active = 0 WHERE id = ? AND active = 1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

async fn setting_f64(pool: &SqlitePool, key: &str, default: f64) -> f64 {
    db::setting(pool, key)
        .await
        .ok()
        .flatten()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db};

    #[tokio::test]
    async fn threshold_alert_activates_and_resolves_with_hysteresis() {
        let temp = tempfile::tempdir().unwrap();
        let pool = db::connect(&Config::test(temp.path().to_path_buf()))
            .await
            .unwrap();
        eval_threshold(&pool, "host.cpu", "telemetry", "CPU", 96.0, 80.0, 95.0, "%")
            .await
            .unwrap();
        assert_eq!(active_count(&pool).await, 1);

        // Inside hysteresis band (76% >= 80 - 5), stays active
        eval_threshold(&pool, "host.cpu", "telemetry", "CPU", 76.0, 80.0, 95.0, "%")
            .await
            .unwrap();
        assert_eq!(active_count(&pool).await, 1);

        // Below hysteresis band, resolves
        eval_threshold(&pool, "host.cpu", "telemetry", "CPU", 70.0, 80.0, 95.0, "%")
            .await
            .unwrap();
        assert_eq!(active_count(&pool).await, 0);
    }
}
