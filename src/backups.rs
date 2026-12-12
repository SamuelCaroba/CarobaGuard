use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool, sqlite::SqliteConnectOptions};
use uuid::Uuid;

use crate::{
    AppState, alerts,
    audit::{self, NewAuditEvent},
    auth::{self, AuthUser, Role},
    db,
    error::{ApiError, ApiResult},
};

#[derive(Debug, FromRow, Serialize)]
pub struct BackupRecord {
    pub id: String,
    pub name: String,
    pub source_path: String,
    pub destination: String,
    pub status: String,
    pub size_bytes: Option<i64>,
    pub error: Option<String>,
    pub created_by: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateBackupRequest {
    pub name: Option<String>,
}

#[derive(Debug, FromRow, Serialize)]
pub struct AutomationRun {
    pub id: String,
    pub job_name: String,
    pub status: String,
    pub summary: String,
    pub details_json: String,
    pub duration_ms: i64,
    pub ran_at: i64,
}

pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Vec<BackupRecord>>> {
    user.role.require(Role::Admin)?;
    let rows = sqlx::query_as::<_, BackupRecord>(
        "SELECT id, name, source_path, destination, status, size_bytes, error, created_by, started_at, finished_at \
         FROM backups ORDER BY started_at DESC LIMIT 100",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows))
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(request): Json<CreateBackupRequest>,
) -> ApiResult<(StatusCode, Json<BackupRecord>)> {
    user.role.require(Role::Admin)?;
    auth::verify_csrf(&user, &headers)?;
    let started = Instant::now();
    let now = Utc::now().timestamp();
    let id = Uuid::new_v4().to_string();
    let short_id = &id[..8];
    let label = request
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("manual");
    if label.len() > 64 || label.chars().any(char::is_control) {
        return Err(ApiError::bad_request("invalid backup name"));
    }

    let backups_dir = backups_dir(&state.config.data_dir);
    tokio::fs::create_dir_all(&backups_dir).await?;
    let filename = format!("carobaguard-{now}-{short_id}.db");
    let destination_path = backups_dir.join(&filename);
    let destination_str = destination_path.to_string_lossy().into_owned();
    let source_str = state
        .config
        .data_dir
        .join("carobaguard.db")
        .to_string_lossy()
        .into_owned();

    let vacuum_result = sqlx::query("VACUUM INTO ?")
        .bind(&destination_str)
        .execute(&state.db)
        .await;

    let (status, size_bytes, error_msg) = match vacuum_result {
        Ok(_) => match verify_sqlite_integrity(&destination_path).await {
            Ok(()) => {
                let size = tokio::fs::metadata(&destination_path)
                    .await
                    .map(|meta| i64::try_from(meta.len()).unwrap_or(i64::MAX))
                    .ok();
                ("completed".to_owned(), size, None)
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(&destination_path).await;
                ("failed".to_owned(), None, Some(error.to_string()))
            }
        },
        Err(error) => ("failed".to_owned(), None, Some(error.to_string())),
    };

    let finished_at = Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO backups(id, name, source_path, destination, status, size_bytes, error, created_by, started_at, finished_at) \
         VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(label)
    .bind(&source_str)
    .bind(&destination_str)
    .bind(&status)
    .bind(size_bytes)
    .bind(&error_msg)
    .bind(&user.id)
    .bind(now)
    .bind(finished_at)
    .execute(&state.db)
    .await?;

    let _ = prune_old_backups(&state.db, &backups_dir).await;

    let succeeded = status == "completed";
    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "backup.create",
            target: &id,
            command: Some("VACUUM INTO"),
            result: if succeeded { "success" } else { "failure" },
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            exit_code: Some(if succeeded { 0 } else { 1 }),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({
                "name": label,
                "size_bytes": size_bytes,
                "error": error_msg,
            }),
        },
    )
    .await;

    if !succeeded {
        return Err(ApiError::internal(
            error_msg.unwrap_or_else(|| "backup failed".to_owned()),
        ));
    }

    Ok((
        StatusCode::CREATED,
        Json(BackupRecord {
            id,
            name: label.to_owned(),
            source_path: source_str,
            destination: destination_str,
            status,
            size_bytes,
            error: error_msg,
            created_by: Some(user.id),
            started_at: now,
            finished_at: Some(finished_at),
        }),
    ))
}

pub async fn remove(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<serde_json::Value>> {
    user.role.require(Role::Admin)?;
    auth::verify_csrf(&user, &headers)?;
    if Uuid::parse_str(&id).is_err() {
        return Err(ApiError::bad_request("invalid backup ID"));
    }
    let row = sqlx::query_as::<_, BackupRecord>(
        "SELECT id, name, source_path, destination, status, size_bytes, error, created_by, started_at, finished_at \
         FROM backups WHERE id = ?",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("backup not found"))?;

    let backups_dir = backups_dir(&state.config.data_dir);
    let file_removed = remove_backup_file_if_inside(&backups_dir, Path::new(&row.destination)).await;

    sqlx::query("DELETE FROM backups WHERE id = ?")
        .bind(&id)
        .execute(&state.db)
        .await?;

    let _ = audit::record(
        &state.db,
        NewAuditEvent {
            actor_user_id: Some(&user.id),
            actor_name: &user.username,
            origin: "manual",
            action: "backup.delete",
            target: &id,
            command: None,
            result: "success",
            duration_ms: 0,
            exit_code: Some(0),
            ai_session_id: None,
            ai_permission_mode: None,
            metadata: serde_json::json!({ "file_removed": file_removed }),
        },
    )
    .await;

    Ok(Json(serde_json::json!({
        "ok": true,
        "file_removed": file_removed
    })))
}

pub async fn list_automation_runs(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Vec<AutomationRun>>> {
    user.role.require(Role::Operator)?;
    let runs = sqlx::query_as::<_, AutomationRun>(
        "SELECT id, job_name, status, summary, details_json, duration_ms, ran_at \
         FROM automation_runs ORDER BY ran_at DESC LIMIT 50",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(runs))
}

pub async fn run_maintenance_cycle(state: &AppState) {
    let started = Instant::now();
    let auth_pruned = auth::prune_expired_auth_data(&state.db).await.unwrap_or(0);
    let audit_pruned = audit::prune_old_events(&state.db).await.unwrap_or(0);
    let alert_summary = alerts::evaluate_infrastructure(state)
        .await
        .unwrap_or_else(|error| format!("alert evaluation failed: {error}"));
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let now = Utc::now().timestamp();
    let summary = format!(
        "pruned {auth_pruned} auth row(s), {audit_pruned} audit row(s); {alert_summary}"
    );
    let _ = sqlx::query(
        "INSERT INTO automation_runs(id, job_name, status, summary, details_json, duration_ms, ran_at) \
         VALUES(?, 'hourly_maintenance', 'ok', ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&summary)
    .bind(
        serde_json::json!({
            "auth_pruned": auth_pruned,
            "audit_pruned": audit_pruned,
        })
        .to_string(),
    )
    .bind(duration_ms)
    .bind(now)
    .execute(&state.db)
    .await;

    let _ = sqlx::query("DELETE FROM automation_runs WHERE ran_at < ?")
        .bind(now - 30 * 86_400)
        .execute(&state.db)
        .await;
}

fn backups_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

async fn verify_sqlite_integrity(path: &Path) -> anyhow::Result<()> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true);
    let pool = SqlitePool::connect_with(options).await?;
    let check: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await?;
    pool.close().await;
    anyhow::ensure!(check == "ok", "SQLite integrity_check returned: {check}");
    Ok(())
}

async fn prune_old_backups(pool: &SqlitePool, dir: &Path) -> anyhow::Result<()> {
    let keep: i64 = db::setting(pool, "backup_retention_count")
        .await?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(14)
        .clamp(1, 200);
    let obsolete: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, destination FROM backups ORDER BY started_at DESC LIMIT -1 OFFSET ?",
    )
    .bind(keep)
    .fetch_all(pool)
    .await?;
    for (id, destination) in obsolete {
        let _ = remove_backup_file_if_inside(dir, Path::new(&destination)).await;
        let _ = sqlx::query("DELETE FROM backups WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await;
    }
    Ok(())
}

async fn remove_backup_file_if_inside(dir: &Path, candidate: &Path) -> bool {
    let Ok(canonical_dir) = tokio::fs::canonicalize(dir).await else {
        return false;
    };
    let Ok(canonical_file) = tokio::fs::canonicalize(candidate).await else {
        return false;
    };
    if !canonical_file.starts_with(&canonical_dir) {
        return false;
    }
    tokio::fs::remove_file(canonical_file).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, db};

    #[tokio::test]
    async fn vacuum_into_creates_integrity_verified_backup() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::test(temp.path().to_path_buf());
        let pool = db::connect(&config).await.unwrap();
        let target = temp.path().join("backup-check.db");
        sqlx::query("VACUUM INTO ?")
            .bind(target.to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .unwrap();
        verify_sqlite_integrity(&target).await.unwrap();
    }
}
