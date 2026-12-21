use crate::context::Context;
use crate::models::queue::QueueRequest;
use crate::models::queue::QueueResponse;
use crate::models::rework::{supports_rework_calculation, Rework};
use crate::repositories;
use crate::usecases::wrong_passwords;
use lapin::{options::BasicPublishOptions, BasicProperties};
use redis::AsyncCommands;
use std::net::IpAddr;
use std::ops::DerefMut;
use std::sync::Arc;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct CreateSessionResponse {
    pub success: bool,
    pub user_id: Option<i32>,
    pub session_token: Option<String>,
}

/// Accounts without it are banned or locked, and may not log in anywhere.
const USER_NORMAL: i32 = 1 << 1;

pub async fn create(
    username: String,
    password_md5: String,
    ip_addr: IpAddr,
    context: Arc<Context>,
) -> anyhow::Result<CreateSessionResponse> {
    let refused = CreateSessionResponse {
        success: false,
        user_id: None,
        session_token: None,
    };
    let username_safe = username.to_lowercase().replace(' ', "_");
    let user: Option<(i32, String, i32)> =
        sqlx::query_as("SELECT id, password_md5, privileges FROM users WHERE username_safe = ?")
            .bind(&username_safe)
            .fetch_optional(context.database.get().await?.deref_mut())
            .await?;

    let user_id = user.as_ref().map(|(user_id, _, _)| *user_id);
    let Some(attempt) =
        wrong_passwords::begin_attempt(&context, ip_addr, user_id, &username_safe, &password_md5)
            .await?
    else {
        return Ok(refused);
    };
    let Some((user_id, database_bcrypt, privileges)) = user else {
        return Ok(refused);
    };
    if !bcrypt::verify(&password_md5, &database_bcrypt)? {
        return Ok(refused);
    }
    attempt.undo(&context).await?;
    // Only after the password was right, so that guesses don't learn who is banned.
    if privileges & USER_NORMAL == 0 {
        return Ok(refused);
    }

    let repo = repositories::sessions::SessionsRepository::new(context);
    let session_token = repo.create(user_id).await?;

    Ok(CreateSessionResponse {
        success: true,
        user_id: Some(user_id),
        session_token: Some(session_token),
    })
}

pub async fn delete(session_token: String, context: Arc<Context>) -> anyhow::Result<()> {
    let repo = repositories::sessions::SessionsRepository::new(context);
    repo.delete(session_token).await?;

    Ok(())
}

pub async fn enqueue(
    session_token: String,
    rework_id: i32,
    context: Arc<Context>,
) -> anyhow::Result<QueueResponse> {
    if !supports_rework_calculation(rework_id) {
        return Ok(QueueResponse {
            success: false,
            message: Some("This rework does not support recalculation".to_string()),
        });
    }

    let mut redis_conn = context.redis.get_multiplexed_async_connection().await?;
    let user_id: Option<i32> = redis_conn
        .get(format!("rework:sessions:{}", session_token))
        .await?;

    if user_id.is_none() {
        return Ok(QueueResponse {
            success: false,
            message: Some("Invalid session token".to_string()),
        });
    }

    let user_id = user_id.unwrap();

    let user_privileges: Option<(i32,)> =
        sqlx::query_as(r#"SELECT privileges FROM users WHERE id = ?"#)
            .bind(user_id)
            .fetch_optional(context.database.get().await?.deref_mut())
            .await?;

    if user_privileges.is_none() {
        return Ok(QueueResponse {
            success: false,
            message: Some("User does not exist".to_string()),
        });
    }

    if user_privileges.unwrap().0 & 1 == 0 {
        return Ok(QueueResponse {
            success: false,
            message: Some("User is restricted".to_string()),
        });
    }

    let rework: Rework = sqlx::query_as(r#"SELECT * FROM reworks WHERE rework_id = ?"#)
        .bind(rework_id)
        .fetch_one(context.database.get().await?.deref_mut())
        .await?;

    let in_queue: Option<(i32,)> = sqlx::query_as(
        r#"SELECT 1 FROM rework_queue WHERE user_id = ? AND rework_id = ? AND processed_at < ?"#,
    )
    .bind(user_id)
    .bind(rework_id)
    .bind(rework.updated_at)
    .fetch_optional(context.database.get().await?.deref_mut())
    .await?;

    if in_queue.is_some() {
        return Ok(QueueResponse {
            success: false,
            message: Some("Already in queue".to_string()),
        });
    }

    sqlx::query(r#"REPLACE INTO rework_queue (user_id, rework_id) VALUES (?, ?)"#)
        .bind(user_id)
        .bind(rework_id)
        .execute(context.database.get().await?.deref_mut())
        .await?;

    context
        .amqp_channel
        .basic_publish(
            "",
            "rework_queue",
            BasicPublishOptions::default(),
            &rkyv::to_bytes::<_, 256>(&QueueRequest { user_id, rework_id })?,
            BasicProperties::default(),
        )
        .await?;

    Ok(QueueResponse {
        success: true,
        message: None,
    })
}
